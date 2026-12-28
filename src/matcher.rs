//! Finds the places in the graph where a pattern fits.

use std::collections::BTreeSet;
use std::rc::Rc;

use crate::ast::Operator;
use crate::codec::{KeyRange, index_key, keys_from, keys_up_to};
use crate::engine::{Engine, Row};
use crate::error::Result;
use crate::eval::wrong_type;
use crate::plan::{Expr, Pattern, RelationshipPattern};
use crate::store::{Direction, Hop, Index};
use crate::value::{Node, Path, Relationship, Value};

/// How many nodes are taken to share a value in an index that is not unique.
// shortcut: a guess, count the values of an index once routes start at the wrong end
const USUAL_MATCHES: u64 = 10;
/// Which part of the nodes is taken to be within a range: one in this many.
const USUAL_RANGE: u64 = 3;

/// The order in which the parts of a pattern are looked up.
#[derive(Debug)]
pub(crate) struct Route {
    moves: Vec<Move>,
    /// Tests that need a whole path.
    last_tests: Vec<usize>,
}

#[derive(Debug)]
struct Move {
    go: Go,
    /// Nodes that this move reaches, with the labels that they need.
    reached: Vec<(usize, Vec<u32>)>,
    /// Places in [`Pattern::tests`] that can be tested after this move.
    tests: Vec<usize>,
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
    /// Calls `found` with each row that fits, until it returns false.
    /// Returns false if it was stopped that way.
    pub(crate) fn matches(
        &self,
        pattern: &Pattern,
        mut row: Row,
        found: &mut dyn FnMut(Row) -> Result<bool>,
    ) -> Result<bool> {
        let nodes = pattern.nodes.iter().filter(|n| n.bound);
        for (slot, is_node) in nodes.map(|n| (n.slot, true)).chain(
            pattern
                .relationships
                .iter()
                .filter(|r| r.bound)
                .map(|r| (r.slot, false)),
        ) {
            match &row[slot] {
                // An OPTIONAL MATCH left it empty.
                Value::Null => return Ok(true),
                Value::Node(_) if is_node => {}
                Value::Relationship(_) | Value::List(_) if !is_node => {}
                other => return Err(wrong_type("a node or a relationship", other)),
            }
        }
        let Some(route) = self.route(pattern)? else {
            return Ok(true);
        };
        row.resize(pattern.width, Value::Null);
        let walks = vec![Vec::new(); pattern.relationships.len()];
        Search {
            engine: self,
            pattern,
            route: &route,
            row,
            used: Vec::new(),
            walks,
            found,
        }
        .go(0)
    }

    /// The route for a pattern, or `None` if the graph has none of its labels.
    fn route(&self, pattern: &Pattern) -> Result<Option<Rc<Route>>> {
        // The plan does not move while it runs, so the address identifies the pattern.
        let key = std::ptr::from_ref(pattern).addr();
        if let Some(route) = self.routes.borrow().get(&key) {
            return Ok(route.clone());
        }
        let route = self.find_route(pattern)?.map(Rc::new);
        self.routes.borrow_mut().insert(key, route.clone());
        Ok(route)
    }

    /// Starts where the fewest nodes are, and follows relationships from there.
    #[allow(
        clippy::too_many_lines,
        reason = "the steps of a search belong together"
    )]
    fn find_route(&self, pattern: &Pattern) -> Result<Option<Route>> {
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

        let mut known: Vec<bool> = pattern.nodes.iter().map(|n| n.bound).collect();
        let mut open: Vec<usize> = (0..pattern.relationships.len()).collect();
        let mut moves = Vec::new();
        let bound = (0..known.len()).filter(|node| known[*node]);
        let reached: Vec<_> = bound.map(|node| (node, labels[node].clone())).collect();
        moves.push(Move {
            go: Go::Stay,
            reached,
            tests: Vec::new(),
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
                    reached,
                    tests: Vec::new(),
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
                let Some((_, node, go)) = best else { break };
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
                    reached,
                    tests: Vec::new(),
                });
            } else {
                break;
            }
        }
        let last_tests = place_tests(pattern, &mut moves);
        Ok(Some(Route { moves, last_tests }))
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
    /// of no use for these values.
    fn key_ranges(
        &self,
        pattern: &Pattern,
        conditions: &[Condition],
        row: &mut Row,
    ) -> Option<Vec<KeyRange>> {
        let mut range: Option<KeyRange> = None;
        for condition in conditions {
            // Without an index an error counts only if there are nodes to test.
            let value = self.eval(value_of(pattern, *condition)?, row).ok()?;
            let next = match (condition.operator, &value) {
                (_, Value::Null) => None,
                (Operator::Equal, value) => index_key(value).map(|key| (key.clone(), key)),
                (Operator::In, Value::List(items)) => {
                    let keys: BTreeSet<_> = items.iter().filter_map(index_key).collect();
                    return Some(keys.into_iter().map(|key| (key.clone(), key)).collect());
                }
                (Operator::In, _) | (_, Value::List(_)) => return None,
                (Operator::Less | Operator::LessOrEqual, value) => keys_up_to(value),
                (_, value) => keys_from(value),
            };
            let Some((first, last)) = next else {
                return Some(Vec::new());
            };
            range = Some(match range {
                None => (first, last),
                Some(old) => (old.0.max(first), old.1.min(last)),
            });
        }
        Some(range.into_iter().filter(|(a, b)| a <= b).collect())
    }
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
                Operator::In => None,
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
fn is_known(value: &Expr, unknown: &[usize]) -> bool {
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

struct Search<'a, 't> {
    engine: &'a Engine<'t>,
    pattern: &'a Pattern,
    route: &'a Route,
    row: Row,
    /// The relationships in use: a pattern never uses one twice.
    used: Vec<u64>,
    /// The hops of each relationship pattern, from its `from` to its `to`.
    walks: Vec<Vec<Hop>>,
    found: &'a mut dyn FnMut(Row) -> Result<bool>,
}

impl Search<'_, '_> {
    /// Does the move `at` and all that follow. Returns false to stop the search.
    fn go(&mut self, at: usize) -> Result<bool> {
        let route = self.route;
        let Some(step) = route.moves.get(at) else {
            return self.finish();
        };
        match &step.go {
            Go::Stay => self.arrive(at),
            Go::Scan { node, label } => {
                let engine = self.engine;
                self.visit(at, *node, engine.graph.scan(*label)?)
            }
            Go::Seek {
                node,
                label,
                property,
                conditions,
            } => {
                let engine = self.engine;
                let ids = match engine.key_ranges(self.pattern, conditions, &mut self.row) {
                    Some(ranges) => engine.graph.seek(*label, *property, ranges),
                    None => engine.graph.scan(Some(*label))?,
                };
                self.visit(at, *node, ids)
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

    fn visit(
        &mut self,
        at: usize,
        node: usize,
        ids: impl Iterator<Item = Result<u64>>,
    ) -> Result<bool> {
        let slot = self.pattern.nodes[node].slot;
        for id in ids {
            put_node(&mut self.row[slot], id?);
            if !self.arrive(at)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn node(&self, node: usize) -> u64 {
        match &self.row[self.pattern.nodes[node].slot] {
            Value::Node(node) => node.id,
            // Every node is in the row before a move starts from it.
            _ => u64::MAX,
        }
    }

    /// Tests what the move reached, then goes on.
    fn arrive(&mut self, at: usize) -> Result<bool> {
        let step = &self.route.moves[at];
        for (node, labels) in &step.reached {
            let id = self.node(*node);
            for label in labels {
                if !self.engine.graph.has_label(id, *label)? {
                    return Ok(true);
                }
            }
        }
        if self.passes(&step.tests)? {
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
            self.row[slot] = Value::Path(Box::new(value));
        }
        if self.passes(&self.route.last_tests)? {
            let unnamed = &self.pattern.unnamed;
            let row = self.row.iter().enumerate().map(|(slot, value)| {
                if unnamed.contains(&slot) {
                    Value::Null
                } else {
                    value.clone()
                }
            });
            (self.found)(row.collect())
        } else {
            Ok(true)
        }
    }

    fn expand_once(&mut self, expand: &Expand<'_>, from: u64) -> Result<bool> {
        let slot = self.pattern.relationships[expand.relationship].slot;
        let bound = match &self.row[slot] {
            Value::Relationship(r) if self.pattern.relationships[expand.relationship].bound => {
                Some(r.id)
            }
            _ => None,
        };
        let wanted = expand.closes.then(|| self.node(self.end(expand)));
        let graph = &self.engine.graph;
        let hops = graph.kept_hops(from, expand.direction, expand.types)?;
        for hop in hops.iter() {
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
        if least == 0 && !self.land_far(expand, &walk, from, bound.as_ref())? {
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
            if length >= least && !self.land_far(expand, &walk, hop.to, bound.as_ref())? {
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
    ) -> Result<impl Iterator<Item = Hop> + use<>> {
        let graph = &self.engine.graph;
        let hops = graph.kept_hops(from, expand.direction, expand.types)?;
        Ok((0..hops.len()).map(move |at| hops[at]))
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
        self.row[self.pattern.relationships[expand.relationship].slot] = list;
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
        self.arrive(expand.at)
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
        let Value::Relationship(bound) = &self.row[pattern.slot] else {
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
            self.row[self.pattern.nodes[pattern.from].slot] = Value::node(from);
            self.row[self.pattern.nodes[pattern.to].slot] = Value::node(to);
            self.walks[relationship] = vec![Hop {
                relationship: id,
                start,
                end,
                to,
            }];
            self.used.push(id);
            let go_on = self.arrive(at)?;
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
fn put_node(value: &mut Value, id: u64) {
    match value {
        Value::Node(node) => node.id = id,
        value => *value = Value::node(id),
    }
}

/// Like [`put_node`].
fn put_relationship(value: &mut Value, hop: &Hop) {
    match value {
        Value::Relationship(old) => **old = to_relationship(hop),
        value => *value = Value::Relationship(Box::new(to_relationship(hop))),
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
