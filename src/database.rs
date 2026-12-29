use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::ErrorKind as Io;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;

use redb::CompactionMode;

use crate::ast::{IndexChange, Statement};
use crate::engine::Engine;
use crate::error::{Error, ErrorKind, QueryError, Result, failed, storage};
use crate::lexer::{Spot, tokens};
use crate::parser::parse;
use crate::plan::{Plan, Procedures, plan};
use crate::procedure::Procedure;
use crate::store::{Graph, Index, Kept, Shelf, Snapshot, prepare};
use crate::value::Value;

/// Queries with at most this many tokens cannot be nested deep enough to need much of
/// the stack.
const SHORT_QUERY: usize = 40;
/// The same for a plan that is ready. Each level takes at most 21 KB without
/// optimization, so both need less than 800 KB.
const FLAT_PLAN: usize = 30;
/// Enough for the limits in parser.rs, with room to spare, also without optimization.
/// Only what a query uses becomes real memory.
const STACK: usize = 64 << 20;

/// How many plans are kept, each of a query with at most this many bytes.
const MOST_PLANS: usize = 256;
const LONGEST_KEPT_QUERY: usize = 4096;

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
    /// Before the storage, so that it lets go of the file first.
    shelf: Shelf,
    inner: redb::Database,
    procedures: Procedures,
    /// The plans of queries that ran before, by their text.
    plans: Mutex<HashMap<String, Arc<Plan>>>,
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
        Ok(Self::new(inner))
    }

    /// `inner` has to be prepared.
    pub(crate) fn new(inner: redb::Database) -> Self {
        Self {
            inner,
            procedures: Procedures::new(),
            shelf: Shelf::default(),
            plans: Mutex::default(),
        }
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
        Ok(Self::new(inner))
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
        let plan = self.plans().get(query).cloned();
        let tokens = if plan.is_some() {
            Vec::new()
        } else {
            tokens(query)?
        };
        let is_flat = plan
            .as_ref()
            .map_or(tokens.len() <= SHORT_QUERY, |plan| plan.depth <= FLAT_PLAN);
        let run = || {
            no_panic(|| match plan {
                Some(plan) => self.run_plan(&plan, parameters),
                None => self.run_tokens(query, tokens, parameters),
            })
        };
        if is_flat {
            return run();
        }
        // Whoever calls this can have any stack, so long queries bring their own.
        thread::scope(|scope| {
            let running = thread::Builder::new()
                .stack_size(STACK)
                .spawn_scoped(scope, run)
                .map_err(storage)?;
            running.join().unwrap_or_else(|panic| resume_unwind(panic))
        })
    }

    fn plans(&self) -> MutexGuard<'_, HashMap<String, Arc<Plan>>> {
        self.plans.lock().unwrap_or_else(PoisonError::into_inner)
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
        if query.len() > LONGEST_KEPT_QUERY {
            return self.run_plan(&plan, parameters);
        }
        let plan = Arc::new(plan);
        let mut plans = self.plans();
        if plans.len() >= MOST_PLANS {
            plans.clear();
        }
        plans.insert(query.to_owned(), plan.clone());
        drop(plans);
        self.run_plan(&plan, parameters)
    }

    fn run_plan(&self, plan: &Plan, parameters: &Parameters) -> Result<Answer> {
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
            let kept = RefCell::new(self.shelf.begin_write());
            let rows = Engine::new(Graph::write(&transaction, &kept)?, parameters, plan.number)
                .run(plan)?;
            self.shelf.commit(transaction, kept.into_inner())?;
            rows
        } else {
            let (snapshot, kept) = self.shelf.begin_read(&self.inner)?;
            let kept = RefCell::new(kept);
            let rows = Engine::new(Graph::read(snapshot, &kept), parameters, plan.number).run(plan);
            self.shelf.put_back(kept.into_inner());
            rows?
        };
        Ok(Answer {
            columns: plan.columns.clone(),
            rows,
        })
    }

    fn change_index(&self, change: &IndexChange) -> Result<Answer> {
        let IndexChange {
            label, property, ..
        } = change;
        let transaction = self.inner.begin_write().map_err(storage)?;
        // Of what is kept, an index changes only the routes, but those of all queries.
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
        self.shelf.commit(transaction, kept.into_inner())?;
        Ok(Answer::default())
    }

    fn show_indexes(&self) -> Result<Answer> {
        let kept = RefCell::default();
        let graph = Graph::read(Arc::new(Snapshot::new(&self.inner)?), &kept);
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
        // A plan holds the procedures that it calls.
        self.plans().clear();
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

    /// Makes the file as small as it gets. A file grows in large steps, and the space of
    /// what was deleted stays in it, so this pays off after loading or deleting a lot.
    ///
    /// # Errors
    ///
    /// Fails if the file cannot be read or written. The data stays as it was then.
    pub fn compact(&mut self) -> Result<()> {
        // The snapshot on it would count as a query that still runs.
        self.shelf = Shelf::default();
        no_panic(|| {
            while self
                .inner
                .compact(CompactionMode::Maximum)
                .map_err(storage)?
            {}
            Ok(())
        })
    }

    fn find_problems(&mut self) -> Result<Vec<String>> {
        let mut found = Vec::new();
        self.shelf = Shelf::default();
        if !self.inner.check_integrity().map_err(storage)? {
            found.push("the file did not match its checksums and was repaired".to_owned());
        }
        let snapshot = Arc::new(Snapshot::new(&self.inner)?);
        found.extend(Graph::read(snapshot, &RefCell::default()).contradictions()?);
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

#[cfg(test)]
mod tests {
    use redb::{ReadableTable as _, TableDefinition, WriteTransaction};

    use super::*;

    const NODES: TableDefinition<'static, u64, &'static [u8]> = TableDefinition::new("nodes");
    const OUTGOING: TableDefinition<'static, (u64, u32, u64), u64> =
        TableDefinition::new("outgoing");
    const LABELS: TableDefinition<'static, (u32, u64), ()> = TableDefinition::new("labels");
    const COUNTS: TableDefinition<'static, u32, u64> = TableDefinition::new("label_counts");
    const INDEXES: TableDefinition<'static, (u32, u32), bool> = TableDefinition::new("indexes");
    const ENTRIES: TableDefinition<'static, (u32, u32, &'static [u8], u64), ()> =
        TableDefinition::new("index_entries");

    type Damage = fn(&WriteTransaction) -> std::result::Result<(), redb::Error>;

    #[test]
    fn a_check_names_every_contradiction() {
        let nothing: Damage = |_| Ok(());
        let damages: [(Damage, &[&str]); 9] = [
            (nothing, &[]),
            (
                |transaction| {
                    let mut labels = transaction.open_table(LABELS)?;
                    labels.pop_first()?;
                    Ok(())
                },
                &[
                    "is missing from the index of label",
                    "nodes without that label",
                ],
            ),
            (
                |transaction| {
                    let mut labels = transaction.open_table(LABELS)?;
                    let (label, _) = labels.first()?.unwrap().0.value();
                    labels.insert((label, 1000), ())?;
                    Ok(())
                },
                &["the label index has nodes without that label"],
            ),
            (
                |transaction| {
                    let mut counts = transaction.open_table(COUNTS)?;
                    let label = counts.first()?.unwrap().0.value();
                    counts.insert(label, 7)?;
                    Ok(())
                },
                &["is not 2"],
            ),
            (
                |transaction| {
                    transaction.open_table(ENTRIES)?.pop_first()?;
                    Ok(())
                },
                &[
                    "is missing from the index of property",
                    "do not belong there",
                ],
            ),
            (
                |transaction| {
                    let mut indexes = transaction.open_table(INDEXES)?;
                    let index = indexes.first()?.unwrap().0.value();
                    indexes.insert(index, true)?;
                    Ok(())
                },
                &["more than one `A` has the `i` 1"],
            ),
            (
                |transaction| {
                    transaction.open_table(OUTGOING)?.pop_first()?;
                    Ok(())
                },
                &["is missing from a node's list", "that does not exist"],
            ),
            (
                |transaction| {
                    let mut outgoing = transaction.open_table(OUTGOING)?;
                    let (start, kind, _) = outgoing.first()?.unwrap().0.value();
                    outgoing.insert((start, kind, 1000), start)?;
                    Ok(())
                },
                &["a node lists a relationship that does not exist"],
            ),
            (
                |transaction| {
                    // The only node without a label.
                    transaction.open_table(NODES)?.pop_last()?;
                    Ok(())
                },
                &["has no node"],
            ),
        ];
        for (at, (damage, problems)) in damages.into_iter().enumerate() {
            let mut database = Database::in_memory().unwrap();
            for query in [
                "CREATE INDEX FOR (a:A) ON (a.i)",
                "CREATE (:A {i: 1})-[:R]->(:A {i: 1})",
                "MATCH (a:A) WITH a LIMIT 1 CREATE (a)-[:R]->()",
            ] {
                database.run(query).unwrap();
            }
            let transaction = database.inner.begin_write().unwrap();
            damage(&transaction).unwrap();
            transaction.commit().unwrap();
            let found = database.check().unwrap();
            assert_eq!(found.len(), problems.len(), "{at}: {found:?}");
            for (found, words) in found.iter().zip(problems) {
                assert!(found.contains(words), "{at}: {found}");
            }
        }
    }

    #[test]
    fn answers_are_the_same_without_room_to_keep_anything() {
        let database = Database::in_memory().unwrap();
        for query in [
            "CREATE INDEX FOR (a:A) ON (a.i)",
            "UNWIND range(0, 29) AS i CREATE (a:A {i: i, k: i % 3})",
            "MATCH (a:A) WHERE a.i % 2 = 0 SET a:B, a.k = 'text'",
            "MATCH (a), (b) WHERE (a.i * 7 + b.i * 3) % 5 = 0 CREATE (a)-[:R]->(b)",
            "MATCH (a), (b) WHERE (a.i + b.i * 2) % 7 = 1 CREATE (a)-[:S]->(b)",
        ] {
            database.run(query).unwrap();
        }
        let parameters = Parameters::from([("i".to_owned(), Value::from(vec![Value::from(4)]))]);
        for pattern in [
            "(a:A)",
            "(a:B)-[:R]->(b)",
            "(a)-->(b:B)",
            "(a)-->(b)-[:S]-(c:B)",
            "(a)-[:R]->(b)-->(c)-->(a)",
            "(a)--(b)--(c)--(a:B)",
            "(a)-[:R|S]->(b)-->(a)",
            "(a)-[:R*1..2]->(b {k: 1})",
            "(a:A) WHERE 3 < a.i <= 20",
            "(a:A)-->(b) WHERE a.i IN $i",
        ] {
            for results in [
                "count(*) AS n",
                "a.k AS k, count(*) AS n ORDER BY n",
                "a.i AS i, sum(a.i), count(DISTINCT a.k) ORDER BY i",
            ] {
                let query = format!("MATCH {pattern} RETURN {results}");
                let usual = database.run_with(&query, &parameters).unwrap();
                let plan = database.plans()[&query].clone();
                let kept = RefCell::new(Kept::without_room());
                let (snapshot, _) = database.shelf.begin_read(&database.inner).unwrap();
                let graph = Graph::read(snapshot, &kept);
                let rows = Engine::new(graph, &parameters, plan.number)
                    .run(&plan)
                    .unwrap();
                assert!(!rows.is_empty(), "{query}");
                assert_eq!(rows, usual.rows, "{query}");
            }
        }
    }
}
