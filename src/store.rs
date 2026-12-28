//! The graph in redb tables, seen from inside one transaction.

use std::cell::RefCell;
use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use redb::{
    ReadOnlyTable, ReadTransaction, ReadableDatabase, ReadableTable, ReadableTableMetadata, Table,
    TableDefinition, TableHandle, WriteTransaction,
};

use crate::codec::{KeyRange, NodeRecord, Properties, RelationshipRecord, index_key};
use crate::error::{Error, ErrorKind, Result, failed, storage};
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
    outgoing: Table<'t, (u64, u32, u64), u64>,
    incoming: Table<'t, (u64, u32, u64), u64>,
    labels: Table<'t, (u32, u64), ()>,
    label_counts: Table<'t, u32, u64>,
    indexes: Table<'t, (u32, u32), bool>,
    index_entries: Table<'t, EntryKey, ()>,
}

enum Tables<'t> {
    Read(Box<ReadTables>),
    Write(Box<WriteTables<'t>>),
}

/// Runs the same code on a table of either kind of transaction.
macro_rules! on {
    ($graph:expr, $table:ident => $use:expr) => {
        match &$graph.tables {
            Tables::Read(tables) => {
                let $table = &tables.$table;
                $use
            }
            Tables::Write(tables) => {
                let $table = &tables.$table;
                $use
            }
        }
    };
}

/// How many relationships are kept in memory at most, which is about 32 MB. A node
/// counts as three more, for its place in the map, and 256 bits of a label as one.
const MOST_KEPT: usize = 1 << 20;

/// What searches ask for again and again. A change to the graph empties it.
#[derive(Default)]
pub(crate) struct Kept {
    /// The state of the graph that it belongs to, if other queries may use it.
    version: Option<u64>,
    /// Whether this transaction changed something that is kept here.
    changed: bool,
    /// Whether there was no room for something.
    full: bool,
    hops: HashMap<(u64, Direction, Option<u32>), Arc<[Hop]>>,
    /// What counts towards [`MOST_KEPT`].
    size: usize,
    labels: HashMap<u32, Labelled>,
}

/// The nodes with a label.
enum Labelled {
    /// How often to ask the table before it is cheaper to read all of them.
    Ask(u64),
    /// A bit for each node, by its id.
    Bits(Vec<u64>),
}

impl Kept {
    /// Call it when relationships or labels change.
    fn forget(&mut self) {
        *self = Self {
            changed: true,
            ..Self::default()
        };
    }

    /// Whether there is room for this much more. Counts it if there is.
    fn has_room(&mut self, size: usize) -> bool {
        let fits = self.size + size <= MOST_KEPT;
        if fits {
            self.size += size;
        } else {
            self.full = true;
        }
        fits
    }
}

/// Hands what one query has read to the next one. Queries that run at the same time do
/// not share it, so none of them waits for another.
#[derive(Default)]
pub(crate) struct Shelf(Mutex<Shelved>);

#[derive(Default)]
struct Shelved {
    kept: Option<Kept>,
    /// Goes up before each commit that changes relationships or labels.
    version: u64,
    /// The number of those commits that have not returned yet.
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

    /// Starts to read, with what is kept of exactly the state that the transaction sees.
    pub(crate) fn begin_read(&self, database: &redb::Database) -> Result<(ReadTransaction, Kept)> {
        // No commit can start or end between the two, as both need the lock.
        let mut shelved = self.lock();
        let transaction = database.begin_read().map_err(storage)?;
        if shelved.commits > 0 {
            // It is not known which state this is.
            return Ok((transaction, Kept::default()));
        }
        let mut kept = shelved.kept.take().unwrap_or_default();
        kept.version = Some(shelved.version);
        Ok((transaction, kept))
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

    /// Commits, and empties the shelf if the transaction changed what is on it.
    pub(crate) fn commit(&self, transaction: WriteTransaction, kept: &RefCell<Kept>) -> Result<()> {
        if !kept.borrow().changed {
            return transaction.commit().map_err(storage);
        }
        {
            let mut shelved = self.lock();
            shelved.version += 1;
            shelved.commits += 1;
            shelved.kept = None;
        }
        // The lock is free meanwhile, as a commit waits for the disk. If it panics, the
        // count stays up and nothing is shared any more, which is safe.
        let result = transaction.commit().map_err(storage);
        self.lock().commits -= 1;
        result
    }
}

/// One transaction's view of the graph.
pub(crate) struct Graph<'t> {
    tables: Tables<'t>,
    name_ids: RefCell<HashMap<String, u32>>,
    names: RefCell<HashMap<u32, String>>,
    kept: &'t RefCell<Kept>,
    next_node: u64,
    next_relationship: u64,
    label_changes: HashMap<u32, i64>,
    pub(crate) indexes: Vec<Index>,
    /// Where a unique index has to be checked before the commit.
    unchecked: BTreeSet<Place>,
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

/// A relationship seen from one of its nodes.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Hop {
    pub(crate) relationship: u64,
    pub(crate) start: u64,
    pub(crate) end: u64,
    /// The node that the hop leads to.
    pub(crate) to: u64,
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
            Some(FORMAT) => return Ok(()),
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
    drop(tables_of(&transaction)?);
    transaction
        .open_table(META)
        .map_err(storage)?
        .insert("format", FORMAT)
        .map_err(storage)?;
    transaction.commit().map_err(storage)
}

fn tables_of(transaction: &WriteTransaction) -> Result<WriteTables<'_>> {
    Ok(WriteTables {
        meta: transaction.open_table(META).map_err(storage)?,
        names: transaction.open_table(NAMES).map_err(storage)?,
        name_ids: transaction.open_table(NAME_IDS).map_err(storage)?,
        nodes: transaction.open_table(NODES).map_err(storage)?,
        relationships: transaction.open_table(RELATIONSHIPS).map_err(storage)?,
        outgoing: transaction.open_table(OUTGOING).map_err(storage)?,
        incoming: transaction.open_table(INCOMING).map_err(storage)?,
        labels: transaction.open_table(LABELS).map_err(storage)?,
        label_counts: transaction.open_table(LABEL_COUNTS).map_err(storage)?,
        indexes: transaction.open_table(INDEXES).map_err(storage)?,
        index_entries: transaction.open_table(INDEX_ENTRIES).map_err(storage)?,
    })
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
    pub(crate) fn read(transaction: &ReadTransaction, kept: &'t RefCell<Kept>) -> Result<Self> {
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
        Ok(Self::new(
            Tables::Read(Box::new(tables)),
            kept,
            0,
            0,
            indexes,
        ))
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
            name_ids: RefCell::default(),
            names: RefCell::default(),
            kept,
            next_node,
            next_relationship,
            label_changes: HashMap::new(),
            indexes,
            unchecked: BTreeSet::new(),
        }
    }

    /// Checks the unique values and stores what was kept in memory. Call it once, before
    /// the commit.
    pub(crate) fn finish(mut self) -> Result<()> {
        for (label, property, key) in &self.unchecked {
            self.check_unique(*label, *property, key, key)?;
        }
        let (node, relationship) = (self.next_node, self.next_relationship);
        let changes = std::mem::take(&mut self.label_changes);
        let tables = self.writable()?;
        tables.meta.insert("next_node", node).map_err(storage)?;
        tables
            .meta
            .insert("next_relationship", relationship)
            .map_err(storage)?;
        for (label, change) in changes {
            let old = tables
                .label_counts
                .get(label)
                .map_err(storage)?
                .map_or(0, |v| v.value());
            let new = old
                .checked_add_signed(change)
                .ok_or_else(|| Error::Damaged(format!("the count of label {label} is wrong")))?;
            tables.label_counts.insert(label, new).map_err(storage)?;
        }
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
        if let Some(id) = self.name_ids.borrow().get(name) {
            return Ok(Some(*id));
        }
        let id = on!(self, name_ids => name_ids.get(name).map_err(storage)?.map(|v| v.value()));
        if let Some(id) = id {
            self.name_ids.borrow_mut().insert(name.to_owned(), id);
        }
        Ok(id)
    }

    pub(crate) fn name(&self, id: u32) -> Result<String> {
        if let Some(name) = self.names.borrow().get(&id) {
            return Ok(name.clone());
        }
        let name =
            on!(self, names => names.get(id).map_err(storage)?.map(|v| v.value().to_owned()))
                .ok_or_else(|| Error::Damaged(format!("name {id} is missing")))?;
        self.names.borrow_mut().insert(id, name.clone());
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
        self.name_ids.borrow_mut().insert(name.to_owned(), id);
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
        let name = self.find_name(name)?;
        on!(self, nodes => {
            let Some(bytes) = nodes.get(id).map_err(storage)? else { return Ok(None) };
            let Some(name) = name else { return Ok(Some(None)) };
            NodeRecord::property(bytes.value(), name).map(Some)
        })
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

    pub(crate) fn has_label(&self, node: u64, label: u32) -> Result<bool> {
        let kept = &mut *self.kept.borrow_mut();
        let place = |id: u64| {
            (
                usize::try_from(id / 64).unwrap_or(usize::MAX),
                1 << (id % 64),
            )
        };
        if let Entry::Vacant(entry) = kept.labels.entry(label) {
            // The bits also cost something for the nodes without the label.
            let size = self.label_count(label)?.max(self.last_with(label)? / 64);
            entry.insert(Labelled::Ask(size / 2));
        }
        if let Some(Labelled::Ask(left)) = kept.labels.get_mut(&label) {
            if *left == 0 {
                let words = place(self.last_with(label)?).0 + 1;
                if kept.has_room(words.div_ceil(4)) {
                    let mut bits = vec![0; words];
                    for id in self.scan(Some(label))? {
                        let (word, bit) = place(id?);
                        bits[word] |= bit;
                    }
                    kept.labels.insert(label, Labelled::Bits(bits));
                } else {
                    kept.labels.insert(label, Labelled::Ask(u64::MAX));
                }
            } else {
                *left -= 1;
            }
        }
        if let Some(Labelled::Bits(bits)) = kept.labels.get(&label) {
            let (word, bit) = place(node);
            return Ok(bits.get(word).is_some_and(|bits| bits & bit != 0));
        }
        Ok(on!(self, labels => labels.get((label, node)).map_err(storage)?.is_some()))
    }

    /// The highest id of a node with this label, 0 if there is none.
    fn last_with(&self, label: u32) -> Result<u64> {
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

    /// Like [`Self::hops`], but keeps the answer for the next time.
    pub(crate) fn kept_hops(
        &self,
        node: u64,
        direction: Direction,
        types: Option<&[u32]>,
    ) -> Result<Arc<[Hop]>> {
        let kind = match types {
            None => None,
            Some([kind]) => Some(*kind),
            Some(_) => return Ok(self.hops(node, direction, types)?.into()),
        };
        let key = (node, direction, kind);
        if let Some(hops) = self.kept.borrow().hops.get(&key) {
            return Ok(hops.clone());
        }
        let hops: Arc<[Hop]> = self.hops(node, direction, types)?.into();
        let kept = &mut *self.kept.borrow_mut();
        if kept.has_room(hops.len() + 3) {
            kept.hops.insert(key, hops.clone());
        }
        Ok(hops)
    }

    /// The relationships of a node, those of `types` only unless it is `None`.
    pub(crate) fn hops(
        &self,
        node: u64,
        direction: Direction,
        types: Option<&[u32]>,
    ) -> Result<Vec<Hop>> {
        let mut hops = Vec::new();
        let ranges = match types {
            Some(types) => types
                .iter()
                .map(|t| (node, *t, 0)..=(node, *t, u64::MAX))
                .collect(),
            None => vec![(node, 0, 0)..=(node, u32::MAX, u64::MAX)],
        };
        for range in ranges {
            if direction != Direction::Incoming {
                for entry in on!(self, outgoing => outgoing.range(range.clone()).map_err(storage)?)
                {
                    let (key, other) = entry.map_err(storage)?;
                    let (relationship, to) = (key.value().2, other.value());
                    hops.push(Hop {
                        relationship,
                        start: node,
                        end: to,
                        to,
                    });
                }
            }
            if direction != Direction::Outgoing {
                for entry in on!(self, incoming => incoming.range(range).map_err(storage)?) {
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
                }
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
        if record.labels != old_labels {
            self.kept.borrow_mut().forget();
        }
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
        self.kept.borrow_mut().forget();
        let RelationshipRecord {
            kind, start, end, ..
        } = *record;
        let tables = self.writable()?;
        tables
            .outgoing
            .insert((start, kind, id), end)
            .map_err(storage)?;
        tables
            .incoming
            .insert((end, kind, id), start)
            .map_err(storage)?;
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
        self.kept.borrow_mut().forget();
        let tables = self.writable()?;
        tables.relationships.remove(id).map_err(storage)?;
        tables.outgoing.remove((start, kind, id)).map_err(storage)?;
        tables.incoming.remove((end, kind, id)).map_err(storage)?;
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
    ) -> Box<dyn Iterator<Item = Result<u64>> + '_> {
        let entries = move |(first, last): KeyRange| {
            let range = (label, property, &first[..], 0)..=(label, property, &last[..], u64::MAX);
            on!(self, index_entries => index_entries.range(range).map_err(storage))
        };
        Box::new(ranges.into_iter().flat_map(move |range| {
            let (entries, error) = match entries(range) {
                Ok(entries) => (Some(entries), None),
                Err(error) => (None, Some(Err(error))),
            };
            let ids = entries.into_iter().flatten();
            error
                .into_iter()
                .chain(ids.map(|entry| Ok(entry.map_err(storage)?.0.value().3)))
        }))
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
        let Index {
            label,
            property,
            unique,
        } = index;
        self.writable()?
            .indexes
            .insert((label, property), unique)
            .map_err(storage)?;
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
            self.name(kind)?;
            for node in [start, end] {
                if self.node(node)?.is_none() {
                    found.push(format!("relationship {id} has no node {node}"));
                }
            }
            let out = on!(self, outgoing => outgoing
                .get((start, kind, id)).map_err(storage)?.map(|v| v.value()));
            let into = on!(self, incoming => incoming
                .get((end, kind, id)).map_err(storage)?.map(|v| v.value()));
            if out != Some(end) || into != Some(start) {
                found.push(format!("relationship {id} is missing from a node's list"));
            }
        }
        let listed = [
            on!(self, outgoing => outgoing.len().map_err(storage)?),
            on!(self, incoming => incoming.len().map_err(storage)?),
        ];
        if listed != [relationships; 2] {
            found.push("a node lists a relationship that does not exist".into());
        }
        Ok(found)
    }
}
