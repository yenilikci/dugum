use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::fs;
use std::io::ErrorKind as Io;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;

use redb::{CompactionMode, ReadableDatabase, WriteTransaction};

use crate::ast::{IndexChange, Statement};
use crate::engine::{Engine, clock};
use crate::error::{Error, ErrorKind, QueryError, Result, failed, storage};
use crate::lexer::{Spot, tokens};
use crate::limits::{Bounds, Limits, Watch};
use crate::parser::parse;
use crate::plan::{Mode, Plan, Procedures, plan};
use crate::procedure::Procedure;
use crate::store::{Graph, Index, Kept, Shelf, Snapshot, copy, prepare, recognize};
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
    inner: Inner,
    procedures: Procedures,
    /// The plans of queries that ran before, by their text.
    plans: Mutex<HashMap<String, Arc<Plan>>>,
}

enum Inner {
    Writable(redb::Database),
    ReadOnly(redb::ReadOnlyDatabase),
}

impl fmt::Debug for Inner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Writable(_) => "Writable",
            Self::ReadOnly(_) => "ReadOnly",
        })
    }
}

impl Inner {
    fn reader(&self) -> &dyn ReadableDatabase {
        match self {
            Self::Writable(inner) => inner,
            Self::ReadOnly(inner) => inner,
        }
    }

    fn writer(&mut self) -> Result<&mut redb::Database> {
        match self {
            Self::Writable(inner) => Ok(inner),
            Self::ReadOnly(_) => Err(Error::ReadOnly),
        }
    }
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
            // If the file appeared meanwhile, it is the one to open.
            make_file(path, prepare)?;
        }
        let inner = no_panic(|| {
            let inner = redb::Database::open(path).map_err(not_opened)?;
            prepare(&inner)?;
            Ok(inner)
        })?;
        Ok(Self::new(inner))
    }

    /// Opens a database file that is there, to read only. Queries that would change something
    /// fail with [`Error::ReadOnly`], and so do [`Self::begin`], [`Self::check`] and
    /// [`Self::compact`].
    ///
    /// Any number of processes can have a file open like this at the same time, but none of
    /// them while another one has it open with [`Self::open`].
    ///
    /// If the last program that wrote to the file was killed, the storage has to tidy up
    /// first, once. That writes to the file, but does not change the graph.
    ///
    /// ```
    /// use dugum::{Database, Error};
    ///
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let folder = std::env::temp_dir().join(format!("dugum-read-{}", std::process::id()));
    /// # std::fs::create_dir(&folder)?;
    /// # let path = folder.join("graph.db");
    /// Database::open(&path)?.run("CREATE (:Person {name: 'Ada'})")?;
    /// let database = Database::open_read_only(&path)?;
    /// assert_eq!(database.run("MATCH (p) RETURN p.name")?.rows, [["Ada".into()]]);
    /// assert!(matches!(database.run("CREATE (:Person)"), Err(Error::ReadOnly)));
    /// # drop(database);
    /// # std::fs::remove_dir_all(folder)?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails if there is no file, if it cannot be read, if another process has it open to
    /// write, or if it is not a dugum database.
    pub fn open_read_only(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let inner = no_panic(|| {
            let mut inner = redb::ReadOnlyDatabase::open(path);
            if let Err(redb::DatabaseError::RepairAborted) = inner {
                drop(Self::open(path)?);
                inner = redb::ReadOnlyDatabase::open(path);
            }
            let inner = inner.map_err(not_opened)?;
            recognize(&inner)?;
            Ok(inner)
        })?;
        Ok(Self::with(Inner::ReadOnly(inner)))
    }

    /// `inner` has to be prepared.
    pub(crate) fn new(inner: redb::Database) -> Self {
        Self::with(Inner::Writable(inner))
    }

    fn with(inner: Inner) -> Self {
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
        self.run_in(None, query, parameters, Bounds::default())
    }

    /// Like [`Self::run_with`], but stops the query if it needs more than `limits` allow.
    /// None of its changes are kept then. For queries from people who do not know how much
    /// they ask for.
    ///
    /// ```
    /// use dugum::{Database, Limits, Parameters};
    ///
    /// # fn main() -> Result<(), dugum::Error> {
    /// let database = Database::in_memory()?;
    /// let mut limits = Limits::default();
    /// limits.rows = Some(1000);
    /// let query = "UNWIND range(1, 5000) AS i RETURN i";
    /// assert!(database.run_within(limits, query, &Parameters::new()).is_err());
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails for the same reasons as [`Self::run_with`], and with
    /// [`ErrorKind::LimitExceeded`] if the query was stopped.
    pub fn run_within(
        &self,
        limits: Limits,
        query: &str,
        parameters: &Parameters,
    ) -> Result<Answer> {
        let bounds = Bounds { limits, stop: None };
        self.run_in(None, query, parameters, bounds)
    }

    /// Like [`Self::run_within`], but also stops the query soon after another thread has set
    /// `stop` to true. For a query that somebody waits for and can give up on.
    ///
    /// ```
    /// use std::sync::atomic::{AtomicBool, Ordering};
    /// use std::thread;
    ///
    /// use dugum::{Database, Error, ErrorKind, Limits, Parameters};
    ///
    /// # fn main() -> Result<(), dugum::Error> {
    /// let database = Database::in_memory()?;
    /// let stop = AtomicBool::new(false);
    /// let answer = thread::scope(|scope| {
    ///     scope.spawn(|| stop.store(true, Ordering::Relaxed));
    ///     let query = "UNWIND range(1, 1000000) AS i UNWIND range(1, 1000000) AS j RETURN count(j)";
    ///     database.run_until(&stop, Limits::default(), query, &Parameters::new())
    /// });
    /// assert!(matches!(answer, Err(Error::Query(error)) if error.kind == ErrorKind::Stopped));
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails for the same reasons as [`Self::run_within`], and with [`ErrorKind::Stopped`] if
    /// the query was stopped. None of its changes are kept then. A query that was about to
    /// end can still succeed.
    pub fn run_until(
        &self,
        stop: &AtomicBool,
        limits: Limits,
        query: &str,
        parameters: &Parameters,
    ) -> Result<Answer> {
        let stop = Some(stop);
        self.run_in(None, query, parameters, Bounds { limits, stop })
    }

    /// Starts a transaction, in which any number of queries succeed or fail together.
    /// Waits until no other transaction writes.
    ///
    /// It also makes many small changes faster than [`Self::run`], as they wait for the
    /// disk only once.
    ///
    /// ```
    /// use dugum::{Database, Parameters, Value};
    ///
    /// # fn main() -> Result<(), dugum::Error> {
    /// let database = Database::in_memory()?;
    /// let mut transaction = database.begin()?;
    /// for name in ["Ada", "Charles"] {
    ///     let parameters = Parameters::from([("name".to_owned(), Value::from(name))]);
    ///     transaction.run_with("CREATE (:Person {name: $name})", &parameters)?;
    /// }
    /// transaction.commit()?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails if the file cannot be read or written, or if it is open to read only.
    pub fn begin(&self) -> Result<Transaction<'_>> {
        let mut transaction = no_panic(|| self.begin_write())?;
        transaction.began = Some(clock());
        Ok(transaction)
    }

    fn begin_write(&self) -> Result<Transaction<'_>> {
        let Inner::Writable(inner) = &self.inner else {
            return Err(Error::ReadOnly);
        };
        let inner = inner.begin_write().map_err(storage)?;
        Ok(Transaction {
            database: self,
            open: Some((inner, self.shelf.begin_write())),
            began: None,
        })
    }

    /// Runs a query in `transaction`, or in one of its own.
    fn run_in(
        &self,
        transaction: Option<&mut Transaction<'_>>,
        query: &str,
        parameters: &Parameters,
        bounds: Bounds<'_>,
    ) -> Result<Answer> {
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
                Some(plan) => self.run_plan(transaction, &plan, parameters, bounds),
                None => self.run_tokens(transaction, query, tokens, parameters, bounds),
            })
        };
        // WebAssembly has no threads. A stack that is too small ends the program there.
        if is_flat || cfg!(target_family = "wasm") {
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
        transaction: Option<&mut Transaction<'_>>,
        query: &str,
        tokens: Vec<Spot>,
        parameters: &Parameters,
        bounds: Bounds<'_>,
    ) -> Result<Answer> {
        let (parsed, mode) = match parse(query, tokens)? {
            Statement::Query(parsed) => (parsed, Mode::Run),
            Statement::Explain(parsed, false) => (parsed, Mode::Explain),
            Statement::Explain(parsed, true) => (parsed, Mode::Profile),
            Statement::ChangeIndex(change) => {
                if let Some(transaction) = transaction {
                    transaction.change_index(&change)?;
                } else {
                    let mut transaction = self.begin_write()?;
                    if transaction.change_index(&change)? {
                        transaction.commit()?;
                    }
                }
                return Ok(Answer::default());
            }
            Statement::ShowIndexes => {
                if let Some(transaction) = transaction {
                    return transaction
                        .keep_open(|inner, kept| show_indexes(&Graph::write(inner, kept)?));
                }
                let snapshot = Arc::new(Snapshot::new(self.inner.reader())?);
                return show_indexes(&Graph::read(snapshot, &RefCell::default()));
            }
        };
        let plan = plan(&parsed, mode, query, &self.procedures)?;
        if query.len() > LONGEST_KEPT_QUERY {
            return self.run_plan(transaction, &plan, parameters, bounds);
        }
        let plan = Arc::new(plan);
        let mut plans = self.plans();
        if plans.len() >= MOST_PLANS {
            plans.clear();
        }
        plans.insert(query.to_owned(), plan.clone());
        drop(plans);
        self.run_plan(transaction, &plan, parameters, bounds)
    }

    fn run_plan(
        &self,
        transaction: Option<&mut Transaction<'_>>,
        plan: &Plan,
        parameters: &Parameters,
        bounds: Bounds<'_>,
    ) -> Result<Answer> {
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
        let rows = if let Some(transaction) = transaction {
            transaction.run_plan(plan, parameters, bounds)?
        } else if plan.writes {
            let mut transaction = self.begin_write()?;
            let rows = transaction.run_plan(plan, parameters, bounds)?;
            transaction.commit()?;
            rows
        } else {
            let (snapshot, kept) = self.shelf.begin_read(self.inner.reader())?;
            let kept = RefCell::new(kept);
            let mut graph = Graph::read(snapshot, &kept);
            graph.watch = Watch::new(bounds)?;
            let rows = Engine::new(graph, parameters, plan.number, None).run(plan);
            self.shelf.put_back(kept.into_inner());
            rows?
        };
        Ok(Answer {
            columns: plan.shown_columns(),
            rows,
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
    /// Fails if the file cannot be read, is open to read only, or is damaged so badly that
    /// the check cannot go on.
    pub fn check(&mut self) -> Result<Vec<String>> {
        no_panic(|| self.find_problems())
    }

    /// Makes the file as small as it gets. A file grows in large steps, and the space of
    /// what was deleted stays in it, so this pays off after loading or deleting a lot.
    ///
    /// # Errors
    ///
    /// Fails if the file cannot be read or written, or if it is open to read only. The data
    /// stays as it was then.
    pub fn compact(&mut self) -> Result<()> {
        // The snapshot on it would count as a query that still runs.
        self.shelf = Shelf::default();
        no_panic(|| {
            let inner = self.inner.writer()?;
            while inner.compact(CompactionMode::Maximum).map_err(storage)? {}
            Ok(())
        })
    }

    /// Copies the graph, as it is now, into a new file. Others can read and write meanwhile.
    ///
    /// The copy is a database like any other: to go back to it, open it, or put it in the
    /// place of the first file while no program has that open. A power cut never leaves a
    /// part of a copy at `path`.
    ///
    /// ```
    /// use dugum::Database;
    ///
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// # let folder = std::env::temp_dir().join(format!("dugum-doc-{}", std::process::id()));
    /// # std::fs::create_dir(&folder)?;
    /// # let path = folder.join("backup.db");
    /// let database = Database::in_memory()?;
    /// database.run("CREATE (:Person {name: 'Ada'})")?;
    /// database.back_up(&path)?;
    /// let copy = Database::open(&path)?;
    /// assert_eq!(copy.run("MATCH (p) RETURN p.name")?.rows, [["Ada".into()]]);
    /// # drop(copy);
    /// # std::fs::remove_dir_all(folder)?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails if there is already a file at `path`, or if one of the files cannot be read or
    /// written.
    pub fn back_up(&self, path: impl AsRef<Path>) -> Result<()> {
        let path = path.as_ref();
        let is_new = !path.try_exists().map_err(storage)?
            && no_panic(|| make_file(path, |new| copy(self.inner.reader(), new)))?;
        if is_new {
            Ok(())
        } else {
            let problem = format!("there is already a file {}", path.display());
            Err(storage(std::io::Error::new(Io::AlreadyExists, problem)))
        }
    }

    fn find_problems(&mut self) -> Result<Vec<String>> {
        let mut found = Vec::new();
        self.shelf = Shelf::default();
        if !self.inner.writer()?.check_integrity().map_err(storage)? {
            found.push("the file did not match its checksums and was repaired".to_owned());
        }
        let snapshot = Arc::new(Snapshot::new(self.inner.reader())?);
        found.extend(Graph::read(snapshot, &RefCell::default()).contradictions()?);
        Ok(found)
    }
}

/// Several queries that succeed or fail together, from [`Database::begin`].
///
/// Its queries see the changes of those before them. Other queries see none of them until
/// [`Self::commit`] has returned. Without a commit, all changes are undone when this is
/// dropped. A query that fails also undoes all of them, and ends the transaction.
///
/// Until it ends, queries outside of it can read, but those that write wait. On the thread
/// that has the transaction, such a [`Database::run`] waits for ever.
#[must_use = "without a commit, its changes are undone"]
pub struct Transaction<'d> {
    database: &'d Database,
    /// `None` after a query failed.
    open: Option<(WriteTransaction, Kept)>,
    /// When it began, in nanoseconds since 1970. `None` if it is only for one query.
    began: Option<i128>,
}

impl fmt::Debug for Transaction<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Transaction").finish_non_exhaustive()
    }
}

impl Transaction<'_> {
    /// Runs a query without parameters.
    ///
    /// # Errors
    ///
    /// See [`Self::run_with`].
    pub fn run(&mut self, query: &str) -> Result<Answer> {
        self.run_with(query, &Parameters::new())
    }

    /// Runs a query. Its changes are not on the disk before [`Self::commit`].
    ///
    /// # Errors
    ///
    /// Fails for the same reasons as [`Database::run_with`], and with
    /// [`Error::RolledBack`] if a query failed before.
    pub fn run_with(&mut self, query: &str, parameters: &Parameters) -> Result<Answer> {
        let database = self.database;
        let result = database.run_in(Some(self), query, parameters, Bounds::default());
        if result.is_err() {
            self.roll_back();
        }
        result
    }

    /// Ends the transaction: when this returns, all of its changes are on the disk, and
    /// after an error none of them are.
    ///
    /// # Errors
    ///
    /// Fails if the file cannot be written, or with [`Error::RolledBack`] if a query
    /// failed.
    pub fn commit(mut self) -> Result<()> {
        let (inner, kept) = self.open.take().ok_or(Error::RolledBack)?;
        no_panic(|| self.database.shelf.commit(inner, kept))
    }

    fn roll_back(&mut self) {
        let open = self.open.take();
        // Nothing of it is in the file, so there is nothing to do about an error.
        let _ = no_panic(|| {
            drop(open);
            Ok(())
        });
    }

    fn run_plan(
        &mut self,
        plan: &Plan,
        parameters: &Parameters,
        bounds: Bounds<'_>,
    ) -> Result<Vec<Vec<Value>>> {
        let began = self.began;
        self.keep_open(|inner, kept| {
            let mut graph = Graph::write(inner, kept)?;
            graph.watch = Watch::new(bounds)?;
            Engine::new(graph, parameters, plan.number, began).run(plan)
        })
    }

    /// Runs something in the transaction, which ends if that fails or panics.
    fn keep_open<T>(
        &mut self,
        run: impl FnOnce(&WriteTransaction, &RefCell<Kept>) -> Result<T>,
    ) -> Result<T> {
        let (inner, kept) = self.open.take().ok_or(Error::RolledBack)?;
        let kept = RefCell::new(kept);
        let result = run(&inner, &kept)?;
        self.open = Some((inner, kept.into_inner()));
        Ok(result)
    }

    fn change_index(&mut self, change: &IndexChange) -> Result<bool> {
        self.keep_open(|inner, kept| change_index(Graph::write(inner, kept)?, change))
    }
}

impl Drop for Transaction<'_> {
    fn drop(&mut self) {
        self.roll_back();
    }
}

/// Returns whether it changed something.
fn change_index(mut graph: Graph<'_>, change: &IndexChange) -> Result<bool> {
    let IndexChange {
        label, property, ..
    } = change;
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
        (None, false) if change.lenient => return Ok(false),
        (None, false) => return problem(missing, "there is no index"),
        // A constraint does all that an index does.
        (Some(found), true) if change.lenient && (found.unique || !wanted.unique) => {
            return Ok(false);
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
    Ok(true)
}

fn show_indexes(graph: &Graph<'_>) -> Result<Answer> {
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

fn not_opened(error: redb::DatabaseError) -> Error {
    match error {
        redb::DatabaseError::Storage(redb::StorageError::Io(e)) if e.kind() == Io::InvalidData => {
            Error::NotDugum
        }
        other => storage(other),
    }
}

/// Some damage makes redb panic, which must not end the program that uses the file. The
/// transaction ends without a commit then.
fn no_panic<T>(run: impl FnOnce() -> Result<T>) -> Result<T> {
    catch_unwind(AssertUnwindSafe(run))
        .unwrap_or_else(|_| Err(Error::Damaged("the storage cannot read it".into())))
}

/// Makes and fills a new file under another name first, so that a power cut never leaves a
/// half-made file at `path`. Returns false if another file appeared there meanwhile.
fn make_file(path: &Path, fill: impl FnOnce(&redb::Database) -> Result<()>) -> Result<bool> {
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(format!(".new-{}", std::process::id()));
    let new = path.with_file_name(name);
    let result = redb::Database::create(&new)
        .map_err(storage)
        .and_then(|database| fill(&database))
        .and_then(|()| {
            // Unlike a rename, a link never replaces a file that appeared meanwhile.
            match fs::hard_link(&new, path) {
                Err(error) if error.kind() == Io::AlreadyExists => Ok(false),
                // Some file systems, such as exFAT, have no links.
                Err(_) => fs::rename(&new, path).map(|()| true).map_err(storage),
                Ok(()) => Ok(true),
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
    const TYPE_COUNTS: TableDefinition<'static, u32, u64> = TableDefinition::new("type_counts");
    const INDEXES: TableDefinition<'static, (u32, u32), bool> = TableDefinition::new("indexes");
    const ENTRIES: TableDefinition<'static, (u32, u32, &'static [u8], u64), ()> =
        TableDefinition::new("index_entries");

    type Damage = fn(&WriteTransaction) -> std::result::Result<(), redb::Error>;

    #[test]
    fn a_check_names_every_contradiction() {
        let damages: [(Damage, &[&str]); 10] = [
            (|_| Ok(()), &[]),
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
                    transaction.open_table(TYPE_COUNTS)?.pop_first()?;
                    transaction.open_table(TYPE_COUNTS)?.insert(1000, 2)?;
                    Ok(())
                },
                &["the count of a relationship type is wrong"],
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
                    transaction.open_table(NODES)?.pop_last()?; // The only one without a label.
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
            let transaction = database.begin_write().unwrap().open.take().unwrap().0;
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
            "(a)-->(b)-->(c)",
            "(a)-->(b)-[:S]->(c:B)",
            "(a)<--(b)<-[:R]-(c:A)",
            "(a)-->(b)<--(c)",
            "(a)-->(b)-[:R]->(c)-->(d:A:B)",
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
                for has_lists in [false, true] {
                    let kept = RefCell::new(Kept::without_room(has_lists));
                    let (snapshot, _) = database.shelf.begin_read(database.inner.reader()).unwrap();
                    let graph = Graph::read(snapshot, &kept);
                    let rows = Engine::new(graph, &parameters, plan.number, None)
                        .run(&plan)
                        .unwrap();
                    assert!(!rows.is_empty(), "{query}");
                    assert_eq!(rows, usual.rows, "{query}");
                }
            }
        }
    }

    #[test]
    fn types_are_counted_again_after_an_older_release() {
        // What a release that does not know the counts can leave behind.
        let changes: [Damage; 3] = [
            |transaction| {
                transaction.delete_table(TYPE_COUNTS)?;
                Ok(())
            },
            |transaction| {
                for table in ["outgoing", "incoming"] {
                    let table: TableDefinition<'_, (u64, u32, u64), u64> =
                        TableDefinition::new(table);
                    transaction.open_table(table)?.pop_first()?;
                }
                let relationships: TableDefinition<'_, u64, &[u8]> =
                    TableDefinition::new("relationships");
                transaction.open_table(relationships)?.pop_first()?;
                Ok(())
            },
            |transaction| {
                let meta: TableDefinition<'_, &str, u64> = TableDefinition::new("meta");
                transaction.open_table(meta)?.remove("counted_until")?;
                let mut counts = transaction.open_table(TYPE_COUNTS)?;
                let (first, last) = (
                    counts.first()?.unwrap().0.value(),
                    counts.last()?.unwrap().0.value(),
                );
                counts.insert(first, 1)?;
                counts.insert(last, 2)?;
                Ok(())
            },
        ];
        for (at, (change, expected)) in changes
            .into_iter()
            .zip([[2, 1], [1, 1], [2, 1]])
            .enumerate()
        {
            let mut database = Database::in_memory().unwrap();
            database
                .run("CREATE (a)-[:R]->(a), (a)-[:R]->(a), (a)-[:S]->(a)")
                .unwrap();
            let transaction = database.begin_write().unwrap().open.take().unwrap().0;
            change(&transaction).unwrap();
            transaction.commit().unwrap();
            let count = |database: &Database| {
                let query = "MATCH ()-[r]->() RETURN type(r) AS t, count(r) AS n ORDER BY t";
                let rows = database.run(query).unwrap().rows;
                let expected = [("R", expected[0]), ("S", expected[1])];
                assert_eq!(rows, expected.map(|(t, n)| [t.into(), n.into()]), "{at}");
            };
            // As in a file that is open to read only, and then as after opening it to write.
            count(&database);
            prepare(database.inner.writer().unwrap()).unwrap();
            count(&database);
            database.run("CREATE (a)-[:S]->(a)-[:S]->(a)").unwrap();
            database
                .run("MATCH ()-[r:S]->() WITH r LIMIT 2 DELETE r")
                .unwrap();
            count(&database);
            assert!(database.check().unwrap().is_empty(), "{at}");
        }
    }
}
