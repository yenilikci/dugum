use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind as Io;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::Path;
use std::sync::Arc;
use std::thread;

use redb::ReadableDatabase;

use crate::ast::{IndexChange, Statement};
use crate::engine::Engine;
use crate::error::{Error, ErrorKind, QueryError, Result, failed, storage};
use crate::lexer::{Spot, tokens};
use crate::parser::parse;
use crate::plan::{Procedures, plan};
use crate::procedure::Procedure;
use crate::store::{Graph, Index, Kept, Shelf, prepare};
use crate::value::Value;

/// Queries with at most this many tokens cannot be nested deep enough to need much of
/// the stack.
const SHORT_QUERY: usize = 40;
/// Enough for the limits in parser.rs, with room to spare, also without optimization.
/// Only what a query uses becomes real memory.
const STACK: usize = 64 << 20;

/// The values for the parameters of a query, without the `$`.
pub type Parameters = BTreeMap<String, Value>;

/// The result of a query.
#[derive(Debug, Clone, PartialEq, Default)]
#[non_exhaustive]
pub struct Answer {
    /// The names of the columns, empty if the query has no `RETURN`.
    pub columns: Vec<String>,
    /// The rows, each with a value for every column.
    pub rows: Vec<Vec<Value>>,
}

/// A graph in one file.
///
/// It can be shared between threads. Any number of queries can read at the same
/// time, also while another one writes; each sees the graph as it was when it
/// started. Queries that write wait for each other.
#[derive(Debug)]
pub struct Database {
    inner: redb::Database,
    procedures: Procedures,
    shelf: Shelf,
}

impl Database {
    /// Opens a database file, or makes a new one if there is none.
    ///
    /// # Errors
    ///
    /// Fails if the file cannot be read or written, if another process has it open,
    /// or if it is not a dugum database.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        if !path.try_exists().map_err(storage)? {
            create(path)?;
        }
        let inner = no_panic(|| {
            let inner = redb::Database::open(path).map_err(|error| match error {
                redb::DatabaseError::Storage(redb::StorageError::Io(e))
                    if e.kind() == Io::InvalidData =>
                {
                    Error::NotDugum
                }
                other => storage(other),
            })?;
            prepare(&inner)?;
            Ok(inner)
        })?;
        Ok(Self {
            inner,
            procedures: Procedures::new(),
            shelf: Shelf::default(),
        })
    }

    /// Makes a database that only exists in memory.
    ///
    /// # Errors
    ///
    /// Fails if there is not enough memory for it.
    pub fn in_memory() -> Result<Self> {
        let backend = redb::backends::InMemoryBackend::new();
        let inner = redb::Database::builder()
            .create_with_backend(backend)
            .map_err(storage)?;
        prepare(&inner)?;
        Ok(Self {
            inner,
            procedures: Procedures::new(),
            shelf: Shelf::default(),
        })
    }

    /// Runs a query without parameters.
    ///
    /// # Errors
    ///
    /// See [`Self::run_with`].
    pub fn run(&self, query: &str) -> Result<Answer> {
        self.run_with(query, &Parameters::new())
    }

    /// Runs a query as one transaction: when this returns, all of its changes are on
    /// the disk, and after an error none of them are.
    ///
    /// # Errors
    ///
    /// Fails if the query is wrong, if the data does not allow it, or if the file
    /// cannot be read or written.
    pub fn run_with(&self, query: &str, parameters: &Parameters) -> Result<Answer> {
        let tokens = tokens(query)?;
        if tokens.len() <= SHORT_QUERY {
            return no_panic(|| self.run_tokens(query, tokens, parameters));
        }
        // Whoever calls this can have any stack, so long queries bring their own.
        thread::scope(|scope| {
            let running = thread::Builder::new()
                .stack_size(STACK)
                .spawn_scoped(scope, || {
                    no_panic(|| self.run_tokens(query, tokens, parameters))
                })
                .map_err(storage)?;
            running.join().unwrap_or_else(|panic| resume_unwind(panic))
        })
    }

    fn run_tokens(
        &self,
        query: &str,
        tokens: Vec<Spot>,
        parameters: &Parameters,
    ) -> Result<Answer> {
        let parsed = match parse(query, tokens)? {
            Statement::Query(parsed) => parsed,
            Statement::ChangeIndex(change) => return self.change_index(&change),
            Statement::ShowIndexes => return self.show_indexes(),
        };
        let plan = plan(&parsed, query, &self.procedures)?;
        if let Some(name) = plan
            .parameters
            .iter()
            .find(|name| !parameters.contains_key(*name))
        {
            return Err(Error::Query(QueryError {
                kind: ErrorKind::ParameterMissing,
                code: "MissingParameter",
                message: format!("the parameter `${name}` was not given"),
                position: None,
                at_runtime: false,
            }));
        }
        let rows = if plan.writes {
            let transaction = self.inner.begin_write().map_err(storage)?;
            let kept = RefCell::default();
            let rows = Engine::new(Graph::write(&transaction, &kept)?, parameters).run(&plan)?;
            self.shelf.commit(transaction, &kept)?;
            rows
        } else {
            let (transaction, kept) = self.shelf.begin_read(&self.inner)?;
            let kept = RefCell::new(kept);
            let rows = Graph::read(&transaction, &kept)
                .and_then(|graph| Engine::new(graph, parameters).run(&plan));
            self.shelf.put_back(kept.into_inner());
            rows?
        };
        Ok(Answer {
            columns: plan.columns,
            rows,
        })
    }

    fn change_index(&self, change: &IndexChange) -> Result<Answer> {
        let IndexChange {
            label, property, ..
        } = change;
        let transaction = self.inner.begin_write().map_err(storage)?;
        // An index changes nothing that is kept.
        let kept = RefCell::<Kept>::default();
        let mut graph = Graph::write(&transaction, &kept)?;
        let wanted = Index {
            label: graph.make_name(label)?,
            property: graph.make_name(property)?,
            unique: change.unique,
        };
        let found = graph
            .indexes
            .iter()
            .copied()
            .find(|i| (i.label, i.property) == (wanted.label, wanted.property));
        let problem = |code, message: &str| {
            let message = format!("{message} for `{property}` of `{label}`");
            Err(failed(ErrorKind::Semantic, code, message))
        };
        let exists = "IndexAlreadyExists";
        let missing = "IndexNotFound";
        match (found, change.create) {
            (None, true) => graph.create_index(wanted)?,
            (Some(found), false) if found == wanted => graph.drop_index(found)?,
            (None, false) if change.lenient => return Ok(Answer::default()),
            (None, false) => return problem(missing, "there is no index"),
            // A constraint does all that an index does.
            (Some(found), true) if change.lenient && (found.unique || !wanted.unique) => {
                return Ok(Answer::default());
            }
            (Some(Index { unique: true, .. }), true) => {
                return problem(exists, "there is already a constraint");
            }
            (Some(_), true) => return problem(exists, "there is already an index"),
            (Some(Index { unique: true, .. }), false) => {
                return problem(missing, "use DROP CONSTRAINT, as there is a constraint");
            }
            (Some(_), false) => {
                return problem(missing, "use DROP INDEX, as there is only an index");
            }
        }
        graph.finish()?;
        transaction.commit().map_err(storage)?;
        Ok(Answer::default())
    }

    fn show_indexes(&self) -> Result<Answer> {
        let transaction = self.inner.begin_read().map_err(storage)?;
        let kept = RefCell::default();
        let graph = Graph::read(&transaction, &kept)?;
        let rows = graph.indexes.iter().map(|index| {
            Ok(vec![
                graph.name(index.label)?.into(),
                graph.name(index.property)?.into(),
                index.unique.into(),
            ])
        });
        Ok(Answer {
            columns: ["label", "property", "unique"].map(String::from).into(),
            rows: rows.collect::<Result<_>>()?,
        })
    }

    /// Lets queries `CALL` Rust code. A procedure with the same name is replaced.
    ///
    /// The signature names the arguments and the results with their types: `ANY`,
    /// `BOOLEAN`, `INTEGER`, `FLOAT`, `NUMBER`, `STRING`, `LIST`, `MAP`, `NODE`,
    /// `RELATIONSHIP` or `PATH`, with a `?` if it can be null. `run` gets the arguments
    /// and returns rows with a value for each result.
    ///
    /// ```
    /// use dugum::{Database, Value};
    ///
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let mut database = Database::in_memory()?;
    /// database.add_procedure("text.words(text :: STRING) :: (word :: STRING)", |arguments| {
    ///     let [Value::String(text)] = arguments else { return Ok(Vec::new()) };
    ///     Ok(text.split(' ').map(|word| vec![Value::from(word)]).collect())
    /// })?;
    /// let answer = database.run("CALL text.words('two words') YIELD word RETURN count(word)")?;
    /// assert_eq!(answer.rows, [[Value::from(2)]]);
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails if the signature cannot be read.
    pub fn add_procedure(
        &mut self,
        signature: &str,
        run: impl Fn(&[Value]) -> Result<Vec<Vec<Value>>, Box<dyn std::error::Error + Send + Sync>>
        + Send
        + Sync
        + 'static,
    ) -> Result<()> {
        let procedure = Procedure::new(signature, Box::new(run))?;
        self.procedures
            .insert(procedure.name.clone(), Arc::new(procedure));
        Ok(())
    }

    /// Reads the whole file and returns what is wrong with it, which is nothing for
    /// a healthy file.
    ///
    /// # Errors
    ///
    /// Fails if the file cannot be read, or is damaged so badly that the check
    /// cannot go on.
    pub fn check(&mut self) -> Result<Vec<String>> {
        no_panic(|| self.find_problems())
    }

    fn find_problems(&mut self) -> Result<Vec<String>> {
        let mut found = Vec::new();
        if !self.inner.check_integrity().map_err(storage)? {
            found.push("the file did not match its checksums and was repaired".to_owned());
            self.shelf = Shelf::default();
        }
        let transaction = self.inner.begin_read().map_err(storage)?;
        found.extend(Graph::read(&transaction, &RefCell::default())?.contradictions()?);
        Ok(found)
    }
}

/// Some damage makes redb panic, which must not end the program that uses the file. The
/// transaction ends without a commit then.
fn no_panic<T>(run: impl FnOnce() -> Result<T>) -> Result<T> {
    catch_unwind(AssertUnwindSafe(run))
        .unwrap_or_else(|_| Err(Error::Damaged("the storage cannot read it".into())))
}

/// Makes a new file under another name first, so that a power cut never leaves a
/// half-made file at `path`.
fn create(path: &Path) -> Result<()> {
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(format!(".new-{}", std::process::id()));
    let new = path.with_file_name(name);
    let result = redb::Database::create(&new)
        .map_err(storage)
        .and_then(|database| prepare(&database))
        .and_then(|()| {
            // Unlike a rename, a link never replaces a file that appeared meanwhile.
            match fs::hard_link(&new, path) {
                Err(error) if error.kind() == Io::AlreadyExists => Ok(()),
                // Some file systems, such as exFAT, have no links.
                Err(_) => fs::rename(&new, path).map_err(storage),
                Ok(()) => Ok(()),
            }
        });
    // After a rename there is nothing left to remove.
    let _ = fs::remove_file(&new);
    result
}
