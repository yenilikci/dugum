//! Shows the steps of a plan, for `EXPLAIN` and `PROFILE`.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::ptr::from_ref;
use std::sync::Arc;

use crate::engine::{Engine, Row};
use crate::error::Result;
use crate::matcher::{ByProperty, Route, is_stored};
use crate::plan::{Mode, Pattern, Plan, Step};
use crate::store::Direction;
use crate::value::{Name, Value};

/// A line of the answer.
#[derive(Debug, Default)]
pub(crate) struct Line {
    pub(crate) text: String,
    /// About how many nodes a search starts from.
    pub(crate) estimate: Option<u64>,
    /// How many rows were left after it. `None` if they were not counted one by one.
    pub(crate) rows: Option<u64>,
}

/// What `PROFILE` learns while the query runs, by the addresses of the parts of the plan.
/// `EXPLAIN` only puts the searches in it that follow the order of an index.
#[derive(Debug, Default)]
pub(crate) struct Trace {
    searches: RefCell<HashMap<usize, Traced>>,
    rows: RefCell<HashMap<usize, u64>>,
}

#[derive(Debug, Default)]
struct Traced {
    /// The last route, and the line for each of its moves.
    route: Option<Arc<Option<Route>>>,
    places: Vec<Option<usize>>,
    lines: Vec<Line>,
    /// How many rows were found.
    found: u64,
}

impl Trace {
    /// Counts rows that came out of a part of the plan.
    pub(crate) fn add<T>(&self, part: &T, rows: usize) {
        *self
            .rows
            .borrow_mut()
            .entry(from_ref(part).addr())
            .or_default() += rows as u64;
    }

    fn rows<T>(&self, part: &T) -> u64 {
        let rows = self.rows.borrow();
        rows.get(&from_ref(part).addr()).copied().unwrap_or(0)
    }
}

impl Engine<'_> {
    /// Counts the rows of one search: those after each move of the route, and at the end
    /// all that were found.
    pub(crate) fn trace_search(
        &self,
        pattern: &Pattern,
        route: &Arc<Option<Route>>,
        order: Option<&ByProperty<'_>>,
        rows: &[Option<u64>],
    ) -> Result<()> {
        let Some(trace) = &self.trace else {
            return Ok(());
        };
        let mut searches = trace.searches.borrow_mut();
        let traced = searches.entry(from_ref(pattern).addr()).or_default();
        // MERGE can find another route after it created something.
        if !traced
            .route
            .as_ref()
            .is_some_and(|old| Arc::ptr_eq(old, route))
        {
            traced.route = Some(route.clone());
            traced.places.clear();
            for line in self.describe_route(pattern, route.as_ref().as_ref(), order)? {
                let place = line.map(|line| {
                    let old = (0..traced.lines.len()).find(|at| {
                        traced.lines[*at].text == line.text && !traced.places.contains(&Some(*at))
                    });
                    old.unwrap_or_else(|| {
                        traced.lines.push(line);
                        traced.lines.len() - 1
                    })
                });
                traced.places.push(place);
            }
        }
        for (place, rows) in traced.places.iter().zip(rows) {
            if let Some(place) = place {
                let line = &mut traced.lines[*place];
                line.rows = line.rows.zip(*rows).map(|(a, b)| a + b);
            }
        }
        traced.found += rows.last().copied().flatten().unwrap_or(0);
        Ok(())
    }

    /// The steps of the plan as rows. After `PROFILE`, they have what the trace counted.
    pub(crate) fn describe(&self, plan: &Plan) -> Result<Vec<Row>> {
        let mut lines = Vec::new();
        let mut total = 0;
        for (at, steps) in plan.parts.iter().enumerate() {
            if at > 0 {
                lines.push(Line {
                    text: "UNION with:".to_owned(),
                    ..Line::default()
                });
            }
            let mut rows = 1;
            for (at, step) in steps.iter().enumerate() {
                if at == 0
                    && let [
                        Step::Match {
                            pattern,
                            optional: false,
                        },
                        Step::Group { keys, aggregates },
                        ..,
                    ] = &steps[..]
                    && is_stored(pattern, keys, aggregates)
                {
                    lines.push(Line {
                        text: format!("Look up the number of {}", all(pattern)),
                        estimate: None,
                        rows: Some(self.trace.as_ref().map_or(0, |trace| trace.rows(pattern))),
                    });
                    continue;
                }
                self.describe_step(step, &mut rows, &mut lines)?;
            }
            total += rows;
        }
        if plan.parts.len() > 1 {
            let (text, rows) = if plan.distinct {
                let rows = self.trace.as_ref().map_or(0, |trace| trace.rows(plan));
                ("Put the parts together and drop duplicate rows", rows)
            } else {
                ("Put the parts together", total)
            };
            lines.push(Line {
                text: text.to_owned(),
                estimate: None,
                rows: Some(rows),
            });
        }
        let number = |number: Option<u64>| {
            number.map_or(Value::Null, |number| {
                Value::Integer(i64::try_from(number).unwrap_or(i64::MAX))
            })
        };
        let rows = lines.into_iter().map(|line| {
            let mut row = vec![Value::String(line.text), number(line.estimate)];
            if plan.mode == Mode::Profile {
                row.push(number(line.rows));
            }
            row
        });
        Ok(rows.collect())
    }

    /// `rows` is how many there were before the step, and then after it.
    fn describe_step(&self, step: &Step, rows: &mut u64, lines: &mut Vec<Line>) -> Result<()> {
        if let Step::Match { pattern, .. } | Step::Merge { pattern, .. } = step {
            *rows = self.describe_search(pattern, lines)?;
        }
        let counted = self.trace.as_ref().map_or(0, |trace| trace.rows(step));
        let text = match step {
            Step::Match {
                optional: false, ..
            }
            | Step::Cut(_) => return Ok(()),
            Step::Match { pattern, .. } => {
                *rows += self.trace.as_ref().map_or(0, |trace| trace.rows(pattern));
                "Keep rows without a match".to_owned()
            }
            // The number of rows stays the same.
            Step::Project { exprs, .. } => format!("Compute {}", count(exprs.len(), "value")),
            other => {
                *rows = counted;
                match other {
                    Step::Unwind { .. } => "Make a row for each item of a list".to_owned(),
                    Step::Create(pattern) => format!("Create {}", all(pattern)),
                    Step::Merge { pattern, .. } => {
                        format!("Create {} if nothing was found", all(pattern))
                    }
                    Step::Change(changes) => format!("Make {}", count(changes.len(), "change")),
                    Step::Delete { detach: false, .. } => "Delete".to_owned(),
                    Step::Delete { .. } => "Delete, with all relationships".to_owned(),
                    Step::Group { keys, .. } if keys.is_empty() => {
                        "Put all rows into one group".to_owned()
                    }
                    Step::Group { keys, .. } => format!("Group by {}", count(keys.len(), "value")),
                    Step::Distinct => "Drop duplicate rows".to_owned(),
                    Step::Sort(keys) => format!("Sort by {}", count(keys.len(), "value")),
                    Step::Skip(skip) => {
                        format!("Skip {}", count_rows(self.row_count(skip)?))
                    }
                    Step::Limit(limit) => {
                        format!("Stop after {}", count_rows(self.row_count(limit)?))
                    }
                    Step::Call { procedure, .. } => format!("Call {}", procedure.name),
                    _ => "Test 1 condition".to_owned(),
                }
            }
        };
        lines.push(Line {
            text,
            estimate: None,
            rows: Some(*rows),
        });
        Ok(())
    }

    /// Returns how many rows were found.
    fn describe_search(&self, pattern: &Pattern, lines: &mut Vec<Line>) -> Result<u64> {
        let traced = self.trace.as_ref().and_then(|trace| {
            let mut searches = trace.searches.borrow_mut();
            searches.remove(&from_ref(pattern).addr())
        });
        if let Some(traced) = traced {
            lines.extend(traced.lines);
            return Ok(traced.found);
        }
        let route = self.route(pattern)?;
        let found = self.describe_route(pattern, route.as_ref().as_ref(), None)?;
        lines.extend(found.into_iter().flatten());
        Ok(0)
    }
}

/// Such as `2 conditions`.
pub(crate) fn count(number: usize, thing: &str) -> String {
    format!("{number} {thing}{}", if number == 1 { "" } else { "s" })
}

fn count_rows(number: u64) -> String {
    format!("{number} row{}", if number == 1 { "" } else { "s" })
}

/// A node the way a query writes it, without its properties. If it is known already, its
/// name is enough.
pub(crate) fn node(pattern: &Pattern, at: usize, is_known: bool) -> String {
    let node = &pattern.nodes[at];
    let mut text = "(".to_owned();
    if let Some(name) = &node.name {
        let _ = write!(text, "{}", Name(name));
    }
    if !is_known || node.name.is_none() {
        for label in &node.labels {
            let _ = write!(text, ":{}", Name(label));
        }
    }
    text + ")"
}

/// A relationship without its ends, as seen from its `to` if `backwards` is true.
pub(crate) fn arrow(pattern: &Pattern, at: usize, backwards: bool) -> String {
    let relationship = &pattern.relationships[at];
    let direction = if backwards {
        relationship.direction.reversed()
    } else {
        relationship.direction
    };
    let mut inside = String::new();
    if let Some(name) = &relationship.name {
        let _ = write!(inside, "{}", Name(name));
    }
    for (at, kind) in relationship.types.iter().enumerate() {
        let _ = write!(inside, "{}{}", if at == 0 { ":" } else { "|" }, Name(kind));
    }
    if let Some((least, most)) = relationship.length {
        let _ = write!(inside, "*{least}..");
        if let Some(most) = most {
            let _ = write!(inside, "{most}");
        }
    }
    let (start, end) = match direction {
        Direction::Outgoing => ("-", "->"),
        Direction::Incoming => ("<-", "-"),
        Direction::Both => ("-", "-"),
    };
    format!("{start}[{inside}]{end}")
}

/// All paths of a pattern.
fn all(pattern: &Pattern) -> String {
    let paths = pattern.paths.iter().map(|path| {
        let known = |at: usize| pattern.nodes[at].bound;
        let mut last = path.first;
        let mut text = node(pattern, last, known(last));
        for at in &path.relationships {
            let relationship = &pattern.relationships[*at];
            let backwards = relationship.from != last;
            last = if backwards {
                relationship.from
            } else {
                relationship.to
            };
            text += &arrow(pattern, *at, backwards);
            text += &node(pattern, last, known(last));
        }
        text
    });
    paths.collect::<Vec<_>>().join(", ")
}
