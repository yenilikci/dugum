//! The graph in redb tables, seen from inside one transaction.

use std::cell::RefCell;
use std::collections::HashMap;

use redb::{
    ReadOnlyTable, ReadTransaction, ReadableTable, ReadableTableMetadata, Table, TableDefinition,
    TableHandle, WriteTransaction,
};

use crate::codec::{NodeRecord, Properties, RelationshipRecord};
use crate::error::{Error, Result, storage};
use crate::value::Value;

/// The layout of the tables and of the records in them.
const FORMAT: u64 = 1;

type Meta = TableDefinition<'static, &'static str, u64>;
type Names = TableDefinition<'static, u32, &'static str>;
type NameIds = TableDefinition<'static, &'static str, u32>;
type Records = TableDefinition<'static, u64, &'static [u8]>;
/// (node, type, relationship) to the node at the other end.
type Ends = TableDefinition<'static, (u64, u32, u64), u64>;
type Labels = TableDefinition<'static, (u32, u64), ()>;
type Counts = TableDefinition<'static, u32, u64>;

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

struct ReadTables {
    names: ReadOnlyTable<u32, &'static str>,
    name_ids: ReadOnlyTable<&'static str, u32>,
    nodes: ReadOnlyTable<u64, &'static [u8]>,
    relationships: ReadOnlyTable<u64, &'static [u8]>,
    outgoing: ReadOnlyTable<(u64, u32, u64), u64>,
    incoming: ReadOnlyTable<(u64, u32, u64), u64>,
    labels: ReadOnlyTable<(u32, u64), ()>,
    label_counts: ReadOnlyTable<u32, u64>,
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

/// One transaction's view of the graph.
pub(crate) struct Graph<'t> {
    tables: Tables<'t>,
    name_ids: RefCell<HashMap<String, u32>>,
    names: RefCell<HashMap<u32, String>>,
    next_node: u64,
    next_relationship: u64,
    label_changes: HashMap<u32, i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
        return match found {
            Some(FORMAT) => Ok(()),
            Some(found) if found > FORMAT => Err(Error::NewerFormat {
                found,
                supported: FORMAT,
            }),
            _ => Err(Error::NotDugum),
        };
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
    })
}

impl<'t> Graph<'t> {
    pub(crate) fn read(transaction: &ReadTransaction) -> Result<Self> {
        let tables = ReadTables {
            names: transaction.open_table(NAMES).map_err(storage)?,
            name_ids: transaction.open_table(NAME_IDS).map_err(storage)?,
            nodes: transaction.open_table(NODES).map_err(storage)?,
            relationships: transaction.open_table(RELATIONSHIPS).map_err(storage)?,
            outgoing: transaction.open_table(OUTGOING).map_err(storage)?,
            incoming: transaction.open_table(INCOMING).map_err(storage)?,
            labels: transaction.open_table(LABELS).map_err(storage)?,
            label_counts: transaction.open_table(LABEL_COUNTS).map_err(storage)?,
        };
        Ok(Self::new(Tables::Read(Box::new(tables)), 0, 0))
    }

    pub(crate) fn write(transaction: &'t WriteTransaction) -> Result<Self> {
        let tables = tables_of(transaction)?;
        let next = |name| -> Result<u64> {
            Ok(tables
                .meta
                .get(name)
                .map_err(storage)?
                .map_or(0, |v| v.value()))
        };
        let (node, relationship) = (next("next_node")?, next("next_relationship")?);
        Ok(Self::new(
            Tables::Write(Box::new(tables)),
            node,
            relationship,
        ))
    }

    fn new(tables: Tables<'t>, next_node: u64, next_relationship: u64) -> Self {
        Self {
            tables,
            name_ids: RefCell::default(),
            names: RefCell::default(),
            next_node,
            next_relationship,
            label_changes: HashMap::new(),
        }
    }

    /// Stores what was kept in memory. Call it once, before the commit.
    pub(crate) fn finish(mut self) -> Result<()> {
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
        Ok(on!(self, labels => labels.get((label, node)).map_err(storage)?.is_some()))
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
        let tables = self.writable()?;
        tables.relationships.remove(id).map_err(storage)?;
        tables.outgoing.remove((start, kind, id)).map_err(storage)?;
        tables.incoming.remove((end, kind, id)).map_err(storage)?;
        Ok(())
    }

    /// Compares the tables with each other and describes every contradiction.
    pub(crate) fn contradictions(&self) -> Result<Vec<String>> {
        let mut found = Vec::new();
        let mut counts: HashMap<u32, u64> = HashMap::new();
        for id in self.scan(None)? {
            let id = id?;
            let Some(node) = self.node(id)? else { continue };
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
