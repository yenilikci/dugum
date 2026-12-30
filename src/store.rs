//! The graph in redb tables, seen from inside one transaction.

use std::cell::RefCell;
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::ops::Bound;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use redb::{
    Key, ReadOnlyTable, ReadTransaction, ReadableDatabase, ReadableTable, ReadableTableMetadata,
    Table, TableDefinition, TableError, TableHandle, WriteTransaction,
};

use crate::codec::{KeyRange, NodeRecord, Properties, RelationshipRecord, index_key};
use crate::dense::{Dense, Hop, Nearby, QuickMap, Span, has_bit, set_bit};
use crate::error::{Error, ErrorKind, Result, failed, storage};
use crate::eval::deleted;
use crate::limits::Watch;
use crate::matcher::Route;
use crate::value::Value;

/// The layout of the tables and of the records in them.
const FORMAT: u64 = 2;
/// The same without the tables of the property indexes.
const FORMAT_WITHOUT_INDEXES: u64 = 1;

type Meta = TableDefinition<'static, &'static str, u64>;
type Names = TableDefinition<'static, u32, &'static str>;
type NameIds = TableDefinition<'static, &'static str, u32>;
type Records = TableDefinition<'static, u64, &'static [u8]>;
/// (node, type, relationship) to the node at the other end.
type Ends = TableDefinition<'static, (u64, u32, u64), u64>;
type Labels = TableDefinition<'static, (u32, u64), ()>;
type Counts = TableDefinition<'static, u32, u64>;
/// (label, property) to whether the values are unique.
type Indexes = TableDefinition<'static, (u32, u32), bool>;
type EntryKey = (u32, u32, &'static [u8], u64);
/// (label, property, key of the value, node).
type Entries = TableDefinition<'static, EntryKey, ()>;

const META: Meta = TableDefinition::new("meta");
/// Labels, types and property names share one list of names.
const NAMES: Names = TableDefinition::new("names");
const NAME_IDS: NameIds = TableDefinition::new("name_ids");
const NODES: Records = TableDefinition::new("nodes");
const RELATIONSHIPS: Records = TableDefinition::new("relationships");
const OUTGOING: Ends = TableDefinition::new("outgoing");
const INCOMING: Ends = TableDefinition::new("incoming");
const LABELS: Labels = TableDefinition::new("labels");
const LABEL_COUNTS: Counts = TableDefinition::new("label_counts");
/// Read it with [`stored_types`], as older releases do not keep it up to date.
const TYPE_COUNTS: Counts = TableDefinition::new("type_counts");
const INDEXES: Indexes = TableDefinition::new("indexes");
const INDEX_ENTRIES: Entries = TableDefinition::new("index_entries");

struct ReadTables {
    names: ReadOnlyTable<u32, &'static str>,
    name_ids: ReadOnlyTable<&'static str, u32>,
    nodes: ReadOnlyTable<u64, &'static [u8]>,
    relationships: ReadOnlyTable<u64, &'static [u8]>,
    outgoing: ReadOnlyTable<(u64, u32, u64), u64>,
    incoming: ReadOnlyTable<(u64, u32, u64), u64>,
    labels: ReadOnlyTable<(u32, u64), ()>,
    label_counts: ReadOnlyTable<u32, u64>,
    index_entries: ReadOnlyTable<EntryKey, ()>,
}

struct WriteTables<'t> {
    meta: Table<'t, &'static str, u64>,
    names: Table<'t, u32, &'static str>,
    name_ids: Table<'t, &'static str, u32>,
    nodes: Table<'t, u64, &'static [u8]>,
    relationships: Table<'t, u64, &'static [u8]>,
    links: RefCell<Links<'t>>,
    labels: Table<'t, (u32, u64), ()>,
    label_counts: Table<'t, u32, u64>,
    type_counts: Table<'t, u32, u64>,
    indexes: Table<'t, (u32, u32), bool>,
    index_entries: Table<'t, EntryKey, ()>,
}

/// The relationships at each node, by node, type and relationship.
struct Links<'t> {
    outgoing: Table<'t, (u64, u32, u64), u64>,
    incoming: Table<'t, (u64, u32, u64), u64>,
    /// New ones that are not in the tables yet: start, type, relationship and end.
    new: Vec<(u64, u32, u64, u64)>,
}

impl Links<'_> {
    /// Stores the new ones. That is faster in the order of the keys than one by one.
    fn store(&mut self) -> Result<()> {
        self.new.sort_unstable();
        for (start, kind, id, end) in &self.new {
            self.outgoing
                .insert((*start, *kind, *id), *end)
                .map_err(storage)?;
        }
        self.new
            .sort_unstable_by_key(|(_, kind, id, end)| (*end, *kind, *id));
        for (start, kind, id, end) in self.new.drain(..) {
            self.incoming
                .insert((end, kind, id), start)
                .map_err(storage)?;
        }
        Ok(())
    }
}

/// The tables as they were at one moment, open to read.
pub(crate) struct Snapshot {
    /// For the tables that few queries need.
    transaction: ReadTransaction,
    tables: ReadTables,
    indexes: Vec<Index>,
}

impl Snapshot {
    pub(crate) fn new(database: &dyn ReadableDatabase) -> Result<Self> {
        let transaction = database.begin_read().map_err(storage)?;
        let tables = ReadTables {
            names: transaction.open_table(NAMES).map_err(storage)?,
            name_ids: transaction.open_table(NAME_IDS).map_err(storage)?,
            nodes: transaction.open_table(NODES).map_err(storage)?,
            relationships: transaction.open_table(RELATIONSHIPS).map_err(storage)?,
            outgoing: transaction.open_table(OUTGOING).map_err(storage)?,
            incoming: transaction.open_table(INCOMING).map_err(storage)?,
            labels: transaction.open_table(LABELS).map_err(storage)?,
            label_counts: transaction.open_table(LABEL_COUNTS).map_err(storage)?,
            index_entries: transaction.open_table(INDEX_ENTRIES).map_err(storage)?,
        };
        let indexes = read_indexes(&transaction.open_table(INDEXES).map_err(storage)?)?;
        Ok(Self {
            transaction,
            tables,
            indexes,
        })
    }

    /// The number of relationships of each type, if the file has it.
    fn type_counts(&self) -> Result<Option<BTreeMap<u32, u64>>> {
        let counts = match self.transaction.open_table(TYPE_COUNTS) {
            Err(TableError::TableDoesNotExist(_)) => return Ok(None),
            counts => counts.map_err(storage)?,
        };
        let meta = self.transaction.open_table(META).map_err(storage)?;
        stored_types(&meta, &counts, &self.tables.relationships)
    }
}

enum Tables<'t> {
    Read(Arc<Snapshot>),
    Write(Box<WriteTables<'t>>),
}

/// Runs the same code on a table of either kind of transaction.
macro_rules! on {
    ($graph:expr, $table:ident => $use:expr) => {
        match &$graph.tables {
            Tables::Read(snapshot) => {
                let $table = &snapshot.tables.$table;
                $use
            }
            Tables::Write(tables) => {
                let $table = &tables.$table;
                $use
            }
        }
    };
}

/// Like [`on!`], for the tables in [`Links`].
macro_rules! on_links {
    ($graph:expr, $table:ident => $use:expr) => {
        match &$graph.tables {
            Tables::Read(snapshot) => {
                let $table = &snapshot.tables.$table;
                $use
            }
            Tables::Write(tables) => {
                let mut links = tables.links.borrow_mut();
                links.store()?;
                let $table = &links.$table;
                $use
            }
        }
    };
}

/// How many new relationships wait at most until they are stored in [`Links`], in 128 MB. In a
/// graph larger than the cache, each run can touch most of a table, so few long ones are best.
const MOST_NEW: usize = 1 << 22;

/// How many bytes the relationships that are kept take at most.
const MOST_KEPT: usize = 32 << 20;
/// How many bytes the labels and the numbers of relationships take at most. They have little
/// for each node, but only help if they have all of them, so they get room of their own.
const MOST_IN_LISTS: usize = 64 << 20;
/// To read all relationships takes about as long as to look up this part of them.
const LOOK_UPS: u64 = 16;

/// How many bytes the nodes that are kept take at most. A node counts as this much more
/// than its record, for its place in the map.
const MOST_NODE_BYTES: usize = 32 << 20;
const NODE_BYTES: usize = 48;
/// Longer text is not kept as the value of a property, only in the record of its node.
const LONGEST_KEPT_TEXT: usize = 64;

/// How many routes are kept at most. Those of plans that nobody uses any more stay too.
const MOST_ROUTES: usize = 1024;

/// How many keys of indexes are kept at most, and how many nodes for each.
const MOST_SOUGHT: usize = 1 << 16;
const MOST_FOR_KEY: usize = 16;

/// How many ids [`Graph::batches`] hands over at a time, at first and at most. A search
/// that stops early should not read many for nothing.
const FIRST_BATCH: usize = 64;
const MOST_IN_BATCH: usize = 1024;

/// What queries ask for again and again. A change to the graph takes out what it affects.
#[derive(Default)]
pub(crate) struct Kept {
    /// The state of the graph that it belongs to, if other queries may use it.
    version: Option<u64>,
    /// Whether this transaction changed something that is kept here.
    changed: bool,
    /// Whether there was no room for something.
    full: bool,
    /// The places in `nearby`, by direction and type.
    sides: QuickMap<(Direction, Option<u32>), usize>,
    nearby: Vec<Nearby>,
    /// How many relationships each node has on a side, by the place of that in `nearby`, or
    /// how many of them lead to a node with a label.
    degrees: QuickMap<(usize, Option<u32>), Degrees>,
    /// What counts towards [`MOST_KEPT`].
    size: usize,
    /// What counts towards [`MOST_IN_LISTS`].
    list_size: usize,
    /// The nodes with a label, or all nodes.
    labels: QuickMap<Option<u32>, Labelled>,
    /// The records of nodes. A change to a node takes out only that one.
    nodes: QuickMap<u64, Box<[u8]>>,
    /// The values of properties, by name and node. They count as nodes.
    columns: QuickMap<u32, Dense<Value>>,
    node_bytes: usize,
    /// The nodes under one key of an index, by label and property. A change to any node
    /// empties it.
    sought: QuickMap<(u32, u32), Keys>,
    /// How many keys are in it.
    sought_keys: usize,
    /// How many nodes an index lists, by label and property. A change to a node adjusts it.
    listed: QuickMap<(u32, u32), u64>,
    /// The nodes that this transaction changed.
    changed_nodes: Vec<u64>,
    names: KnownNames,
    /// The ways to find patterns, by the number of the plan and the address of the pattern
    /// in it. There is none if the graph lacks a label of the pattern.
    routes: QuickMap<(u64, usize), Arc<Option<Route>>>,
}

/// Names never change, so nothing has to take them out.
#[derive(Default)]
struct KnownNames {
    ids: QuickMap<String, u32>,
    names: QuickMap<u32, String>,
}

/// The nodes under each key of an index.
type Keys = QuickMap<Vec<u8>, Arc<[u64]>>;

/// The nodes with a label.
enum Labelled {
    /// How often to ask the table before it is cheaper to read all of them.
    Ask(u64),
    /// A bit for each node, by its id, and how many of them are set.
    Bits(Arc<[u64]>, usize),
}

/// How many relationships each node has.
enum Degrees {
    /// How often to look at the relationships of a node before it is cheaper to read all.
    Ask(u64),
    /// By the id of the node.
    Known(Box<[u32]>),
}

/// The relationships in one direction and of one type, or of all types.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Side {
    /// The place in [`Kept::nearby`].
    at: usize,
    direction: Direction,
    kind: Option<u32>,
}

/// The hops of one node.
pub(crate) struct Hops {
    node: u64,
    span: Span,
    from: Source,
}

enum Source {
    /// The place in [`Kept::nearby`].
    Kept(usize),
    Read(Box<Nearby>),
}

impl Hops {
    pub(crate) fn len(&self) -> usize {
        self.span.len()
    }
}

#[cfg(test)]
impl Kept {
    /// One that has no room for anything, or only for lists, as in a large graph.
    pub(crate) fn without_room(has_lists: bool) -> Self {
        Self {
            size: MOST_KEPT,
            list_size: if has_lists { 0 } else { MOST_IN_LISTS },
            full: true,
            node_bytes: MOST_NODE_BYTES,
            ..Self::default()
        }
    }
}

impl Kept {
    /// Call it when relationships change. The indexes only have nodes.
    fn forget_links(&mut self) {
        let sought = std::mem::take(&mut self.sought);
        let sought_keys = self.sought_keys;
        self.forget();
        (self.sought, self.sought_keys) = (sought, sought_keys);
    }

    /// Call it when labels or indexes change, or which nodes there are.
    fn forget(&mut self) {
        *self = Self {
            changed: true,
            names: std::mem::take(&mut self.names),
            listed: std::mem::take(&mut self.listed),
            ..Self::default()
        };
    }

    /// Call it when a node changes in another way.
    fn forget_node(&mut self, id: u64) {
        self.sought.clear();
        self.sought_keys = 0;
        if let Some(record) = self.nodes.remove(&id) {
            self.node_bytes -= record.len() + NODE_BYTES;
        }
        for column in self.columns.values_mut() {
            if let Some(Value::String(text)) = column.remove(id) {
                self.node_bytes -= text.len();
            }
        }
    }

    /// Whether there is room for this many bytes more. Counts them if there is.
    fn has_room(&mut self, size: usize) -> bool {
        let fits = self.size + size <= MOST_KEPT;
        if fits {
            self.size += size;
        } else {
            self.full = true;
        }
        fits
    }

    /// The same for a list with something for each node.
    fn has_room_for_list(&mut self, size: usize) -> bool {
        let fits = self.list_size.saturating_add(size) <= MOST_IN_LISTS;
        if fits {
            self.list_size += size;
        }
        fits
    }

    /// Keeps a short value of a property.
    fn keep_value(&mut self, id: u64, name: u32, value: &Value) {
        let text = match value {
            Value::String(text) if text.len() > LONGEST_KEPT_TEXT => return,
            Value::String(text) => text.len(),
            Value::List(_) | Value::Map(_) => return,
            _ => 0,
        };
        let column = self.columns.entry(name).or_default();
        let size = column.cost(id) + text;
        if self.node_bytes + size <= MOST_NODE_BYTES {
            self.node_bytes += size;
            column.insert(id, value.clone());
        }
    }
}

/// Hands what one query has read to the next one. Queries that run at the same time do
/// not share it, so none of them waits for another.
#[derive(Default)]
pub(crate) struct Shelf(Mutex<Shelved>);

#[derive(Default)]
struct Shelved {
    kept: Option<Kept>,
    /// The state after the last commit. All queries that read share it.
    snapshot: Option<Arc<Snapshot>>,
    /// Goes up before each commit that changes something that can be kept.
    version: u64,
    /// The number of commits that have not returned yet.
    commits: usize,
}

impl fmt::Debug for Shelf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Shelf").finish_non_exhaustive()
    }
}

impl Shelf {
    fn lock(&self) -> MutexGuard<'_, Shelved> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts to read, with what is kept of exactly the state in the snapshot.
    pub(crate) fn begin_read(
        &self,
        database: &dyn ReadableDatabase,
    ) -> Result<(Arc<Snapshot>, Kept)> {
        // No commit can start or end while this has the lock.
        let mut shelved = self.lock();
        if shelved.commits > 0 {
            // It is not known which state this is.
            return Ok((Arc::new(Snapshot::new(database)?), Kept::default()));
        }
        let snapshot = match &shelved.snapshot {
            Some(snapshot) => snapshot.clone(),
            None => Arc::new(Snapshot::new(database)?),
        };
        shelved.snapshot = Some(snapshot.clone());
        let mut kept = shelved.kept.take().unwrap_or_default();
        kept.version = Some(shelved.version);
        Ok((snapshot, kept))
    }

    /// Takes back what [`Self::begin_read`] gave.
    pub(crate) fn put_back(&self, kept: Kept) {
        let mut shelved = self.lock();
        // What is full would keep the oldest nodes for ever, so it starts again.
        if kept.version == Some(shelved.version)
            && !kept.full
            && shelved.kept.as_ref().is_none_or(|k| k.size <= kept.size)
        {
            shelved.kept = Some(kept);
        }
    }

    /// What a query that writes can use: the keys that were looked up. Call it after the
    /// transaction has begun, as no other one can commit from then on.
    pub(crate) fn begin_write(&self) -> Kept {
        let mut shelved = self.lock();
        let mut taken = Kept::default();
        if shelved.commits == 0
            && let Some(kept) = &mut shelved.kept
        {
            taken.sought = std::mem::take(&mut kept.sought);
            taken.sought_keys = std::mem::take(&mut kept.sought_keys);
            taken.listed.clone_from(&kept.listed);
        }
        taken
    }

    /// Commits, and takes from the shelf what the transaction changed.
    pub(crate) fn commit(&self, transaction: WriteTransaction, kept: Kept) -> Result<()> {
        let version = {
            let mut shelved = self.lock();
            shelved.commits += 1;
            // It would also stop the storage from using the space of old data again.
            shelved.snapshot = None;
            if kept.changed || !kept.changed_nodes.is_empty() {
                shelved.version += 1;
            }
            if kept.changed {
                shelved.kept = None;
            } else if let Some(shelved) = &mut shelved.kept {
                shelved.listed.clear();
                for id in &kept.changed_nodes {
                    shelved.forget_node(*id);
                }
            }
            shelved.version
        };
        // The lock is free meanwhile, as a commit waits for the disk. If it panics, the
        // count stays up and nothing is shared any more, which is safe.
        let result = transaction.commit().map_err(storage);
        let mut shelved = self.lock();
        shelved.commits -= 1;
        // A change to a node empties it, so what is left is right after the commit.
        if result.is_ok() && shelved.version == version {
            let shelved = shelved.kept.get_or_insert_default();
            (shelved.sought, shelved.sought_keys) = (kept.sought, kept.sought_keys);
            shelved.listed = kept.listed;
        }
        result
    }
}

/// One transaction's view of the graph.
pub(crate) struct Graph<'t> {
    tables: Tables<'t>,
    kept: &'t RefCell<Kept>,
    next_node: u64,
    next_relationship: u64,
    label_changes: HashMap<u32, i64>,
    type_changes: HashMap<u32, i64>,
    pub(crate) indexes: Vec<Index>,
    /// Where a unique index has to be checked before the commit.
    unchecked: BTreeSet<Place>,
    pub(crate) watch: Watch<'t>,
}

/// Finds the nodes with a label by the value of a property.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Index {
    pub(crate) label: u32,
    pub(crate) property: u32,
    pub(crate) unique: bool,
}

/// A label, a property and the key of a value.
type Place = (u32, u32, Vec<u8>);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Direction {
    Outgoing,
    Incoming,
    Both,
}

impl Direction {
    pub(crate) fn reversed(self) -> Self {
        match self {
            Self::Outgoing => Self::Incoming,
            Self::Incoming => Self::Outgoing,
            Self::Both => Self::Both,
        }
    }
}

/// Makes the tables of a new file, or checks that the file is one of ours.
pub(crate) fn prepare(database: &redb::Database) -> Result<()> {
    let transaction = database.begin_write().map_err(storage)?;
    let mut tables = transaction
        .list_tables()
        .map_err(storage)?
        .map(|t| t.name().to_owned());
    let first = tables.next();
    let known = first
        .iter()
        .cloned()
        .chain(tables)
        .any(|name| name == META.name());
    if first.is_some() {
        if !known {
            return Err(Error::NotDugum);
        }
        let meta = transaction.open_table(META).map_err(|_| Error::NotDugum)?;
        let found = meta.get("format").map_err(storage)?.map(|v| v.value());
        match found {
            Some(FORMAT) => {
                let relationships = transaction.open_table(RELATIONSHIPS).map_err(storage)?;
                let counts = transaction.open_table(TYPE_COUNTS).map_err(storage)?;
                if stored_types(&meta, &counts, &relationships)?.is_some() {
                    return Ok(());
                }
            }
            // The missing tables are made below, as for a new file.
            Some(FORMAT_WITHOUT_INDEXES) => {}
            Some(found) if found > FORMAT => {
                return Err(Error::NewerFormat {
                    found,
                    supported: FORMAT,
                });
            }
            _ => return Err(Error::NotDugum),
        }
    }
    let mut tables = tables_of(&transaction)?;
    tables.type_counts.retain(|_, _| false).map_err(storage)?;
    for (kind, count) in count_types(&tables.links.get_mut().outgoing, &Watch::default())? {
        tables.type_counts.insert(kind, count).map_err(storage)?;
    }
    let next = tables.meta.get("next_relationship").map_err(storage)?;
    let next = next.map_or(0, |v| v.value());
    tables.meta.insert("counted_until", next).map_err(storage)?;
    tables.meta.insert("format", FORMAT).map_err(storage)?;
    drop(tables);
    transaction.commit().map_err(storage)
}

/// The number of relationships of each type, if they were counted after the last change. Older
/// releases change relationships without counting them, but each such change can be seen: a
/// new relationship takes the next id, and without a new one the sum is too high.
fn stored_types(
    meta: &impl ReadableTable<&'static str, u64>,
    counts: &impl ReadableTable<u32, u64>,
    relationships: &impl ReadableTableMetadata,
) -> Result<Option<BTreeMap<u32, u64>>> {
    let read =
        |name| -> Result<Option<u64>> { Ok(meta.get(name).map_err(storage)?.map(|v| v.value())) };
    let counts = read_counts(counts)?;
    let is_right = read("counted_until")? == Some(read("next_relationship")?.unwrap_or(0))
        && counts
            .values()
            .try_fold(0, |sum: u64, count| sum.checked_add(*count))
            == Some(relationships.len().map_err(storage)?);
    Ok(is_right.then_some(counts))
}

fn read_counts(table: &impl ReadableTable<u32, u64>) -> Result<BTreeMap<u32, u64>> {
    let entries = table.iter().map_err(storage)?;
    entries
        .map(|entry| {
            let (id, count) = entry.map_err(storage)?;
            Ok((id.value(), count.value()))
        })
        .collect()
}

/// Reads the types of all relationships.
fn count_types(
    outgoing: &impl ReadableTable<(u64, u32, u64), u64>,
    watch: &Watch<'_>,
) -> Result<BTreeMap<u32, u64>> {
    let mut counts = BTreeMap::new();
    for entry in outgoing.iter().map_err(storage)? {
        watch.tick()?;
        let (_, kind, _) = entry.map_err(storage)?.0.value();
        *counts.entry(kind).or_default() += 1;
    }
    Ok(counts)
}

/// Adds the changes to the counts in a table.
fn change_counts(
    table: &mut Table<'_, u32, u64>,
    changes: HashMap<u32, i64>,
    what: &str,
) -> Result<()> {
    for (id, change) in changes {
        let old = table.get(id).map_err(storage)?.map_or(0, |v| v.value());
        let new = old
            .checked_add_signed(change)
            .ok_or_else(|| Error::Damaged(format!("the count of {what} {id} is wrong")))?;
        table.insert(id, new).map_err(storage)?;
    }
    Ok(())
}

/// Checks that a file that cannot be changed is one of ours. No release wrote a format before
/// this one, so nothing is missing in it.
pub(crate) fn recognize(database: &dyn ReadableDatabase) -> Result<()> {
    let transaction = database.begin_read().map_err(storage)?;
    let meta = transaction.open_table(META).map_err(|_| Error::NotDugum)?;
    let found = meta.get("format").map_err(storage)?.map(|v| v.value());
    match found {
        Some(FORMAT) => Ok(()),
        Some(found) if found > FORMAT => Err(Error::NewerFormat {
            found,
            supported: FORMAT,
        }),
        _ => Err(Error::NotDugum),
    }
}

/// Copies everything into a new file that has no tables yet. Meanwhile others can read and
/// write; the copy has the graph as it was at the start.
pub(crate) fn copy(from: &dyn ReadableDatabase, to: &redb::Database) -> Result<()> {
    fn table<K: Key + 'static, V: redb::Value + 'static>(
        from: &ReadTransaction,
        to: &WriteTransaction,
        table: TableDefinition<'static, K, V>,
    ) -> Result<()> {
        let mut to = to.open_table(table).map_err(storage)?;
        let from = match from.open_table(table) {
            // An older release wrote the file. Opening the copy adds the table.
            Err(TableError::TableDoesNotExist(_)) => return Ok(()),
            from => from.map_err(storage)?,
        };
        for entry in from.iter().map_err(storage)? {
            let (key, value) = entry.map_err(storage)?;
            to.insert(key.value(), value.value()).map_err(storage)?;
        }
        Ok(())
    }
    let from = from.begin_read().map_err(storage)?;
    let to = to.begin_write().map_err(storage)?;
    table(&from, &to, META)?;
    table(&from, &to, NAMES)?;
    table(&from, &to, NAME_IDS)?;
    table(&from, &to, NODES)?;
    table(&from, &to, RELATIONSHIPS)?;
    table(&from, &to, OUTGOING)?;
    table(&from, &to, INCOMING)?;
    table(&from, &to, LABELS)?;
    table(&from, &to, LABEL_COUNTS)?;
    table(&from, &to, TYPE_COUNTS)?;
    table(&from, &to, INDEXES)?;
    table(&from, &to, INDEX_ENTRIES)?;
    to.commit().map_err(storage)
}

fn tables_of(transaction: &WriteTransaction) -> Result<WriteTables<'_>> {
    Ok(WriteTables {
        meta: transaction.open_table(META).map_err(storage)?,
        names: transaction.open_table(NAMES).map_err(storage)?,
        name_ids: transaction.open_table(NAME_IDS).map_err(storage)?,
        nodes: transaction.open_table(NODES).map_err(storage)?,
        relationships: transaction.open_table(RELATIONSHIPS).map_err(storage)?,
        links: RefCell::new(Links {
            outgoing: transaction.open_table(OUTGOING).map_err(storage)?,
            incoming: transaction.open_table(INCOMING).map_err(storage)?,
            new: Vec::new(),
        }),
        labels: transaction.open_table(LABELS).map_err(storage)?,
        label_counts: transaction.open_table(LABEL_COUNTS).map_err(storage)?,
        type_counts: transaction.open_table(TYPE_COUNTS).map_err(storage)?,
        indexes: transaction.open_table(INDEXES).map_err(storage)?,
        index_entries: transaction.open_table(INDEX_ENTRIES).map_err(storage)?,
    })
}

/// A key in the table of the entries: label, property, key of the value and node.
type EntryPlace<'a> = (u32, u32, &'a [u8], u64);

/// The entries of the index for a label and a property that have these keys.
fn bounds(
    (label, property): (u32, u32),
    (first, (last, includes_last)): &KeyRange,
) -> (Bound<EntryPlace<'_>>, Bound<EntryPlace<'_>>) {
    let end = if *includes_last {
        Bound::Included((label, property, &last[..], u64::MAX))
    } else {
        Bound::Excluded((label, property, &last[..], 0))
    };
    (Bound::Included((label, property, first, 0)), end)
}

/// No key of a value starts with this byte.
const LAST_KEY: &[u8] = &[u8::MAX];

fn read_indexes(table: &impl ReadableTable<(u32, u32), bool>) -> Result<Vec<Index>> {
    let entries = table.iter().map_err(storage)?;
    entries
        .map(|entry| {
            let (key, unique) = entry.map_err(storage)?;
            let (label, property) = key.value();
            Ok(Index {
                label,
                property,
                unique: unique.value(),
            })
        })
        .collect()
}

impl<'t> Graph<'t> {
    pub(crate) fn read(snapshot: Arc<Snapshot>, kept: &'t RefCell<Kept>) -> Self {
        let indexes = snapshot.indexes.clone();
        Self::new(Tables::Read(snapshot), kept, 0, 0, indexes)
    }

    pub(crate) fn write(
        transaction: &'t WriteTransaction,
        kept: &'t RefCell<Kept>,
    ) -> Result<Self> {
        let tables = tables_of(transaction)?;
        let next = |name| -> Result<u64> {
            Ok(tables
                .meta
                .get(name)
                .map_err(storage)?
                .map_or(0, |v| v.value()))
        };
        let (node, relationship) = (next("next_node")?, next("next_relationship")?);
        let indexes = read_indexes(&tables.indexes)?;
        Ok(Self::new(
            Tables::Write(Box::new(tables)),
            kept,
            node,
            relationship,
            indexes,
        ))
    }

    fn new(
        tables: Tables<'t>,
        kept: &'t RefCell<Kept>,
        next_node: u64,
        next_relationship: u64,
        indexes: Vec<Index>,
    ) -> Self {
        Self {
            tables,
            kept,
            next_node,
            next_relationship,
            label_changes: HashMap::new(),
            type_changes: HashMap::new(),
            indexes,
            unchecked: BTreeSet::new(),
            watch: Watch::default(),
        }
    }

    /// Checks the unique values and stores what was kept in memory. Call it once, before
    /// the commit.
    pub(crate) fn finish(mut self) -> Result<()> {
        for (label, property, key) in &self.unchecked {
            self.check_unique(*label, *property, key, key)?;
        }
        let (node, relationship) = (self.next_node, self.next_relationship);
        let labels = std::mem::take(&mut self.label_changes);
        let types = std::mem::take(&mut self.type_changes);
        let tables = self.writable()?;
        tables.links.get_mut().store()?;
        tables.meta.insert("next_node", node).map_err(storage)?;
        tables
            .meta
            .insert("next_relationship", relationship)
            .map_err(storage)?;
        change_counts(&mut tables.label_counts, labels, "label")?;
        change_counts(&mut tables.type_counts, types, "type")?;
        tables
            .meta
            .insert("counted_until", relationship)
            .map_err(storage)?;
        Ok(())
    }

    fn writable(&mut self) -> Result<&mut WriteTables<'t>> {
        match &mut self.tables {
            Tables::Write(tables) => Ok(tables),
            Tables::Read(_) => Err(Error::Storage("a read transaction cannot write".into())),
        }
    }

    /// The id of a name, or `None` if nothing in the graph was ever called that.
    pub(crate) fn find_name(&self, name: &str) -> Result<Option<u32>> {
        if let Some(id) = self.kept.borrow().names.ids.get(name) {
            return Ok(Some(*id));
        }
        let id = on!(self, name_ids => name_ids.get(name).map_err(storage)?.map(|v| v.value()));
        if let Some(id) = id {
            self.kept.borrow_mut().names.ids.insert(name.to_owned(), id);
        }
        Ok(id)
    }

    pub(crate) fn name(&self, id: u32) -> Result<String> {
        if let Some(name) = self.kept.borrow().names.names.get(&id) {
            return Ok(name.clone());
        }
        let name =
            on!(self, names => names.get(id).map_err(storage)?.map(|v| v.value().to_owned()))
                .ok_or_else(|| Error::Damaged(format!("name {id} is missing")))?;
        self.kept.borrow_mut().names.names.insert(id, name.clone());
        Ok(name)
    }

    /// The id of a name, which is new if needed.
    pub(crate) fn make_name(&mut self, name: &str) -> Result<u32> {
        if let Some(id) = self.find_name(name)? {
            return Ok(id);
        }
        let tables = self.writable()?;
        let last = tables
            .names
            .last()
            .map_err(storage)?
            .map(|(id, _)| id.value());
        let id = last.map_or(Some(0), |id| id.checked_add(1));
        let id = id.ok_or_else(|| Error::Storage("the graph has too many names".into()))?;
        tables.names.insert(id, name).map_err(storage)?;
        tables.name_ids.insert(name, id).map_err(storage)?;
        self.kept.borrow_mut().names.ids.insert(name.to_owned(), id);
        Ok(id)
    }

    pub(crate) fn node(&self, id: u64) -> Result<Option<NodeRecord>> {
        on!(self, nodes => nodes
            .get(id)
            .map_err(storage)?
            .map(|v| NodeRecord::from_bytes(v.value()))
            .transpose())
    }

    /// `None` if there is no such node, `Some(None)` if it has no such property.
    #[allow(
        clippy::option_option,
        reason = "the two answers mean different things, as described"
    )]
    pub(crate) fn node_property(&self, id: u64, name: &str) -> Result<Option<Option<Value>>> {
        let value = self.property_of(id, self.find_name(name)?)?;
        Ok(value.map(Some))
    }

    /// The property of a node by the id of its name, which is `None` if nothing has that
    /// name. It is null if the node does not have it, and `None` if there is no such node.
    fn property_of(&self, id: u64, name: Option<u32>) -> Result<Option<Value>> {
        let kept = &mut *self.kept.borrow_mut();
        if let Some(name) = name
            && let Some(value) = kept.columns.get(&name).and_then(|column| column.get(id))
        {
            return Ok(Some(value.clone()));
        }
        let property = |record: &[u8]| match name {
            Some(name) => NodeRecord::property(record, name),
            None => Ok(None),
        };
        let value = if let Some(record) = kept.nodes.get(&id) {
            property(record)?
        } else {
            on!(self, nodes => {
                let Some(record) = nodes.get(id).map_err(storage)? else { return Ok(None) };
                let size = record.value().len() + NODE_BYTES;
                if kept.node_bytes + size <= MOST_NODE_BYTES {
                    kept.node_bytes += size;
                    kept.nodes.insert(id, record.value().into());
                }
                property(record.value())?
            })
        };
        let value = value.unwrap_or(Value::Null);
        if let Some(name) = name {
            kept.keep_value(id, name, &value);
        }
        Ok(Some(value))
    }

    /// Calls `each` with the property of each of these nodes. It is an error if one was
    /// deleted.
    pub(crate) fn each_property(
        &self,
        nodes: &[u64],
        name: &str,
        mut each: impl FnMut(&Value) -> Result<()>,
    ) -> Result<()> {
        let name = self.find_name(name)?;
        let mut nodes = nodes.iter();
        loop {
            let mut missing = None;
            {
                let kept = self.kept.borrow();
                let column = name.and_then(|name| kept.columns.get(&name));
                for id in nodes.by_ref() {
                    let Some(value) = column.and_then(|column| column.get(*id)) else {
                        missing = Some(*id);
                        break;
                    };
                    each(value)?;
                }
            }
            let Some(id) = missing else { return Ok(()) };
            let value = self.property_of(id, name)?.ok_or_else(deleted)?;
            each(&value)?;
        }
    }

    pub(crate) fn relationship(&self, id: u64) -> Result<Option<RelationshipRecord>> {
        on!(self, relationships => relationships
            .get(id)
            .map_err(storage)?
            .map(|v| RelationshipRecord::from_bytes(v.value()))
            .transpose())
    }

    /// Like [`Self::node_property`], for a relationship.
    #[allow(
        clippy::option_option,
        reason = "the two answers mean different things, as described"
    )]
    pub(crate) fn relationship_property(
        &self,
        id: u64,
        name: &str,
    ) -> Result<Option<Option<Value>>> {
        let name = self.find_name(name)?;
        on!(self, relationships => {
            let Some(bytes) = relationships.get(id).map_err(storage)? else { return Ok(None) };
            let Some(name) = name else { return Ok(Some(None)) };
            RelationshipRecord::property(bytes.value(), name).map(Some)
        })
    }

    pub(crate) fn node_count(&self) -> Result<u64> {
        on!(self, nodes => nodes.len().map_err(storage))
    }

    pub(crate) fn label_count(&self, label: u32) -> Result<u64> {
        let change = self.label_changes.get(&label).copied().unwrap_or(0);
        let count =
            on!(self, label_counts => label_counts.get(label).map_err(storage)?.map(|v| v.value()));
        Ok(count.unwrap_or(0).saturating_add_signed(change))
    }

    /// The number of relationships of each type that has some.
    pub(crate) fn type_counts(&self) -> Result<BTreeMap<u32, u64>> {
        let mut counts = match &self.tables {
            Tables::Read(snapshot) => match snapshot.type_counts()? {
                Some(counts) => counts,
                None => count_types(&snapshot.tables.outgoing, &self.watch)?,
            },
            Tables::Write(tables) => read_counts(&tables.type_counts)?,
        };
        for (kind, change) in &self.type_changes {
            let count = counts.entry(*kind).or_default();
            *count = count.saturating_add_signed(*change);
        }
        counts.retain(|_, count| *count > 0);
        Ok(counts)
    }

    pub(crate) fn has_label(&self, node: u64, label: u32) -> Result<bool> {
        let kept = &mut *self.kept.borrow_mut();
        if let Entry::Vacant(entry) = kept.labels.entry(Some(label)) {
            // The bits also cost something for the nodes without the label.
            let size = self
                .label_count(label)?
                .max(self.last_with(Some(label))? / 64);
            entry.insert(Labelled::Ask(size / 2));
        }
        if let Some(Labelled::Ask(left)) = kept.labels.get_mut(&Some(label)) {
            if *left == 0 {
                let words =
                    usize::try_from(self.last_with(Some(label))? / 64).unwrap_or(usize::MAX) + 1;
                if kept.has_room_for_list(words.saturating_mul(size_of::<u64>())) {
                    let bits = self.read_bits(label, words)?;
                    let count = usize::try_from(self.label_count(label)?).unwrap_or(usize::MAX);
                    let bits = Labelled::Bits(bits.into(), count);
                    kept.labels.insert(Some(label), bits);
                } else {
                    kept.labels.insert(Some(label), Labelled::Ask(u64::MAX));
                }
            } else {
                *left -= 1;
            }
        }
        if let Some(Labelled::Bits(bits, _)) = kept.labels.get(&Some(label)) {
            return Ok(has_bit(bits, node));
        }
        Ok(on!(self, labels => labels.get((label, node)).map_err(storage)?.is_some()))
    }

    fn read_bits(&self, label: u32, words: usize) -> Result<Vec<u64>> {
        let mut bits = vec![0; words];
        for id in self.scan(Some(label))? {
            set_bit(&mut bits, id?);
        }
        Ok(bits)
    }

    /// The nodes with a label as a set of bits, if [`Self::has_label`] uses one.
    pub(crate) fn label_bits(&self, label: u32) -> Option<Arc<[u64]>> {
        match self.kept.borrow().labels.get(&Some(label)) {
            Some(Labelled::Bits(bits, _)) => Some(bits.clone()),
            _ => None,
        }
    }

    /// The highest id of a node with this label, or of all nodes, 0 if there is none.
    pub(crate) fn last_with(&self, label: Option<u32>) -> Result<u64> {
        let Some(label) = label else {
            let last = on!(self, nodes => nodes.last().map_err(storage)?.map(|v| v.0.value()));
            return Ok(last.unwrap_or(0));
        };
        let range = (label, 0)..=(label, u64::MAX);
        let last = on!(self, labels => labels.range(range).map_err(storage)?.next_back());
        Ok(match last {
            Some(entry) => entry.map_err(storage)?.0.value().1,
            None => 0,
        })
    }

    /// The nodes with this label, or all nodes, in the order of their ids.
    pub(crate) fn scan(
        &self,
        label: Option<u32>,
    ) -> Result<Box<dyn Iterator<Item = Result<u64>> + '_>> {
        if let Some(label) = label {
            let range = (label, 0)..=(label, u64::MAX);
            let entries = on!(self, labels => labels.range(range).map_err(storage)?);
            return Ok(Box::new(
                entries.map(|entry| Ok(entry.map_err(storage)?.0.value().1)),
            ));
        }
        let entries = on!(self, nodes => nodes.range(0..).map_err(storage)?);
        Ok(Box::new(
            entries.map(|entry| Ok(entry.map_err(storage)?.0.value())),
        ))
    }

    /// Calls `each` with the ids that [`Self::scan`] finds, a few at a time, until it
    /// returns false. Returns false if it was stopped that way.
    pub(crate) fn batches(
        &self,
        label: Option<u32>,
        each: &mut dyn FnMut(&[u64]) -> Result<bool>,
    ) -> Result<bool> {
        let mut ids = Vec::with_capacity(FIRST_BATCH);
        let mut batch = FIRST_BATCH;
        let bits = match self.kept.borrow().labels.get(&label) {
            // The table is quicker if most of the bits are not set.
            Some(Labelled::Bits(bits, count)) if bits.len() <= count.saturating_mul(4) => {
                Some(bits.clone())
            }
            _ => None,
        };
        if let Some(bits) = bits {
            for (word, mut left) in (0..).zip(bits.iter().copied()) {
                while left != 0 {
                    ids.push(word * 64 + u64::from(left.trailing_zeros()));
                    left &= left - 1;
                }
                if ids.len() >= batch {
                    if !each(&ids)? {
                        return Ok(false);
                    }
                    ids.clear();
                    batch = (batch * 2).min(MOST_IN_BATCH);
                }
            }
            return Ok(ids.is_empty() || each(&ids)?);
        }
        // Reading all of them is the time to keep them, unless most bits would not be set.
        let size = match label {
            Some(label) => self.label_count(label)?,
            None => self.node_count()?,
        };
        let words = self.last_with(label)? / 64 + 1;
        let is_dense = words <= size.saturating_mul(4) && words < MOST_IN_LISTS as u64 / 8;
        let words = if is_dense { words } else { 0 };
        let mut bits = vec![0; usize::try_from(words).unwrap_or(0)];
        let mut is_whole = is_dense;
        for id in self.scan(label)? {
            let id = id?;
            // In a damaged file, the last id does not have to be the highest.
            is_whole = is_whole && set_bit(&mut bits, id);
            ids.push(id);
            if ids.len() >= batch {
                if !each(&ids)? {
                    return Ok(false);
                }
                ids.clear();
                batch = (batch * 2).min(MOST_IN_BATCH);
            }
        }
        if !ids.is_empty() && !each(&ids)? {
            return Ok(false);
        }
        let kept = &mut *self.kept.borrow_mut();
        if is_whole
            && !matches!(kept.labels.get(&label), Some(Labelled::Bits(..)))
            && kept.has_room_for_list(bits.len() * size_of::<u64>())
        {
            let count = usize::try_from(size).unwrap_or(usize::MAX);
            kept.labels
                .insert(label, Labelled::Bits(bits.into(), count));
        }
        Ok(true)
    }

    pub(crate) fn route(&self, key: (u64, usize)) -> Option<Arc<Option<Route>>> {
        self.kept.borrow().routes.get(&key).cloned()
    }

    pub(crate) fn keep_route(&self, key: (u64, usize), route: Arc<Option<Route>>) {
        let routes = &mut self.kept.borrow_mut().routes;
        if routes.len() >= MOST_ROUTES {
            routes.clear();
        }
        routes.insert(key, route);
    }

    /// Call it when labels, types or indexes can have been added or removed.
    pub(crate) fn forget_routes(&self) {
        self.kept.borrow_mut().routes.clear();
    }

    /// Prepares to ask for the hops of many nodes. It stays valid until the graph changes.
    pub(crate) fn side(&self, direction: Direction, kind: Option<u32>) -> Side {
        let kept = &mut *self.kept.borrow_mut();
        let at = *kept.sides.entry((direction, kind)).or_insert_with(|| {
            kept.nearby.push(Nearby::default());
            kept.nearby.len() - 1
        });
        Side {
            at,
            direction,
            kind,
        }
    }

    /// Like [`Self::hops`], but keeps the answer for the next time.
    pub(crate) fn kept_hops(&self, node: u64, side: Side) -> Result<Hops> {
        let from = Source::Kept(side.at);
        if let Some(span) = self.kept.borrow().nearby[side.at].get(node) {
            return Ok(Hops { node, span, from });
        }
        let hops = self.hops(
            node,
            side.direction,
            side.kind.as_ref().map(std::slice::from_ref),
        )?;
        let kept = &mut *self.kept.borrow_mut();
        if kept.has_room(kept.nearby[side.at].cost(node, hops.len())) {
            let span = kept.nearby[side.at].insert(node, &hops);
            return Ok(Hops { node, span, from });
        }
        Ok(Self::read_hops(node, &hops))
    }

    /// How many hops a node has on a side, or how many that lead to a node with this label.
    /// `None` if it is better to look at the hops: only a graph that is too large to keep its
    /// relationships has these numbers, once enough nodes were asked for.
    pub(crate) fn degree(&self, node: u64, side: Side, label: Option<u32>) -> Result<Option<u64>> {
        let place = (side.at, label);
        {
            let kept = &mut *self.kept.borrow_mut();
            if !kept.full || side.direction == Direction::Both {
                return Ok(None);
            }
            match kept.degrees.get_mut(&place) {
                Some(Degrees::Known(degrees)) => {
                    let degree = usize::try_from(node).ok().and_then(|at| degrees.get(at));
                    return Ok(Some(degree.copied().unwrap_or(0).into()));
                }
                Some(Degrees::Ask(0)) => {}
                Some(Degrees::Ask(left)) => {
                    *left -= 1;
                    return Ok(None);
                }
                None => {
                    let all = on!(self, relationships => relationships.len().map_err(storage)?);
                    kept.degrees.insert(place, Degrees::Ask(all / LOOK_UPS));
                    return Ok(None);
                }
            }
            let last = usize::try_from(self.last_with(None)?).unwrap_or(usize::MAX);
            if !kept.has_room_for_list(last.saturating_add(1).saturating_mul(size_of::<u32>())) {
                kept.degrees.insert(place, Degrees::Ask(u64::MAX));
                return Ok(None);
            }
        }
        let degrees = self.read_degrees(side, label)?;
        let degree = usize::try_from(node).ok().and_then(|at| degrees.get(at));
        let degree = degree.copied().unwrap_or(0).into();
        self.kept
            .borrow_mut()
            .degrees
            .insert(place, Degrees::Known(degrees.into()));
        Ok(Some(degree))
    }

    fn read_degrees(&self, side: Side, label: Option<u32>) -> Result<Vec<u32>> {
        let bits = match label {
            Some(label) => {
                let words = usize::try_from(self.last_with(Some(label))? / 64);
                Some(self.read_bits(label, words.unwrap_or(usize::MAX - 1) + 1)?)
            }
            None => None,
        };
        let last = self.last_with(None)?;
        let mut degrees = vec![0; usize::try_from(last).unwrap_or(0) + 1];
        let mut add = |(node, kind, _): (u64, u32, u64), other| {
            let is_wanted = side.kind.is_none_or(|wanted| wanted == kind)
                && bits.as_ref().is_none_or(|bits| has_bit(bits, other));
            if is_wanted
                && let Ok(at) = usize::try_from(node)
                && let Some(degree) = degrees.get_mut(at)
            {
                *degree += 1;
            }
        };
        if side.direction == Direction::Outgoing {
            on_links!(self, outgoing => for entry in outgoing.iter().map_err(storage)? {
                self.watch.tick()?;
                let (key, other) = entry.map_err(storage)?;
                add(key.value(), other.value());
            });
        } else {
            on_links!(self, incoming => for entry in incoming.iter().map_err(storage)? {
                self.watch.tick()?;
                let (key, other) = entry.map_err(storage)?;
                add(key.value(), other.value());
            });
        }
        Ok(degrees)
    }

    /// Like [`Self::kept_hops`] and then [`Self::with_hops`], with one search less.
    pub(crate) fn with_kept_hops<T>(
        &self,
        node: u64,
        side: Side,
        read: impl FnOnce(&[u64], &[u64]) -> T,
    ) -> Result<T> {
        let kept = self.kept.borrow();
        let nearby = &kept.nearby[side.at];
        if let Some(span) = nearby.get(node) {
            let (to, relationships) = nearby.list(span);
            return Ok(read(to, relationships));
        }
        drop(kept);
        Ok(self.with_hops(&self.kept_hops(node, side)?, read))
    }

    /// The hops of any of these types.
    pub(crate) fn hops_of(
        &self,
        node: u64,
        direction: Direction,
        types: Option<&[u32]>,
    ) -> Result<Hops> {
        match types {
            None => self.kept_hops(node, self.side(direction, None)),
            Some([kind]) => self.kept_hops(node, self.side(direction, Some(*kind))),
            Some(_) => Ok(Self::read_hops(node, &self.hops(node, direction, types)?)),
        }
    }

    fn read_hops(node: u64, hops: &[Hop]) -> Hops {
        let mut nearby = Box::<Nearby>::default();
        Hops {
            node,
            span: nearby.append(node, hops),
            from: Source::Read(nearby),
        }
    }

    pub(crate) fn hop(&self, hops: &Hops, at: usize) -> Hop {
        match &hops.from {
            Source::Kept(side) => self.kept.borrow().nearby[*side].hop(hops.node, hops.span, at),
            Source::Read(nearby) => nearby.hop(hops.node, hops.span, at),
        }
    }

    /// Calls `read` with where the hops lead, and with their relationships.
    pub(crate) fn with_hops<T>(&self, hops: &Hops, read: impl FnOnce(&[u64], &[u64]) -> T) -> T {
        let read = |nearby: &Nearby| {
            let (to, relationships) = nearby.list(hops.span);
            read(to, relationships)
        };
        match &hops.from {
            Source::Kept(side) => read(&self.kept.borrow().nearby[*side]),
            Source::Read(nearby) => read(nearby),
        }
    }

    /// The relationships of a node, those of `types` only unless it is `None`.
    pub(crate) fn hops(
        &self,
        node: u64,
        direction: Direction,
        types: Option<&[u32]>,
    ) -> Result<Vec<Hop>> {
        let mut hops = Vec::new();
        let ranges: Vec<_> = match types {
            Some(types) => types
                .iter()
                .map(|t| (node, *t, 0)..=(node, *t, u64::MAX))
                .collect(),
            None => vec![(node, 0, 0)..=(node, u32::MAX, u64::MAX)],
        };
        // Those that start at the node come first, as `Nearby` needs them.
        if direction != Direction::Incoming {
            for range in ranges.iter().cloned() {
                on_links!(self, outgoing => for entry in outgoing.range(range).map_err(storage)? {
                    let (key, other) = entry.map_err(storage)?;
                    let (relationship, to) = (key.value().2, other.value());
                    hops.push(Hop {
                        relationship,
                        start: node,
                        end: to,
                        to,
                    });
                });
            }
        }
        if direction != Direction::Outgoing {
            for range in ranges {
                on_links!(self, incoming => for entry in incoming.range(range).map_err(storage)? {
                    let (key, other) = entry.map_err(storage)?;
                    let (relationship, to) = (key.value().2, other.value());
                    // A loop is in both tables, but it is one relationship.
                    if direction == Direction::Incoming || to != node {
                        hops.push(Hop {
                            relationship,
                            start: to,
                            end: node,
                            to,
                        });
                    }
                });
            }
        }
        Ok(hops)
    }

    pub(crate) fn create_node(
        &mut self,
        mut labels: Vec<u32>,
        properties: Properties,
    ) -> Result<u64> {
        labels.sort_unstable();
        labels.dedup();
        let id = self.next_node;
        self.next_node += 1;
        // Without a label, `put_node` would take it for a node that was there before.
        self.kept.borrow_mut().forget();
        self.put_node(id, &NodeRecord { labels, properties }, &[])?;
        Ok(id)
    }

    /// Stores a node. `old_labels` are those it had until now.
    pub(crate) fn put_node(
        &mut self,
        id: u64,
        record: &NodeRecord,
        old_labels: &[u32],
    ) -> Result<()> {
        let bytes = record.to_bytes()?;
        if !self.indexes.is_empty() {
            let old = self.node(id)?;
            self.move_in_indexes(id, old.as_ref(), Some(record))?;
        }
        let mut kept = self.kept.borrow_mut();
        if record.labels == old_labels {
            kept.forget_node(id);
            kept.changed_nodes.push(id);
        } else {
            kept.forget();
        }
        drop(kept);
        let tables = self.writable()?;
        tables.nodes.insert(id, bytes.as_slice()).map_err(storage)?;
        for label in record.labels.iter().filter(|l| !old_labels.contains(l)) {
            tables.labels.insert((*label, id), ()).map_err(storage)?;
        }
        for label in old_labels.iter().filter(|l| !record.labels.contains(l)) {
            tables.labels.remove((*label, id)).map_err(storage)?;
        }
        for label in record.labels.iter().filter(|l| !old_labels.contains(l)) {
            *self.label_changes.entry(*label).or_default() += 1;
        }
        for label in old_labels.iter().filter(|l| !record.labels.contains(l)) {
            *self.label_changes.entry(*label).or_default() -= 1;
        }
        Ok(())
    }

    /// Removes a node, but not its relationships: the caller checks those.
    pub(crate) fn delete_node(&mut self, id: u64) -> Result<()> {
        let Some(record) = self.node(id)? else {
            return Ok(());
        };
        self.move_in_indexes(id, Some(&record), None)?;
        self.kept.borrow_mut().forget();
        let tables = self.writable()?;
        tables.nodes.remove(id).map_err(storage)?;
        for label in &record.labels {
            tables.labels.remove((*label, id)).map_err(storage)?;
        }
        for label in record.labels {
            *self.label_changes.entry(label).or_default() -= 1;
        }
        Ok(())
    }

    pub(crate) fn create_relationship(&mut self, record: &RelationshipRecord) -> Result<u64> {
        let id = self.next_relationship;
        self.next_relationship += 1;
        self.put_relationship(id, record)?;
        self.kept.borrow_mut().forget_links();
        let RelationshipRecord {
            kind, start, end, ..
        } = *record;
        *self.type_changes.entry(kind).or_default() += 1;
        let tables = self.writable()?;
        let links = tables.links.get_mut();
        links.new.push((start, kind, id, end));
        if links.new.len() >= MOST_NEW {
            links.store()?;
        }
        Ok(id)
    }

    /// Stores a relationship whose type and ends did not change.
    pub(crate) fn put_relationship(&mut self, id: u64, record: &RelationshipRecord) -> Result<()> {
        let bytes = record.to_bytes()?;
        let tables = self.writable()?;
        tables
            .relationships
            .insert(id, bytes.as_slice())
            .map_err(storage)?;
        Ok(())
    }

    pub(crate) fn delete_relationship(&mut self, id: u64) -> Result<()> {
        let Some(RelationshipRecord {
            kind, start, end, ..
        }) = self.relationship(id)?
        else {
            return Ok(());
        };
        self.kept.borrow_mut().forget_links();
        let tables = self.writable()?;
        tables.relationships.remove(id).map_err(storage)?;
        let links = tables.links.get_mut();
        links.store()?;
        links.outgoing.remove((start, kind, id)).map_err(storage)?;
        links.incoming.remove((end, kind, id)).map_err(storage)?;
        *self.type_changes.entry(kind).or_default() -= 1;
        Ok(())
    }

    /// Where the indexes list a node.
    fn places(&self, record: &NodeRecord) -> BTreeSet<Place> {
        let mut places = BTreeSet::new();
        for index in &self.indexes {
            if record.labels.contains(&index.label)
                && let Some((_, value)) = record.properties.iter().find(|p| p.0 == index.property)
                && let Some(key) = index_key(value)
            {
                places.insert((index.label, index.property, key));
            }
        }
        places
    }

    fn move_in_indexes(
        &mut self,
        id: u64,
        old: Option<&NodeRecord>,
        new: Option<&NodeRecord>,
    ) -> Result<()> {
        let old = old.map(|old| self.places(old)).unwrap_or_default();
        let new = new.map(|new| self.places(new)).unwrap_or_default();
        let mut kept = self.kept.borrow_mut();
        for (places, change) in [(&old, -1), (&new, 1)] {
            for (label, property, _) in places {
                if let Some(count) = kept.listed.get_mut(&(*label, *property)) {
                    *count = count.saturating_add_signed(change);
                }
            }
        }
        drop(kept);
        let entries = &mut self.writable()?.index_entries;
        for (label, property, key) in old.difference(&new) {
            entries
                .remove((*label, *property, key.as_slice(), id))
                .map_err(storage)?;
        }
        for (label, property, key) in new.difference(&old) {
            entries
                .insert((*label, *property, key.as_slice(), id), ())
                .map_err(storage)?;
        }
        let unique = new.into_iter().filter(|(label, property, _)| {
            self.indexes
                .iter()
                .any(|i| i.unique && i.label == *label && i.property == *property)
        });
        self.unchecked.extend(unique);
        Ok(())
    }

    fn value(&self, node: u64, property: u32) -> Result<Option<Value>> {
        on!(self, nodes => nodes
            .get(node)
            .map_err(storage)?
            .map_or(Ok(None), |bytes| NodeRecord::property(bytes.value(), property)))
    }

    /// The nodes that an index lists under these keys. The caller compares the values, as
    /// different ones can share a key.
    pub(crate) fn seek(
        &self,
        label: u32,
        property: u32,
        ranges: Vec<KeyRange>,
    ) -> Result<Box<dyn Iterator<Item = Result<u64>> + '_>> {
        if let [(first, (last, true))] = &ranges[..]
            && first == last
        {
            let kept = self.kept.borrow();
            let keys = kept.sought.get(&(label, property));
            if let Some(ids) = keys.and_then(|keys| keys.get(&first[..])).cloned() {
                return Ok(Box::new((0..ids.len()).map(move |at| Ok(ids[at]))));
            }
            drop(kept);
            if let Some(ids) = self.keep_key(label, property, first)? {
                return Ok(Box::new((0..ids.len()).map(move |at| Ok(ids[at]))));
            }
        }
        let entries = move |range: KeyRange| {
            let range = bounds((label, property), &range);
            on!(self, index_entries => index_entries.range(range).map_err(storage))
        };
        Ok(Box::new(ranges.into_iter().flat_map(move |range| {
            let (entries, error) = match entries(range) {
                Ok(entries) => (Some(entries), None),
                Err(error) => (None, Some(Err(error))),
            };
            let ids = entries.into_iter().flatten();
            error
                .into_iter()
                .chain(ids.map(|entry| Ok(entry.map_err(storage)?.0.value().3)))
        })))
    }

    /// Calls `found` with the entries of an index in the order of their keys, until it
    /// returns false. Returns false if it was stopped that way.
    pub(crate) fn each_entry(
        &self,
        index: Index,
        range: &KeyRange,
        descending: bool,
        found: &mut dyn FnMut(&[u8], u64) -> Result<bool>,
    ) -> Result<bool> {
        let range = bounds((index.label, index.property), range);
        let mut entries = on!(self, index_entries => index_entries.range(range).map_err(storage)?);
        while let Some(entry) = if descending {
            entries.next_back()
        } else {
            entries.next()
        } {
            let entry = entry.map_err(storage)?.0;
            let (_, _, key, id) = entry.value();
            if !found(key, id)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Whether an index lists every node with its label. It has no node without the
    /// property, and none with a value that equals nothing.
    pub(crate) fn lists_all(&self, index: Index) -> Result<bool> {
        let place = (index.label, index.property);
        let known = self.kept.borrow().listed.get(&place).copied();
        let listed = if let Some(listed) = known {
            listed
        } else {
            let range = (vec![0], (LAST_KEY.to_vec(), false));
            let range = bounds(place, &range);
            let entries = on!(self, index_entries => index_entries.range(range).map_err(storage)?);
            let mut listed = 0;
            for entry in entries {
                entry.map_err(storage)?;
                listed += 1;
            }
            self.kept.borrow_mut().listed.insert(place, listed);
            listed
        };
        Ok(listed == self.label_count(index.label)?)
    }

    /// Reads the nodes under one key and keeps them, unless there are many.
    fn keep_key(&self, label: u32, property: u32, key: &[u8]) -> Result<Option<Arc<[u64]>>> {
        let range = (label, property, key, 0)..=(label, property, key, u64::MAX);
        let entries = on!(self, index_entries => index_entries.range(range).map_err(storage))?;
        let mut ids = Vec::new();
        for entry in entries.take(MOST_FOR_KEY + 1) {
            ids.push(entry.map_err(storage)?.0.value().3);
        }
        if ids.len() > MOST_FOR_KEY {
            return Ok(None);
        }
        let ids: Arc<[u64]> = ids.into();
        let kept = &mut *self.kept.borrow_mut();
        if kept.sought_keys < MOST_SOUGHT {
            kept.sought_keys += 1;
            let keys = kept.sought.entry((label, property)).or_default();
            keys.insert(key.to_vec(), ids.clone());
        }
        Ok(Some(ids))
    }

    /// Fails if two nodes have the same value, among the keys from `first` to `last`.
    fn check_unique(&self, label: u32, property: u32, first: &[u8], last: &[u8]) -> Result<()> {
        let range = (label, property, first, 0)..=(label, property, last, u64::MAX);
        let mut key = Vec::new();
        let mut values: Vec<Value> = Vec::new();
        for entry in on!(self, index_entries => index_entries.range(range).map_err(storage)?) {
            let entry = entry.map_err(storage)?.0;
            let (_, _, next, id) = entry.value();
            if next != key {
                key = next.to_vec();
                values.clear();
            }
            let value = self.value(id, property)?;
            let Some(value) = value else {
                return Err(Error::Damaged(format!("an index lists node {id} wrongly")));
            };
            if values.iter().any(|v| v.equals(&value) == Some(true)) {
                let (label, property) = (self.name(label)?, self.name(property)?);
                let message = format!("more than one `{label}` has the `{property}` {value}");
                let kind = ErrorKind::ConstraintVerificationFailed;
                return Err(failed(kind, "ConstraintValidationFailed", message));
            }
            values.push(value);
        }
        Ok(())
    }

    /// Makes an index that is not there yet, with the nodes that already exist.
    pub(crate) fn create_index(&mut self, index: Index) -> Result<()> {
        self.kept.borrow_mut().forget();
        let Index {
            label,
            property,
            unique,
        } = index;
        self.writable()?
            .indexes
            .insert((label, property), unique)
            .map_err(storage)?;
        self.kept.borrow_mut().listed.remove(&(label, property));
        self.indexes.push(index);
        let ids: Vec<u64> = self.scan(Some(label))?.collect::<Result<_>>()?;
        for id in ids {
            let value = self.value(id, property)?;
            if let Some(key) = value.as_ref().and_then(index_key) {
                self.writable()?
                    .index_entries
                    .insert((label, property, key.as_slice(), id), ())
                    .map_err(storage)?;
            }
        }
        if unique {
            self.check_unique(label, property, &[], LAST_KEY)?;
        }
        Ok(())
    }

    pub(crate) fn drop_index(&mut self, index: Index) -> Result<()> {
        self.kept.borrow_mut().forget();
        let Index {
            label, property, ..
        } = index;
        self.indexes.retain(|other| *other != index);
        let tables = self.writable()?;
        tables.indexes.remove((label, property)).map_err(storage)?;
        let range = (label, property, &[][..], 0)..=(label, property, LAST_KEY, u64::MAX);
        tables
            .index_entries
            .retain_in(range, |_, ()| false)
            .map_err(storage)
    }

    /// Compares the tables with each other and describes every contradiction.
    pub(crate) fn contradictions(&self) -> Result<Vec<String>> {
        let mut found = Vec::new();
        let mut counts: HashMap<u32, u64> = HashMap::new();
        let mut entries = 0;
        for id in self.scan(None)? {
            let id = id?;
            let Some(node) = self.node(id)? else { continue };
            for (label, property, key) in self.places(&node) {
                entries += 1;
                let entry = (label, property, key.as_slice(), id);
                if on!(self, index_entries => index_entries.get(entry).map_err(storage)?.is_none())
                {
                    found.push(format!(
                        "node {id} is missing from the index of property {property}"
                    ));
                }
            }
            for label in node.labels {
                *counts.entry(label).or_default() += 1;
                self.name(label)?;
                if !self.has_label(id, label)? {
                    found.push(format!(
                        "node {id} is missing from the index of label {label}"
                    ));
                }
            }
        }
        for (label, count) in &counts {
            if self.label_count(*label)? != *count {
                found.push(format!("the count of label {label} is not {count}"));
            }
        }
        let indexed = on!(self, labels => labels.len().map_err(storage)?);
        if indexed != counts.values().sum::<u64>() {
            found.push("the label index has nodes without that label".into());
        }
        if on!(self, index_entries => index_entries.len().map_err(storage)?) == entries {
            for index in self.indexes.iter().filter(|index| index.unique) {
                match self.check_unique(index.label, index.property, &[], LAST_KEY) {
                    Err(Error::Query(error)) => found.push(error.message),
                    other => other?,
                }
            }
        } else {
            found.push("a property index has nodes that do not belong there".into());
        }
        let counts = self.type_counts()?;
        let mut types: BTreeMap<u32, u64> = BTreeMap::new();
        let ids = on!(self, relationships => relationships.range(0..).map_err(storage)?);
        let mut relationships = 0;
        for entry in ids {
            let (id, bytes) = entry.map_err(storage)?;
            let id = id.value();
            let record = RelationshipRecord::from_bytes(bytes.value())?;
            let RelationshipRecord {
                kind, start, end, ..
            } = record;
            relationships += 1;
            *types.entry(kind).or_default() += 1;
            self.name(kind)?;
            for node in [start, end] {
                if self.node(node)?.is_none() {
                    found.push(format!("relationship {id} has no node {node}"));
                }
            }
            let out = on_links!(self, outgoing => outgoing
                .get((start, kind, id)).map_err(storage)?.map(|v| v.value()));
            let into = on_links!(self, incoming => incoming
                .get((end, kind, id)).map_err(storage)?.map(|v| v.value()));
            if out != Some(end) || into != Some(start) {
                found.push(format!("relationship {id} is missing from a node's list"));
            }
        }
        if types != counts {
            found.push("the count of a relationship type is wrong".into());
        }
        let listed = [
            on_links!(self, outgoing => outgoing.len().map_err(storage)?),
            on_links!(self, incoming => incoming.len().map_err(storage)?),
        ];
        if listed != [relationships; 2] {
            found.push("a node lists a relationship that does not exist".into());
        }
        Ok(found)
    }
}
