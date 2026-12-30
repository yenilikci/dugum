//! Counts what the last moves of a search find, without making a row for each.

use std::sync::Arc;

use crate::dense::{Hop, has_bit};
use crate::error::Result;
use crate::store::{Direction, Graph, Hops, Side};

/// How many last nodes are handed over at a time, or a few more.
const MOST_ENDS: usize = 1024;

/// How many hops are compared one by one before the ends of circles are marked. A search
/// that starts at one node may need fewer than the marked node has.
const COMPARED: usize = 64;
/// Graphs with an id from here on get no marks, which limits the memory for them.
const MOST_MARKS: u64 = 32 << 20;

/// A move along one relationship from a node that is known.
#[derive(Debug)]
pub(crate) struct Follow {
    /// Places in the nodes of the pattern.
    pub(crate) from: usize,
    pub(crate) to: usize,
    /// As seen from `from`.
    pub(crate) direction: Direction,
    pub(crate) kind: Option<u32>,
    /// Whether `to` is known as well.
    pub(crate) closes: bool,
    /// The labels that `to` still needs.
    pub(crate) labels: Vec<u32>,
}

struct Step<'a> {
    follow: &'a Follow,
    side: Side,
    /// With the nodes that have the label, once the graph keeps them.
    labels: Vec<(u32, Option<Arc<[u64]>>)>,
}

/// Counts the ways to do all steps, one after another.
pub(crate) struct Counter<'a, 't> {
    graph: &'a Graph<'t>,
    steps: Vec<Step<'a>>,
    /// The ids of the nodes of the pattern, as far as they are known.
    pub(crate) nodes: Vec<u64>,
    /// The relationships in use.
    pub(crate) used: Vec<Hop>,
    circle: Option<Circle>,
    /// The slot of the last node, if the nodes themselves are needed.
    end: Option<usize>,
    /// The last nodes that were not handed over yet.
    ends: Vec<u64>,
}

/// Takes last nodes, with their slot.
type Each<'a> = &'a mut dyn FnMut(usize, &[u64]) -> Result<()>;

/// The last two steps, if the second of them leads back to a node that was known before
/// both. The nodes next to that one are marked, so a hop of the first step needs one look
/// at a mark instead of a search for the way back.
struct Circle {
    /// The place of the known node in the pattern.
    node: usize,
    /// Leads from there to the nodes that the first step has to reach.
    side: Side,
    /// Whose neighbours are marked, and those.
    marked: Option<(u64, Hops)>,
    marks: Vec<bool>,
    /// Which hops lead to a mark. Kept here only for its memory.
    places: Vec<usize>,
    /// How many hops were looked at, and how many of them to set marks.
    seen: usize,
    spent: usize,
}

impl<'a, 't> Counter<'a, 't> {
    /// With the slot of the last node in `end`, it hands over these nodes and counts none.
    pub(crate) fn new(
        graph: &'a Graph<'t>,
        follows: &'a [Follow],
        nodes: usize,
        end: Option<usize>,
    ) -> Self {
        let steps = follows.iter().map(|follow| Step {
            follow,
            side: graph.side(follow.direction, follow.kind),
            labels: follow.labels.iter().map(|label| (*label, None)).collect(),
        });
        let circle = match follows {
            [.., first, last] if !first.closes && last.closes && last.from != last.to => {
                if last.from == first.to {
                    Some((last.to, last.direction.reversed()))
                } else if last.to == first.to {
                    Some((last.from, last.direction))
                } else {
                    None
                }
                .map(|(node, direction)| Circle {
                    node,
                    side: graph.side(direction, last.kind),
                    marked: None,
                    marks: Vec::new(),
                    places: Vec::new(),
                    seen: 0,
                    spent: 0,
                })
            }
            _ => None,
        };
        Self {
            graph,
            steps: steps.collect(),
            nodes: vec![u64::MAX; nodes],
            used: Vec::new(),
            circle,
            end,
            ends: Vec::new(),
        }
    }

    /// The number of ways to do all steps, or 0 if `each` took the nodes at their ends.
    pub(crate) fn run(&mut self, each: Each<'_>) -> Result<u64> {
        let found = self.count(0, each)?;
        if let Some(slot) = self.end
            && !self.ends.is_empty()
        {
            each(slot, &self.ends)?;
            self.ends.clear();
        }
        Ok(found)
    }

    /// The number of steps.
    pub(crate) fn len(&self) -> usize {
        self.steps.len()
    }

    /// The number of ways to do the steps from `at` on.
    fn count(&mut self, at: usize, each: Each<'_>) -> Result<u64> {
        self.graph.watch.tick()?;
        let is_circle = at + 2 == self.steps.len() && self.circle.is_some();
        if is_circle && self.mark()? {
            return self.count_marked(at, each);
        }
        if let Some(count) = self.count_unseen(at)? {
            return Ok(count);
        }
        let Step { follow, side, .. } = &self.steps[at];
        let hops = self.graph.kept_hops(self.nodes[follow.from], *side)?;
        if at + 1 == self.steps.len() {
            if let Some(slot) = self.end {
                self.find_ends(at, &hops)?;
                if self.ends.len() >= MOST_ENDS {
                    each(slot, &self.ends)?;
                    self.ends.clear();
                }
                return Ok(0);
            }
            return self.count_last(at, &hops);
        }
        if let Some(circle) = &mut self.circle
            && is_circle
        {
            circle.seen += hops.len();
        }
        let mut found = 0;
        for place in 0..hops.len() {
            found += self.follow(at, self.graph.hop(&hops, place), each)?;
        }
        Ok(found)
    }

    /// The same for the first step of a circle, after [`Self::mark`].
    fn count_marked(&mut self, at: usize, each: Each<'_>) -> Result<u64> {
        let Step { follow, side, .. } = &self.steps[at];
        let (node, side) = (self.nodes[follow.from], *side);
        let Some(circle) = &mut self.circle else {
            return Ok(0);
        };
        let (marks, mut places) = (&circle.marks, std::mem::take(&mut circle.places));
        places.clear();
        let is_marked = |id: u64| {
            let mark = usize::try_from(id).ok().and_then(|id| marks.get(id));
            mark.is_some_and(|mark| *mark)
        };
        self.graph.with_kept_hops(node, side, |to, _| {
            for (place, id) in to.iter().enumerate() {
                if is_marked(*id) {
                    places.push(place);
                }
            }
            circle.seen += to.len();
        })?;
        let mut found = 0;
        if !places.is_empty() {
            let hops = self.graph.kept_hops(node, side)?;
            for place in &places {
                found += self.follow(at, self.graph.hop(&hops, *place), each)?;
            }
        }
        if let Some(circle) = &mut self.circle {
            circle.places = places;
        }
        Ok(found)
    }

    /// The number of ways to do the steps from `at` on, with this hop as the first.
    fn follow(&mut self, at: usize, hop: Hop, each: Each<'_>) -> Result<u64> {
        let Follow { to, closes, .. } = *self.steps[at].follow;
        if closes {
            if self.nodes[to] != hop.to {
                return Ok(0);
            }
        } else if self.has_labels(at, hop.to)? {
            self.nodes[to] = hop.to;
        } else {
            return Ok(0);
        }
        if is_used(&self.used, hop.relationship) {
            return Ok(0);
        }
        self.used.push(hop);
        let found = self.count(at + 1, each);
        self.used.pop();
        found
    }

    /// The number of hops of the last step, if it can be told without a look at them.
    fn count_unseen(&self, at: usize) -> Result<Option<u64>> {
        let Step { follow, side, .. } = &self.steps[at];
        let label = match follow.labels[..] {
            [] => None,
            [label] => Some(label),
            _ => return Ok(None),
        };
        if at + 1 < self.steps.len() || self.end.is_some() || follow.closes {
            return Ok(None);
        }
        let node = self.nodes[follow.from];
        // One that is in use would have to be taken out.
        let is_among = |hop: &Hop| match follow.direction {
            Direction::Outgoing => hop.start == node,
            Direction::Incoming => hop.end == node,
            Direction::Both => true,
        };
        if self.used.iter().any(is_among) {
            return Ok(None);
        }
        self.graph.degree(node, *side, label)
    }

    /// Collects where these hops lead, if they can be the last one.
    fn find_ends(&mut self, at: usize, hops: &Hops) -> Result<()> {
        let node = self.nodes[self.steps[at].follow.from];
        // Most relationships in use are elsewhere.
        let is_near = |hop: &Hop| hop.start == node || hop.end == node;
        let has_used = self.used.iter().any(is_near);
        let labels = &self.steps[at].labels;
        if let ([] | [(_, Some(_))], false) = (&labels[..], has_used) {
            let bits = labels.first().and_then(|(_, bits)| bits.as_ref());
            self.graph.with_hops(hops, |to, _| match bits {
                None => self.ends.extend(to),
                Some(bits) => self.ends.extend(to.iter().filter(|id| has_bit(bits, **id))),
            });
            return Ok(());
        }
        for place in 0..hops.len() {
            let hop = self.graph.hop(hops, place);
            if !is_used(&self.used, hop.relationship) && self.has_labels(at, hop.to)? {
                self.ends.push(hop.to);
            }
        }
        Ok(())
    }

    /// How many of these hops can be the last one.
    fn count_last(&mut self, at: usize, hops: &Hops) -> Result<u64> {
        let Follow {
            from, to, closes, ..
        } = *self.steps[at].follow;
        if closes {
            let (wanted, used) = (self.nodes[to], &self.used);
            let count = self.graph.with_hops(hops, |to, relationships| {
                let hops = to.iter().zip(relationships);
                hops.filter(|(to, relationship)| **to == wanted && !is_used(used, **relationship))
                    .count()
            });
            return Ok(count as u64);
        }
        let labels = &self.steps[at].labels;
        let mut count = if labels.is_empty() {
            hops.len()
        } else if let [(_, Some(bits))] = &labels[..] {
            self.graph.with_hops(hops, |to, _| {
                to.iter().filter(|id| has_bit(bits, **id)).count()
            })
        } else {
            let mut count = 0;
            for place in 0..hops.len() {
                let to = self.graph.hop(hops, place).to;
                count += usize::from(self.has_labels(at, to)?);
            }
            count
        };
        // Most relationships in use are elsewhere, so it is quicker to take them out.
        for at_used in 0..self.used.len() {
            let Hop {
                relationship,
                start,
                end,
                ..
            } = self.used[at_used];
            let node = self.nodes[from];
            if start != node && end != node {
                continue;
            }
            let to = self.graph.with_hops(hops, |to, relationships| {
                let place = relationships.iter().position(|id| *id == relationship);
                place.map(|place| to[place])
            });
            if let Some(to) = to
                && self.has_labels(at, to)?
            {
                count -= 1;
            }
        }
        Ok(count as u64)
    }

    fn has_labels(&mut self, at: usize, node: u64) -> Result<bool> {
        for (label, bits) in &mut self.steps[at].labels {
            if bits.is_none() {
                *bits = self.graph.label_bits(*label);
            }
            let has_label = match bits {
                Some(bits) => has_bit(bits, node),
                None => self.graph.has_label(node, *label)?,
            };
            if !has_label {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Marks the ends of the first step of a circle, if enough was looked at for the marks
    /// to pay.
    fn mark(&mut self) -> Result<bool> {
        let Some(circle) = &mut self.circle else {
            return Ok(false);
        };
        let node = self.nodes[circle.node];
        let is_marked = matches!(&circle.marked, Some((marked, _)) if *marked == node);
        if !is_marked {
            if circle.seen < COMPARED + circle.spent {
                return Ok(false);
            }
            if circle.marks.is_empty() {
                let last = self.graph.last_with(None)?;
                if last >= MOST_MARKS {
                    self.circle = None;
                    return Ok(false);
                }
                circle.marks = vec![false; usize::try_from(last).unwrap_or(0) + 1];
            }
            let marks = &mut circle.marks;
            let mut set = |hops: &Hops, value| {
                self.graph.with_hops(hops, |to, _| {
                    for id in to {
                        let id = usize::try_from(*id).unwrap_or(usize::MAX);
                        if let Some(mark) = marks.get_mut(id) {
                            *mark = value;
                        }
                    }
                });
            };
            if let Some((_, hops)) = &circle.marked {
                set(hops, false);
            }
            let hops = self.graph.kept_hops(node, circle.side)?;
            set(&hops, true);
            circle.spent += hops.len();
            circle.marked = Some((node, hops));
        }
        Ok(true)
    }
}

fn is_used(used: &[Hop], relationship: u64) -> bool {
    used.iter().any(|hop| hop.relationship == relationship)
}
