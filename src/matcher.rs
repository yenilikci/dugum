//! Finds the places in the graph where a pattern fits.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::sync::{Arc, OnceLock};

use crate::ast::Operator;
use crate::codec::{
    KeyRange, has_exact_key, index_key, keys_from, keys_up_to, keys_with_prefix, sorted_keys,
    sorted_part,
};
use crate::count::{Counter, Follow};
use crate::dense::Hop;
use crate::engine::Engine;
use crate::error::Result;
use crate::eval::wrong_type;
use crate::explain::{Line, arrow, count, node};
use crate::plan::{Aggregate, AggregateKind, Expr, NodePattern, Pattern, RelationshipPattern};
use crate::row::{Row, Slot};
use crate::store::{Direction, Graph, Index};
use crate::value::{Name, Node, Path, Relationship, Value};

/// How many nodes are taken to share a value in an index that is not unique.
// shortcut: a guess, count the values of an index once routes start at the wrong end
const USUAL_MATCHES: u64 = 10;
/// Which part of the nodes is taken to be within a range: one in this many.
const USUAL_RANGE: u64 = 3;

/// Which part of the nodes a search in the order of an index looks at before it gives up:
/// one in this many.
const GIVE_UP: u64 = 8;

/// How many nodes from an index go to a group at a time.
const MOST_NODES: usize = 1024;

/// The order in which the parts of a pattern are looked up.
#[derive(Debug)]
pub(crate) struct Route {
    moves: Vec<Move>,
    /// Tests that need a whole path.
    last_tests: Vec<usize>,
    /// The last moves once more, as far as they only follow relationships and test
    /// nothing but labels.
    follows: Vec<Follow>,
    /// Whether the last move is all that the row still needs, apart from its tests.
    ends_there: bool,
    /// About how many nodes it starts from.
    starts: u64,
    /// How the group after this pattern can take what the last moves find.
    tail: OnceLock<Option<Tail>>,
}

/// The moves that a [`Counter`] does.
#[derive(Debug)]
struct Tail {
    /// The first of them in [`Route::follows`].
    first: usize,
    /// The slots that they fill.
    slots: Vec<usize>,
    /// The slot of the last node, if it is not enough to count.
    end: Option<usize>,
}

/// What a search hands to a group.
pub(crate) enum Found<'a> {
    /// The row.
    Row,
    /// This many rows. What the group does not read is only not null in them.
    Times(u64),
    /// A row for each of these nodes, which belong into this slot. The rest is the same.
    Nodes(usize, &'a [u64]),
}

/// What an `ORDER BY` with a `LIMIT` asks for first: a property of a node.
pub(crate) struct ByProperty<'a> {
    slot: usize,
    name: &'a str,
    descending: bool,
    /// Whether nothing else decides between equal values.
    is_all: bool,
    /// Identifies it in its plan.
    address: usize,
}

impl<'a> ByProperty<'a> {
    /// `columns` are the values that are in the row after the first `width` ones.
    pub(crate) fn new(keys: &'a [(Expr, bool)], width: usize, columns: &'a [Expr]) -> Option<Self> {
        let (key, descending) = keys.first()?;
        // What a column stands for, and anything else as it is.
        let resolve = |expr: &'a Expr| match expr {
            Expr::Slot(slot) if *slot >= width => columns.get(slot - width),
            _ => Some(expr),
        };
        let Expr::Property(owner, name) = resolve(key)? else {
            return None;
        };
        let Expr::Slot(slot) = resolve(owner)? else {
            return None;
        };
        Some(Self {
            slot: *slot,
            name,
            descending: *descending,
            is_all: keys.len() == 1,
            address: std::ptr::from_ref(key).addr(),
        })
    }
}

/// Whether a search can go in the order of an index.
pub(crate) enum InOrder {
    /// No, the usual way is better.
    No,
    /// There is nothing to find.
    Empty,
    Search(Box<SearchInOrder>),
}

pub(crate) struct SearchInOrder {
    index: Index,
    ranges: Vec<KeyRange>,
    /// Whether the ranges have all nodes that can fit.
    has_all: bool,
    /// How many nodes to look at before the usual way is better.
    left: u64,
    row: Row,
    pub(crate) route: Arc<Option<Route>>,
}

#[derive(Debug)]
struct Move {
    go: Go,
    /// About how many nodes it finds, if it looks for one on its own.
    estimate: Option<u64>,
    /// Nodes that this move reaches, with the labels that they need.
    reached: Vec<(usize, Vec<u32>)>,
    /// Places in [`Pattern::tests`] that can be tested after this move.
    tests: Vec<usize>,
    /// Whether the conditions of a [`Go::Seek`] are all of these tests, so that they need
    /// no second look if the keys of the index are exact.
    is_sought: bool,
}

#[derive(Debug)]
enum Go {
    /// The node is already in the row.
    Stay,
    Scan {
        node: usize,
        label: Option<u32>,
    },
    /// Finds the node in an index.
    Seek {
        node: usize,
        label: u32,
        property: u32,
        /// One with `=` or `IN`, or all that limit a range.
        conditions: Vec<Condition>,
    },
    /// Follows relationships from one end of `relationship` to the other.
    Expand {
        relationship: usize,
        /// Whether it goes from the pattern's `to` to its `from`.
        backwards: bool,
        types: Option<Vec<u32>>,
        /// Whether the other end is already known.
        closes: bool,
    },
    /// The relationship is already in the row, but its ends are not.
    Ends {
        relationship: usize,
        types: Option<Vec<u32>>,
    },
}

/// A comparison of a property with a value that is known before the node.
#[derive(Debug, Clone, Copy)]
struct Condition {
    /// The place in [`Pattern::tests`].
    test: usize,
    /// The place in the [`comparisons`] of that test.
    part: usize,
    /// As if the property were on the left.
    operator: Operator,
    value_first: bool,
}

impl Engine<'_> {
    /// Calls `found` with each row that fits, until it returns false. The search goes on
    /// with the same row, so [`Pattern::copy`] makes one to keep.
    /// Returns false if it was stopped that way.
    pub(crate) fn matches(
        &self,
        pattern: &Pattern,
        row: Row,
        found: &mut dyn FnMut(&mut Row) -> Result<bool>,
    ) -> Result<bool> {
        self.matches_for(pattern, row, None, &mut |row, _| found(row))
    }

    /// Like [`Self::matches`], for these keys and aggregates of a group. It always has to
    /// be the same group for a pattern. With `None`, all that is found are rows.
    pub(crate) fn matches_for(
        &self,
        pattern: &Pattern,
        mut row: Row,
        group: Option<(&[Expr], &[Aggregate])>,
        found: &mut dyn FnMut(&mut Row, Found<'_>) -> Result<bool>,
    ) -> Result<bool> {
        if !has_all_bound(pattern, &row)? {
            return Ok(true);
        }
        let shared = self.route(pattern)?;
        let Some(route) = &*shared else {
            self.trace_search(pattern, &shared, None, &[Some(0)])?;
            return Ok(true);
        };
        row.resize(pattern.width, Slot::NULL);
        let walks = vec![Vec::new(); pattern.relationships.len()];
        let tail = group.and_then(|(keys, aggregates)| {
            let tail = route
                .tail
                .get_or_init(|| find_tail(pattern, route, keys, aggregates));
            tail.as_ref()
        });
        let counter = tail.map(|tail| {
            for slot in &tail.slots {
                row[*slot] = Value::Boolean(true).into();
            }
            let follows = &route.follows[tail.first..];
            Counter::new(&self.graph, follows, pattern.nodes.len(), tail.end)
        });
        let mut search = Search {
            engine: self,
            pattern,
            route,
            row,
            used: Vec::new(),
            walks,
            counter,
            takes_nodes: group.is_some(),
            tally: self.tally(route),
            found,
        };
        let go_on = search.go(0)?;
        if let Some(tally) = search.tally {
            let mut rows: Vec<_> = tally.into_iter().map(Some).collect();
            // The counter only knows how many rows its last move finds.
            if let Some(counter) = &search.counter {
                let end = route.moves.len();
                rows[end - counter.len()..end - 1].fill(None);
            }
            self.trace_search(pattern, &shared, None, &rows)?;
        }
        Ok(go_on)
    }

    /// Room to count the rows after each move and at the end, if somebody asks for them.
    fn tally(&self, route: &Route) -> Option<Vec<u64>> {
        self.trace.as_ref().map(|_| vec![0; route.moves.len() + 1])
    }

    /// A line for each move of a route and one for its end. What does nothing has none.
    pub(crate) fn describe_route(
        &self,
        pattern: &Pattern,
        route: Option<&Route>,
        order: Option<&ByProperty<'_>>,
    ) -> Result<Vec<Option<Line>>> {
        let line = |text, estimate| {
            Some(Line {
                text,
                estimate,
                rows: Some(0),
            })
        };
        let Some(route) = route else {
            let text = "Find nothing, as no node has one of the labels";
            return Ok(vec![line(text.to_owned(), Some(0))]);
        };
        let tested = |tests: usize| match tests {
            0 => String::new(),
            tests => format!(", test {}", count(tests, "condition")),
        };
        let mut lines = Vec::new();
        for (at, step) in route.moves.iter().enumerate() {
            let mut tests = step.tests.len();
            let text = match &step.go {
                Go::Stay => {
                    let first = order.and_then(|order| {
                        let first = pattern.nodes.iter().position(|n| n.slot == order.slot)?;
                        Some((first, order))
                    });
                    let needs = step.reached.iter().filter(|reached| !reached.1.is_empty());
                    let needs: Vec<_> = needs.map(|(at, _)| node(pattern, *at, false)).collect();
                    match first {
                        Some((first, order)) if at == 0 => {
                            let way = if order.descending { ", backwards" } else { "" };
                            let node = node(pattern, first, false);
                            let name = Name(order.name);
                            format!("Read {node} in the order of the index on {name}{way}")
                        }
                        _ if needs.is_empty() && tests == 0 => {
                            lines.push(None);
                            continue;
                        }
                        _ if needs.is_empty() => {
                            lines.push(line(format!("Test {}", count(tests, "condition")), None));
                            continue;
                        }
                        _ => format!("Check {}", needs.join(", ")),
                    }
                }
                Go::Scan { node: at, .. } => format!("Read every {}", node(pattern, *at, false)),
                Go::Seek {
                    node: at,
                    property,
                    conditions,
                    ..
                } => {
                    tests -= step
                        .tests
                        .iter()
                        .filter(|test| conditions.iter().any(|c| c.test == **test))
                        .count();
                    let how = match conditions.first().map(|c| c.operator) {
                        Some(Operator::Equal) => "",
                        Some(Operator::In) => "a list of ",
                        _ => "a range of ",
                    };
                    let name = self.graph.name(*property)?;
                    let node = node(pattern, *at, false);
                    format!("Look up {node} by {how}{} in its index", Name(&name))
                }
                Go::Expand {
                    relationship,
                    backwards,
                    closes,
                    ..
                } => {
                    let RelationshipPattern { from, to, .. } = pattern.relationships[*relationship];
                    let (from, to) = if *backwards { (to, from) } else { (from, to) };
                    let verb = if *closes { "Check" } else { "Follow" };
                    let from = node(pattern, from, true);
                    let arrow = arrow(pattern, *relationship, *backwards);
                    format!("{verb} {from}{arrow}{}", node(pattern, to, *closes))
                }
                Go::Ends { relationship, .. } => {
                    let RelationshipPattern { from, to, .. } = pattern.relationships[*relationship];
                    let arrow = arrow(pattern, *relationship, false);
                    let [from, to] = [from, to].map(|at| node(pattern, at, false));
                    format!("Go to the ends of {from}{arrow}{to}")
                }
            };
            lines.push(line(text + &tested(tests), step.estimate));
        }
        lines.push(match route.last_tests.len() {
            0 => None,
            tests => line(
                format!("Test {} on the whole path", count(tests, "condition")),
                None,
            ),
        });
        Ok(lines)
    }

    /// Calls `found` with rows that fit, in the order of a property, until none that is left
    /// can be among the first `most`. `found` returns how many rows there are.
    ///
    /// Returns false if no index is of use. The rows until then do not count.
    pub(crate) fn matches_in_order(
        &self,
        pattern: &Pattern,
        row: &Row,
        order: &ByProperty<'_>,
        most: u64,
        found: &mut dyn FnMut(&mut Row) -> Result<u64>,
    ) -> Result<bool> {
        let search = match self.in_order(pattern, row, order, most)? {
            InOrder::No => return Ok(false),
            InOrder::Empty => return Ok(true),
            InOrder::Search(search) => *search,
        };
        let SearchInOrder {
            index,
            ranges,
            has_all,
            mut left,
            row,
            route: shared,
        } = search;
        let Some(route) = &*shared else {
            return Ok(true);
        };
        let rows = Cell::new(0);
        let mut search = Search {
            engine: self,
            pattern,
            route,
            row,
            used: Vec::new(),
            walks: vec![Vec::new(); pattern.relationships.len()],
            counter: None,
            takes_nodes: false,
            tally: self.tally(route),
            found: &mut |row, _| {
                rows.set(found(row)?);
                Ok(true)
            },
        };
        let mut last = Vec::new();
        let mut is_stopped = false;
        let mut is_found = has_all;
        for range in &ranges {
            let mut is_done = false;
            let mut visit = |key: &[u8], id| {
                let (part, is_equal) = sorted_part(key);
                if part != last {
                    is_done = rows.get() >= most;
                    last.clear();
                    last.extend_from_slice(part);
                }
                if is_done || left == 0 {
                    return Ok(false);
                }
                left -= 1;
                put_node(&mut search.row[order.slot], id);
                search.go(0)?;
                is_done = order.is_all && is_equal && rows.get() >= most;
                Ok(!is_done)
            };
            if !self
                .graph
                .each_entry(index, range, order.descending, &mut visit)?
            {
                is_stopped = true;
                is_found = is_done;
                break;
            }
        }
        is_found |= !is_stopped && rows.get() >= most;
        // Otherwise the usual way starts again.
        if is_found && let Some(tally) = search.tally {
            let tally: Vec<_> = tally.into_iter().map(Some).collect();
            self.trace_search(pattern, &shared, Some(order), &tally)?;
        }
        Ok(is_found)
    }

    /// Decides whether [`Self::matches_in_order`] is of use, and prepares it.
    pub(crate) fn in_order(
        &self,
        pattern: &Pattern,
        row: &Row,
        order: &ByProperty<'_>,
        most: u64,
    ) -> Result<InOrder> {
        let is_node = |n: &NodePattern| n.slot == order.slot && !n.bound;
        let Some(first) = pattern.nodes.iter().position(is_node) else {
            return Ok(InOrder::No);
        };
        let Some(index) = self.index_for(&pattern.nodes[first], order.name)? else {
            return Ok(InOrder::No);
        };
        if !has_all_bound(pattern, row)? {
            return Ok(InOrder::Empty);
        }
        let route = self.route(pattern)?;
        let Some(route) = &*route else {
            return Ok(InOrder::Empty);
        };
        // The usual way is as good if it starts from so few nodes.
        if route.starts <= most {
            return Ok(InOrder::No);
        }
        // Most nodes may turn out not to fit. After this many the usual way is better, as
        // it reads them in the order in which they are stored.
        let left = (route.starts / GIVE_UP).saturating_add(most.saturating_mul(2));

        let mut row = row.clone();
        row.resize(pattern.width, Slot::NULL);
        let known: Vec<bool> = pattern.nodes.iter().map(|n| n.bound).collect();
        let open: Vec<usize> = (0..pattern.relationships.len()).collect();
        let unknown = unknown_slots(pattern, &known, &open);
        let mut conditions = conditions(pattern, order.slot, order.name, &unknown);
        conditions.retain(|condition| condition.operator != Operator::In);
        // Without a condition, the nodes that the index does not list are the last ones, or
        // the first in descending order.
        let has_all = !conditions.is_empty() || self.graph.lists_all(index)?;
        if order.descending && !has_all {
            return Ok(InOrder::No);
        }
        let mut ranges: Vec<KeyRange> = if conditions.is_empty() {
            sorted_keys().collect()
        } else if let Some((ranges, _)) = self.key_ranges(pattern, &conditions, &mut row) {
            ranges
        } else {
            return Ok(InOrder::No);
        };
        if order.descending {
            ranges.reverse();
        }

        let given = Some((first, index.label));
        let route = self.kept_route(order.address, || self.find_route(pattern, given))?;
        if route.is_none() {
            return Ok(InOrder::Empty);
        }
        Ok(InOrder::Search(Box::new(SearchInOrder {
            index,
            ranges,
            has_all,
            left,
            row,
            route,
        })))
    }

    /// The index for a property of a node.
    fn index_for(&self, node: &NodePattern, name: &str) -> Result<Option<Index>> {
        if self.graph.indexes.is_empty() {
            return Ok(None);
        }
        let property = self.graph.find_name(name)?;
        for label in &node.labels {
            let label = self.graph.find_name(label)?;
            let mut indexes = self.graph.indexes.iter();
            let index = indexes.find(|i| (Some(i.label), Some(i.property)) == (label, property));
            if index.is_some() {
                return Ok(index.copied());
            }
        }
        Ok(None)
    }

    /// The route for a pattern, or `None` if the graph has none of its labels.
    pub(crate) fn route(&self, pattern: &Pattern) -> Result<Arc<Option<Route>>> {
        let address = std::ptr::from_ref(pattern).addr();
        self.kept_route(address, || self.find_route(pattern, None))
    }

    /// The plan does not move while it is used, so the address of a part identifies it.
    fn kept_route(
        &self,
        address: usize,
        find: impl FnOnce() -> Result<Option<Route>>,
    ) -> Result<Arc<Option<Route>>> {
        let key = (self.plan, address);
        if let Some(route) = self.graph.route(key) {
            return Ok(route);
        }
        let route = Arc::new(find()?);
        self.graph.keep_route(key, route.clone());
        Ok(route)
    }

    /// Starts where the fewest nodes are, and follows relationships from there. `given` is
    /// a node that is found in another way before, and a label that it has.
    #[allow(
        clippy::too_many_lines,
        reason = "the steps of a search belong together"
    )]
    fn find_route(&self, pattern: &Pattern, given: Option<(usize, u32)>) -> Result<Option<Route>> {
        let mut labels = Vec::new();
        for node in &pattern.nodes {
            let ids = node.labels.iter().map(|label| self.graph.find_name(label));
            match ids.collect::<Result<Option<Vec<u32>>>>()? {
                Some(ids) => labels.push(ids),
                None => return Ok(None),
            }
        }
        // The rarest label of a node, and how many nodes have it.
        let mut starts = Vec::new();
        for ids in &labels {
            let mut start = (self.graph.node_count()?, None);
            for id in ids {
                let count = self.graph.label_count(*id)?;
                if start.1.is_none() || count < start.0 {
                    start = (count, Some(*id));
                }
            }
            starts.push(start);
        }
        let types = |relationship: &RelationshipPattern| -> Result<Option<Vec<u32>>> {
            if relationship.types.is_empty() {
                return Ok(None);
            }
            let ids = relationship.types.iter().map(|t| self.graph.find_name(t));
            let mut ids: Vec<u32> = ids
                .collect::<Result<Vec<_>>>()?
                .into_iter()
                .flatten()
                .collect();
            ids.sort_unstable();
            ids.dedup();
            Ok(Some(ids))
        };

        if let Some((node, label)) = given {
            labels[node].retain(|l| *l != label);
        }
        let given = given.map(|(node, _)| node);
        let nodes = pattern.nodes.iter().enumerate();
        let mut known: Vec<bool> = nodes.map(|(at, n)| n.bound || Some(at) == given).collect();
        let mut first = None;
        let mut open: Vec<usize> = (0..pattern.relationships.len()).collect();
        let mut moves = Vec::new();
        let bound = (0..known.len()).filter(|node| known[*node]);
        let reached: Vec<_> = bound.map(|node| (node, labels[node].clone())).collect();
        moves.push(Move {
            go: Go::Stay,
            estimate: None,
            reached,
            tests: Vec::new(),
            is_sought: false,
        });
        loop {
            // Closing a circle only removes rows, so it comes first; a walk of any
            // length can add the most rows, so it comes last.
            let next = open
                .iter()
                .copied()
                .filter(|r| {
                    let r = &pattern.relationships[*r];
                    known[r.from] || known[r.to] || (r.bound && r.length.is_none())
                })
                .min_by_key(|r| {
                    let r = &pattern.relationships[*r];
                    (
                        !(known[r.from] && known[r.to]),
                        !r.bound,
                        r.length.is_some(),
                    )
                });
            if let Some(at) = next {
                open.retain(|r| *r != at);
                let relationship = &pattern.relationships[at];
                let RelationshipPattern { from, to, .. } = *relationship;
                let types = types(relationship)?;
                let mut reached = Vec::new();
                for node in [from, to] {
                    if !std::mem::replace(&mut known[node], true) {
                        reached.push((node, labels[node].clone()));
                    }
                }
                let go = if reached.len() == 2 || (from == to && reached.len() == 1) {
                    Go::Ends {
                        relationship: at,
                        types,
                    }
                } else {
                    let backwards = reached.first().is_some_and(|(node, _)| *node == from);
                    let closes = reached.is_empty();
                    Go::Expand {
                        relationship: at,
                        backwards,
                        types,
                        closes,
                    }
                };
                moves.push(Move {
                    go,
                    estimate: None,
                    reached,
                    tests: Vec::new(),
                    is_sought: false,
                });
            } else if known.contains(&false) {
                let mut best: Option<(u64, usize, Go)> = None;
                for node in (0..known.len()).filter(|node| !known[*node]) {
                    let unknown = unknown_slots(pattern, &known, &open);
                    let (cost, go) =
                        self.start(pattern, node, &labels[node], starts[node], &unknown)?;
                    if best.as_ref().is_none_or(|best| cost < best.0) {
                        best = Some((cost, node, go));
                    }
                }
                let Some((cost, node, go)) = best else { break };
                first.get_or_insert(cost);
                known[node] = true;
                // Where it starts, the nodes already have this label.
                let given = match go {
                    Go::Scan { label, .. } => label,
                    Go::Seek { label, .. } => Some(label),
                    _ => None,
                };
                let others = labels[node].iter().copied();
                let reached = vec![(node, others.filter(|l| Some(*l) != given).collect())];
                moves.push(Move {
                    go,
                    estimate: Some(cost),
                    reached,
                    tests: Vec::new(),
                    is_sought: false,
                });
            } else {
                break;
            }
        }
        let last_tests = place_tests(pattern, &mut moves);
        for step in &mut moves {
            if let Go::Seek { conditions, .. } = &step.go {
                step.is_sought = step.tests.iter().all(|test| {
                    comparisons(&pattern.tests[*test].0).len() == 1
                        && conditions.iter().any(|condition| condition.test == *test)
                });
            }
        }
        let has_no_path = pattern.paths.iter().all(|path| path.slot.is_none());
        let ends_there = last_tests.is_empty()
            && has_no_path
            && moves
                .last()
                .is_some_and(|step| step.reached.iter().all(|r| r.1.is_empty()));
        let follows = if last_tests.is_empty() && has_no_path {
            find_follows(pattern, &moves)
        } else {
            Vec::new()
        };
        Ok(Some(Route {
            moves,
            last_tests,
            follows,
            ends_there,
            starts: first.unwrap_or(1),
            tail: OnceLock::new(),
        }))
    }

    /// The best way to find a node on its own, and about how many nodes that gives.
    /// `scan` is the number of nodes with its rarest label, and that label.
    fn start(
        &self,
        pattern: &Pattern,
        node: usize,
        labels: &[u32],
        scan: (u64, Option<u32>),
        unknown: &[usize],
    ) -> Result<(u64, Go)> {
        let (count, label) = scan;
        let mut best = (count, Go::Scan { node, label });
        if self.graph.indexes.is_empty() {
            return Ok(best);
        }
        let slot = pattern.nodes[node].slot;
        for index in &self.graph.indexes {
            if !labels.contains(&index.label) {
                continue;
            }
            let name = self.graph.name(index.property)?;
            let mut range = Vec::new();
            for condition in conditions(pattern, slot, &name, unknown) {
                let matches = if index.unique { 1 } else { USUAL_MATCHES };
                let cost = match condition.operator {
                    Operator::Equal => matches,
                    Operator::In => matches.saturating_mul(self.list_len(pattern, condition)),
                    _ => {
                        range.push(condition);
                        continue;
                    }
                };
                if cost < best.0 {
                    best = (cost, seek(node, index, vec![condition]));
                }
            }
            let cost = self.graph.label_count(index.label)? / USUAL_RANGE;
            if !range.is_empty() && cost < best.0 {
                best = (cost, seek(node, index, range));
            }
        }
        Ok(best)
    }

    /// About how many values an `IN` looks for.
    fn list_len(&self, pattern: &Pattern, condition: Condition) -> u64 {
        let len = match value_of(pattern, condition) {
            Some(Expr::List(items)) => items.len(),
            Some(Expr::Parameter(name)) => match self.parameters.get(name) {
                Some(Value::List(items)) => items.len(),
                _ => 1,
            },
            _ => return USUAL_MATCHES,
        };
        len as u64
    }

    /// The keys to read for the conditions of a [`Go::Seek`], or `None` if the index is
    /// of no use for these values. Also tells whether exactly the nodes with these keys fit.
    fn key_ranges(
        &self,
        pattern: &Pattern,
        conditions: &[Condition],
        row: &mut Row,
    ) -> Option<(Vec<KeyRange>, bool)> {
        let mut range: Option<KeyRange> = None;
        let mut is_exact = true;
        for condition in conditions {
            // Without an index an error counts only if there are nodes to test.
            let value = self.eval(value_of(pattern, *condition)?, row).ok()?;
            is_exact &= has_exact_key(&value);
            let next = match (condition.operator, &value) {
                (_, Value::Null) => None,
                (Operator::Equal, value) => index_key(value).map(|key| (key.clone(), (key, true))),
                (Operator::In, Value::List(items)) => {
                    let keys: BTreeSet<_> = items.iter().filter_map(index_key).collect();
                    let is_exact = items.iter().all(|i| i.is_null() || has_exact_key(i));
                    let ranges = keys.into_iter().map(|key| (key.clone(), (key, true)));
                    return Some((ranges.collect(), is_exact));
                }
                (Operator::StartsWith, Value::String(prefix)) => Some(keys_with_prefix(prefix)),
                // It is null for anything but a text.
                (Operator::StartsWith, _) => None,
                (Operator::In, _) | (_, Value::List(_)) => return None,
                (Operator::Less, value) => keys_up_to(value, false),
                (Operator::LessOrEqual, value) => keys_up_to(value, true),
                (operator, value) => keys_from(value, operator == Operator::GreaterOrEqual),
            };
            let Some((first, last)) = next else {
                return Some((Vec::new(), true));
            };
            range = Some(match range {
                None => (first, last),
                Some(old) => (old.0.max(first), old.1.min(last)),
            });
        }
        let ranges = range.into_iter();
        let ranges = ranges.filter(|(first, (last, includes_last))| {
            first < last || (first == last && *includes_last)
        });
        Some((ranges.collect(), is_exact))
    }
}

/// Whether the row has what the pattern takes from it. Without that, nothing can fit.
fn has_all_bound(pattern: &Pattern, row: &Row) -> Result<bool> {
    let nodes = pattern.nodes.iter().filter(|n| n.bound);
    for (slot, is_node) in nodes.map(|n| (n.slot, true)).chain(
        pattern
            .relationships
            .iter()
            .filter(|r| r.bound)
            .map(|r| (r.slot, false)),
    ) {
        match &*row[slot] {
            // An OPTIONAL MATCH left it empty.
            Value::Null => return Ok(false),
            Value::Node(_) if is_node => {}
            Value::Relationship(_) | Value::List(_) if !is_node => {}
            other => return Err(wrong_type("a node or a relationship", other)),
        }
    }
    Ok(true)
}

fn seek(node: usize, index: &Index, conditions: Vec<Condition>) -> Go {
    Go::Seek {
        node,
        label: index.label,
        property: index.property,
        conditions,
    }
}

/// The comparisons that all have to be true for a test to be true.
fn comparisons(test: &Expr) -> Vec<(Operator, &Expr, &Expr)> {
    match test {
        Expr::Binary(operator, a, b) => vec![(*operator, a, b)],
        Expr::Comparisons(first, rest) => {
            let left = std::iter::once(&**first).chain(rest.iter().map(|(_, right)| right));
            left.zip(rest)
                .map(|(left, (operator, right))| (*operator, left, right))
                .collect()
        }
        _ => Vec::new(),
    }
}

/// The comparisons of a property for which an index can be of use.
fn conditions(pattern: &Pattern, slot: usize, name: &str, unknown: &[usize]) -> Vec<Condition> {
    let is_property = |expr: &Expr| {
        matches!(expr, Expr::Property(owner, n)
            if n == name && matches!(**owner, Expr::Slot(s) if s == slot))
    };
    let mut found = Vec::new();
    for (test, (expr, _)) in pattern.tests.iter().enumerate() {
        for (part, (operator, a, b)) in comparisons(expr).into_iter().enumerate() {
            let turned = match operator {
                Operator::Equal => Some(Operator::Equal),
                Operator::Less => Some(Operator::Greater),
                Operator::LessOrEqual => Some(Operator::GreaterOrEqual),
                Operator::Greater => Some(Operator::Less),
                Operator::GreaterOrEqual => Some(Operator::LessOrEqual),
                Operator::In | Operator::StartsWith => None,
                _ => continue,
            };
            let (operator, value_first) = if is_property(a) && is_known(b, unknown) {
                (operator, false)
            } else if let Some(turned) = turned
                && is_property(b)
                && is_known(a, unknown)
            {
                (turned, true)
            } else {
                continue;
            };
            found.push(Condition {
                test,
                part,
                operator,
                value_first,
            });
        }
    }
    found
}

/// The side of a condition that is not the property.
fn value_of(pattern: &Pattern, condition: Condition) -> Option<&Expr> {
    let (_, a, b) = *comparisons(&pattern.tests[condition.test].0).get(condition.part)?;
    Some(if condition.value_first { a } else { b })
}

/// The slots of a pattern that have no value yet.
fn unknown_slots(pattern: &Pattern, known: &[bool], open: &[usize]) -> Vec<usize> {
    let nodes = pattern
        .nodes
        .iter()
        .zip(known)
        .filter(|(_, known)| !**known);
    let relationships = open.iter().map(|r| &pattern.relationships[*r]);
    nodes
        .map(|(node, _)| node.slot)
        .chain(relationships.filter(|r| !r.bound).map(|r| r.slot))
        .chain(pattern.paths.iter().filter_map(|path| path.slot))
        .collect()
}

/// Whether a value can be computed without the slots in `unknown`. Says no to the kinds
/// of expression that nobody looks up.
pub(crate) fn is_known(value: &Expr, unknown: &[usize]) -> bool {
    match value {
        Expr::Constant(_) | Expr::Parameter(_) => true,
        Expr::Slot(slot) => !unknown.contains(slot),
        Expr::Property(of, _) | Expr::Negate(of) => is_known(of, unknown),
        Expr::Index(a, b) | Expr::Binary(_, a, b) => is_known(a, unknown) && is_known(b, unknown),
        // The test computes the value again, so it has to stay the same.
        Expr::Call(function, _) if function.varies() => false,
        Expr::List(items) | Expr::Call(_, items) => items.iter().all(|i| is_known(i, unknown)),
        _ => false,
    }
}

/// Gives each test to the first move after which it can be answered. Returns the
/// tests that have to wait for a path.
fn place_tests(pattern: &Pattern, moves: &mut [Move]) -> Vec<usize> {
    let mut missing: Vec<usize> = pattern
        .nodes
        .iter()
        .filter(|n| !n.bound)
        .map(|n| n.slot)
        .chain(
            pattern
                .relationships
                .iter()
                .filter(|r| !r.bound)
                .map(|r| r.slot),
        )
        .chain(pattern.paths.iter().filter_map(|p| p.slot))
        .collect();
    let mut waiting: Vec<usize> = (0..pattern.tests.len()).collect();
    for step in moves {
        for (node, _) in &step.reached {
            missing.retain(|slot| *slot != pattern.nodes[*node].slot);
        }
        if let Go::Expand { relationship, .. } | Go::Ends { relationship, .. } = step.go {
            missing.retain(|slot| *slot != pattern.relationships[relationship].slot);
        }
        waiting.retain(|test| {
            let ready = pattern.tests[*test]
                .1
                .iter()
                .all(|slot| !missing.contains(slot));
            if ready {
                step.tests.push(*test);
            }
            !ready
        });
    }
    waiting
}

/// The last moves of a route, as far as it is enough to count them.
fn find_follows(pattern: &Pattern, moves: &[Move]) -> Vec<Follow> {
    let follows = moves.iter().rev().map_while(|step| {
        let Go::Expand {
            relationship,
            backwards,
            types,
            closes,
        } = &step.go
        else {
            return None;
        };
        let relationship = &pattern.relationships[*relationship];
        let kind = match types.as_deref() {
            None => None,
            Some([kind]) => Some(*kind),
            Some(_) => return None,
        };
        if relationship.bound || relationship.length.is_some() || !step.tests.is_empty() {
            return None;
        }
        let (from, to, direction) = if *backwards {
            let direction = relationship.direction.reversed();
            (relationship.to, relationship.from, direction)
        } else {
            (relationship.from, relationship.to, relationship.direction)
        };
        Some(Follow {
            from,
            to,
            direction,
            kind,
            closes: *closes,
            labels: step.reached.iter().flat_map(|r| r.1.clone()).collect(),
        })
    });
    let mut follows: Vec<Follow> = follows.collect();
    follows.reverse();
    follows
}

/// The slots that these moves fill.
fn found_slots(pattern: &Pattern, moves: &[Move]) -> Vec<usize> {
    let mut slots = Vec::new();
    for step in moves {
        slots.extend(
            step.reached
                .iter()
                .map(|(node, _)| pattern.nodes[*node].slot),
        );
        if let Go::Expand { relationship, .. } | Go::Ends { relationship, .. } = step.go {
            slots.push(pattern.relationships[relationship].slot);
        }
    }
    slots
}

/// The longest run of last moves that a group needs no rows from.
fn find_tail(
    pattern: &Pattern,
    route: &Route,
    keys: &[Expr],
    aggregates: &[Aggregate],
) -> Option<Tail> {
    let last = route.follows.last()?;
    let start = route.moves.len() - route.follows.len();
    (0..route.follows.len()).find_map(|first| {
        let slots = found_slots(pattern, &route.moves[start + first..]);
        if reads_only_known(keys, aggregates, &slots) && aggregates.iter().all(is_count) {
            return Some(Tail {
                first,
                slots,
                end: None,
            });
        }
        let end = pattern.nodes[last.to].slot;
        let unknown: Vec<usize> = slots.iter().copied().filter(|slot| *slot != end).collect();
        let is_enough = !last.closes && reads_only_known(keys, aggregates, &unknown);
        is_enough.then_some(Tail {
            first,
            slots,
            end: Some(end),
        })
    })
}

/// Whether an aggregate is the number of rows with a value.
pub(crate) fn is_count(aggregate: &Aggregate) -> bool {
    aggregate.kind == AggregateKind::Count && !aggregate.distinct
}

/// Whether the graph has stored all that these keys and aggregates ask for: how many nodes
/// there are, all or with one label, or how many relationships, all or by type.
pub(crate) fn is_stored(pattern: &Pattern, keys: &[Expr], aggregates: &[Aggregate]) -> bool {
    let (is_plain, key) = match (&pattern.nodes[..], &pattern.relationships[..]) {
        ([node], []) => (node.labels.len() < 2, None),
        ([start, end], [relationship]) => (
            start.labels.is_empty()
                && end.labels.is_empty()
                && !relationship.bound
                && relationship.length.is_none()
                && relationship.direction != Direction::Both,
            Some(relationship.slot),
        ),
        _ => return false,
    };
    is_plain
        && pattern.tests.is_empty()
        && pattern.nodes.iter().all(|node| !node.bound)
        && pattern.paths.iter().all(|path| path.slot.is_none())
        && match keys {
            [] => true,
            [Expr::Call(function, arguments)] => {
                function.name == "type"
                    && matches!(&arguments[..], [Expr::Slot(slot)] if Some(*slot) == key)
            }
            _ => false,
        }
        && aggregates.iter().all(|aggregate| {
            is_count(aggregate) && matches!(aggregate.argument, None | Some(Expr::Slot(_)))
        })
}

/// Whether a group is the same, whatever is in the slots in `unknown`, as long as it is
/// not null.
fn reads_only_known(keys: &[Expr], aggregates: &[Aggregate], unknown: &[usize]) -> bool {
    keys.iter().all(|key| is_known(key, unknown))
        && aggregates.iter().all(|aggregate| {
            let mut values = aggregate.argument.iter().chain(&aggregate.extra);
            values.all(|value| {
                (is_count(aggregate) && matches!(value, Expr::Slot(_))) || is_known(value, unknown)
            })
        })
}

struct Search<'a, 't> {
    engine: &'a Engine<'t>,
    pattern: &'a Pattern,
    route: &'a Route,
    row: Row,
    /// The relationships in use: a pattern never uses one twice.
    used: Vec<u64>,
    /// The hops of each relationship pattern, from its `from` to its `to`.
    walks: Vec<Vec<Hop>>,
    /// Does the last moves, if it is enough to count what they find.
    counter: Option<Counter<'a, 't>>,
    /// Whether `found` can take many nodes at once.
    takes_nodes: bool,
    /// See [`Engine::tally`].
    tally: Option<Vec<u64>>,
    found: &'a mut dyn FnMut(&mut Row, Found<'_>) -> Result<bool>,
}

impl<'a, 't> Search<'a, 't> {
    /// Does the move `at` and all that follow. Returns false to stop the search.
    fn go(&mut self, at: usize) -> Result<bool> {
        let route = self.route;
        let Some(step) = route.moves.get(at) else {
            return self.finish();
        };
        if let Some(counter) = &self.counter
            && at + counter.len() == route.moves.len()
        {
            return self.count(at);
        }
        match &step.go {
            Go::Stay => self.arrive(at, false),
            Go::Scan { node, label } => self.visit_all(at, *node, *label),
            Go::Seek {
                node,
                label,
                property,
                conditions,
            } => {
                let engine = self.engine;
                let ranges = engine.key_ranges(self.pattern, conditions, &mut self.row);
                let Some((ranges, is_exact)) = ranges else {
                    return self.visit_all(at, *node, Some(*label));
                };
                let is_tested = is_exact && step.is_sought;
                let mut ids = engine.graph.seek(*label, *property, ranges)?;
                if !self.takes_nodes_at(at, is_tested) {
                    return self.visit(at, *node, ids, is_tested);
                }
                loop {
                    let nodes = ids.by_ref().take(MOST_NODES).collect::<Result<Vec<_>>>()?;
                    engine.graph.watch.tick()?;
                    if nodes.is_empty() {
                        return Ok(true);
                    }
                    self.count_found(nodes.len() as u64);
                    if !(self.found)(
                        &mut self.row,
                        Found::Nodes(self.pattern.nodes[*node].slot, &nodes),
                    )? {
                        return Ok(false);
                    }
                }
            }
            Go::Expand {
                relationship,
                backwards,
                types,
                closes,
            } => {
                let pattern = &self.pattern.relationships[*relationship];
                let (from, direction) = if *backwards {
                    (pattern.to, pattern.direction.reversed())
                } else {
                    (pattern.from, pattern.direction)
                };
                let from = self.node(from);
                let expand = Expand {
                    at,
                    relationship: *relationship,
                    backwards: *backwards,
                    closes: *closes,
                    direction,
                    types: types.as_deref(),
                };
                match pattern.length {
                    None => self.expand_once(&expand, from),
                    Some((least, most)) => self.expand_far(&expand, from, least, most),
                }
            }
            Go::Ends {
                relationship,
                types,
            } => self.go_to_ends(at, *relationship, types.as_deref()),
        }
    }

    /// Goes on with each of these nodes. `is_tested` tells whether they are known to pass
    /// the tests of this move.
    fn visit(
        &mut self,
        at: usize,
        node: usize,
        ids: impl Iterator<Item = Result<u64>>,
        is_tested: bool,
    ) -> Result<bool> {
        let slot = self.pattern.nodes[node].slot;
        for id in ids {
            put_node(&mut self.row[slot], id?);
            if !self.arrive(at, is_tested)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn visit_all(&mut self, at: usize, node: usize, label: Option<u32>) -> Result<bool> {
        let engine = self.engine;
        let takes_nodes = self.takes_nodes_at(at, false);
        let slot = self.pattern.nodes[node].slot;
        engine.graph.batches(label, &mut |ids| {
            if takes_nodes {
                engine.graph.watch.tick()?;
                self.count_found(ids.len() as u64);
                (self.found)(&mut self.row, Found::Nodes(slot, ids))
            } else {
                self.visit(at, node, ids.iter().copied().map(Ok), false)
            }
        })
    }

    /// Counts rows that the last move finds without arriving.
    fn count_found(&mut self, rows: u64) {
        if let Some([.., last, end]) = self.tally.as_deref_mut() {
            *last += rows;
            *end += rows;
        }
    }

    /// Whether the nodes that this move finds can go to a group without a row for each.
    fn takes_nodes_at(&self, at: usize, is_tested: bool) -> bool {
        self.takes_nodes
            && self.route.ends_there
            && at + 1 == self.route.moves.len()
            && (is_tested || self.route.moves[at].tests.is_empty())
    }

    /// Does the moves from `at` on, which are those of the counter.
    fn count(&mut self, at: usize) -> Result<bool> {
        let Some(counter) = &mut self.counter else {
            return Ok(true);
        };
        for (node, id) in self.pattern.nodes.iter().zip(&mut counter.nodes) {
            if let Value::Node(node) = &*self.row[node.slot] {
                *id = node.id;
            }
        }
        counter.used.clear();
        for step in &self.route.moves[..at] {
            if let Go::Expand { relationship, .. } | Go::Ends { relationship, .. } = step.go {
                counter.used.extend(&self.walks[relationship]);
            }
        }
        let (row, found) = (&mut self.row, &mut self.found);
        let mut total = 0;
        let times = counter.run(&mut |slot, nodes| {
            total += nodes.len() as u64;
            // A group never has enough.
            found(row, Found::Nodes(slot, nodes)).map(|_| ())
        })?;
        self.count_found(total + times);
        match times {
            0 => Ok(true),
            times => (self.found)(&mut self.row, Found::Times(times)),
        }
    }

    fn node(&self, node: usize) -> u64 {
        match &*self.row[self.pattern.nodes[node].slot] {
            Value::Node(node) => node.id,
            // Every node is in the row before a move starts from it.
            _ => u64::MAX,
        }
    }

    /// Tests what the move reached, then goes on.
    fn arrive(&mut self, at: usize, is_tested: bool) -> Result<bool> {
        self.engine.graph.watch.tick()?;
        let step = &self.route.moves[at];
        for (node, labels) in &step.reached {
            let id = self.node(*node);
            for label in labels {
                if !self.engine.graph.has_label(id, *label)? {
                    return Ok(true);
                }
            }
        }
        if is_tested || self.passes(&step.tests)? {
            if let Some(tally) = &mut self.tally {
                tally[at] += 1;
            }
            self.go(at + 1)
        } else {
            Ok(true)
        }
    }

    fn passes(&mut self, tests: &[usize]) -> Result<bool> {
        for test in tests {
            let (test, _) = &self.pattern.tests[*test];
            if self.engine.truth(test, &mut self.row)? != Some(true) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn finish(&mut self) -> Result<bool> {
        for path in &self.pattern.paths {
            let Some(slot) = path.slot else { continue };
            let mut at = self.node(path.first);
            let mut value = Path {
                nodes: vec![Node {
                    id: at,
                    ..Node::default()
                }],
                ..Path::default()
            };
            for relationship in &path.relationships {
                for hop in &self.walks[*relationship] {
                    at = if hop.start == at { hop.end } else { hop.start };
                    value.relationships.push(to_relationship(hop));
                    value.nodes.push(Node {
                        id: at,
                        ..Node::default()
                    });
                }
            }
            self.row[slot] = Value::Path(Box::new(value)).into();
        }
        if self.passes(&self.route.last_tests)? {
            if let Some([.., end]) = self.tally.as_deref_mut() {
                *end += 1;
            }
            (self.found)(&mut self.row, Found::Row)
        } else {
            Ok(true)
        }
    }

    fn expand_once(&mut self, expand: &Expand<'_>, from: u64) -> Result<bool> {
        let slot = self.pattern.relationships[expand.relationship].slot;
        let bound = match &*self.row[slot] {
            Value::Relationship(r) if self.pattern.relationships[expand.relationship].bound => {
                Some(r.id)
            }
            _ => None,
        };
        let wanted = expand.closes.then(|| self.node(self.end(expand)));
        let graph = &self.engine.graph;
        let hops = graph.hops_of(from, expand.direction, expand.types)?;
        for at in 0..hops.len() {
            let hop = &graph.hop(&hops, at);
            if wanted.is_some_and(|to| to != hop.to)
                || self.used.contains(&hop.relationship)
                || bound.is_some_and(|id| id != hop.relationship)
            {
                continue;
            }
            self.used.push(hop.relationship);
            self.walks[expand.relationship].clear();
            self.walks[expand.relationship].push(*hop);
            put_relationship(&mut self.row[slot], hop);
            let go_on = self.land(expand, hop.to)?;
            self.used.pop();
            if !go_on {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Tries every walk with `least` to `most` relationships. It keeps its own stack,
    /// so a long walk cannot overflow that of the thread.
    fn expand_far(
        &mut self,
        expand: &Expand<'_>,
        from: u64,
        least: u64,
        most: Option<u64>,
    ) -> Result<bool> {
        let pattern = &self.pattern.relationships[expand.relationship];
        let wanted = match &pattern.properties {
            Some(properties) => Some(self.engine.eval(properties, &mut self.row)?),
            None => None,
        };
        let bound = pattern.bound.then(|| self.row[pattern.slot].clone());
        let old = self.used.len();
        let mut walk: Vec<Hop> = Vec::new();
        let mut levels = Vec::new();
        if least == 0 && !self.land_far(expand, &walk, from, bound.as_deref())? {
            return Ok(false);
        }
        if most != Some(0) {
            levels.push(self.each_hop(expand, from)?);
        }
        while let Some(level) = levels.last_mut() {
            let Some(hop) = level.next() else {
                levels.pop();
                walk.pop();
                self.used.truncate(old + walk.len());
                continue;
            };
            if self.used.contains(&hop.relationship)
                || !self.has_properties(&hop, wanted.as_ref())?
            {
                continue;
            }
            walk.push(hop);
            self.used.push(hop.relationship);
            let length = walk.len() as u64;
            if length >= least && !self.land_far(expand, &walk, hop.to, bound.as_deref())? {
                self.used.truncate(old);
                return Ok(false);
            }
            if most.is_none_or(|most| length < most) {
                levels.push(self.each_hop(expand, hop.to)?);
            } else {
                walk.pop();
                self.used.pop();
            }
        }
        Ok(true)
    }

    fn each_hop(
        &self,
        expand: &Expand<'_>,
        from: u64,
    ) -> Result<impl Iterator<Item = Hop> + use<'a, 't>> {
        let graph: &'a Graph<'t> = &self.engine.graph;
        graph.watch.tick()?;
        let hops = graph.hops_of(from, expand.direction, expand.types)?;
        Ok((0..hops.len()).map(move |at| graph.hop(&hops, at)))
    }

    fn has_properties(&self, hop: &Hop, wanted: Option<&Value>) -> Result<bool> {
        let Some(Value::Map(wanted)) = wanted else {
            return Ok(true);
        };
        let relationship = Value::Relationship(Box::new(to_relationship(hop)));
        for (name, value) in wanted {
            if self.engine.property(&relationship, name)?.equals(value) != Some(true) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn land_far(
        &mut self,
        expand: &Expand<'_>,
        walk: &[Hop],
        to: u64,
        bound: Option<&Value>,
    ) -> Result<bool> {
        let mut walk = walk.to_vec();
        if expand.backwards {
            walk.reverse();
        }
        let hops = walk
            .iter()
            .map(|hop| Value::Relationship(Box::new(to_relationship(hop))));
        let list = Value::List(hops.collect());
        if bound.is_some_and(|bound| bound.equals(&list) != Some(true)) {
            return Ok(true);
        }
        self.row[self.pattern.relationships[expand.relationship].slot] = list.into();
        self.walks[expand.relationship] = walk;
        self.land(expand, to)
    }

    /// Puts the node at the end of a move into the row, or compares it with the row.
    fn land(&mut self, expand: &Expand<'_>, to: u64) -> Result<bool> {
        let end = self.end(expand);
        if expand.closes {
            if self.node(end) != to {
                return Ok(true);
            }
        } else {
            put_node(&mut self.row[self.pattern.nodes[end].slot], to);
        }
        self.arrive(expand.at, false)
    }

    /// The node that a move leads to.
    fn end(&self, expand: &Expand<'_>) -> usize {
        let pattern = &self.pattern.relationships[expand.relationship];
        if expand.backwards {
            pattern.from
        } else {
            pattern.to
        }
    }

    fn go_to_ends(
        &mut self,
        at: usize,
        relationship: usize,
        types: Option<&[u32]>,
    ) -> Result<bool> {
        let pattern = &self.pattern.relationships[relationship];
        let Value::Relationship(bound) = &*self.row[pattern.slot] else {
            return Ok(true);
        };
        let Relationship { id, start, end, .. } = **bound;
        let Some(record) = self.engine.graph.relationship(id)? else {
            return Ok(true);
        };
        if self.used.contains(&id) || types.is_some_and(|types| !types.contains(&record.kind)) {
            return Ok(true);
        }
        let (forwards, backwards) = ((start, end), (end, start));
        let ends = match pattern.direction {
            Direction::Outgoing => vec![forwards],
            Direction::Incoming => vec![backwards],
            Direction::Both if start == end => vec![forwards],
            Direction::Both => vec![forwards, backwards],
        };
        for (from, to) in ends {
            if pattern.from == pattern.to && from != to {
                continue;
            }
            self.row[self.pattern.nodes[pattern.from].slot] = Value::node(from).into();
            self.row[self.pattern.nodes[pattern.to].slot] = Value::node(to).into();
            self.walks[relationship] = vec![Hop {
                relationship: id,
                start,
                end,
                to,
            }];
            self.used.push(id);
            let go_on = self.arrive(at, false)?;
            self.used.pop();
            if !go_on {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// One move along a relationship pattern.
struct Expand<'a> {
    at: usize,
    relationship: usize,
    backwards: bool,
    closes: bool,
    direction: Direction,
    types: Option<&'a [u32]>,
}

/// Uses the memory of the node that was there before, as this runs for every step.
fn put_node(slot: &mut Slot, id: u64) {
    match slot {
        Slot::Own(Value::Node(node)) => node.id = id,
        slot => *slot = Slot::Own(Value::node(id)),
    }
}

/// Like [`put_node`].
fn put_relationship(slot: &mut Slot, hop: &Hop) {
    match slot {
        Slot::Own(Value::Relationship(old)) => **old = to_relationship(hop),
        slot => *slot = Slot::Own(Value::Relationship(Box::new(to_relationship(hop)))),
    }
}

fn to_relationship(hop: &Hop) -> Relationship {
    let Hop {
        relationship: id,
        start,
        end,
        ..
    } = *hop;
    Relationship {
        id,
        start,
        end,
        ..Relationship::default()
    }
}
