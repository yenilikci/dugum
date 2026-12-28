//! Finds the places in the graph where a pattern fits.

use std::rc::Rc;

use crate::engine::{Engine, Row};
use crate::error::Result;
use crate::eval::wrong_type;
use crate::plan::{Pattern, RelationshipPattern};
use crate::store::{Direction, Hop};
use crate::value::{Node, Path, Relationship, Value};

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
            } else if let Some(node) = (0..known.len())
                .filter(|node| !known[*node])
                .min_by_key(|node| starts[*node].0)
            {
                known[node] = true;
                let reached = vec![(node, labels[node].clone())];
                let go = Go::Scan {
                    node,
                    label: starts[node].1,
                };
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
                let slot = self.pattern.nodes[*node].slot;
                for id in self.engine.graph.scan(*label)? {
                    self.row[slot] = Value::node(id?);
                    if !self.arrive(at)? {
                        return Ok(false);
                    }
                }
                Ok(true)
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
            (self.found)(self.row.clone())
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
        for hop in self
            .engine
            .graph
            .hops(from, expand.direction, expand.types)?
        {
            if self.used.contains(&hop.relationship)
                || bound.is_some_and(|id| id != hop.relationship)
            {
                continue;
            }
            self.used.push(hop.relationship);
            self.walks[expand.relationship] = vec![hop];
            self.row[slot] = Value::Relationship(Box::new(to_relationship(&hop)));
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
            levels.push(
                self.engine
                    .graph
                    .hops(from, expand.direction, expand.types)?
                    .into_iter(),
            );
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
                let hops = self
                    .engine
                    .graph
                    .hops(hop.to, expand.direction, expand.types)?;
                levels.push(hops.into_iter());
            } else {
                walk.pop();
                self.used.pop();
            }
        }
        Ok(true)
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
        let pattern = &self.pattern.relationships[expand.relationship];
        let end = if expand.backwards {
            pattern.from
        } else {
            pattern.to
        };
        if expand.closes {
            if self.node(end) != to {
                return Ok(true);
            }
        } else {
            self.row[self.pattern.nodes[end].slot] = Value::node(to);
        }
        self.arrive(expand.at)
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
