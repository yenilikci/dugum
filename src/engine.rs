//! Runs the steps of a plan inside one transaction.

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::slice::from_ref;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::aggregate::Accumulator;
use crate::codec::{Properties, RelationshipRecord};
use crate::dense::QuickMap;
use crate::error::{Error, ErrorKind, Result, failed};
use crate::eval::{deleted, wrong_type};
use crate::explain::Trace;
use crate::matcher::{ByProperty, Found, InOrder, is_count, is_known, is_stored};
use crate::plan::{Aggregate, AggregateKind, Change, Expr, Mode, Pattern, Plan, Step};
use crate::procedure::Procedure;
use crate::row::{Key, Row, Slot};
use crate::store::{Direction, Graph};
use crate::value::Value;

pub(crate) struct Engine<'t> {
    pub(crate) graph: Graph<'t>,
    pub(crate) parameters: &'t BTreeMap<String, Value>,
    /// When the query first asked for the time, in nanoseconds since 1970.
    now: OnceCell<i128>,
    /// When its transaction began, if that has several queries.
    began: Option<i128>,
    /// Routes that were already found, by the address of their pattern.
    /// The number of the plan that it runs.
    pub(crate) plan: u64,
    /// What happened so far, only for `EXPLAIN` and `PROFILE`.
    pub(crate) trace: Option<Trace>,
    deleted_nodes: HashSet<u64>,
    /// The types of deleted relationships, which a query can still ask for.
    deleted_kinds: HashMap<u64, String>,
}

/// A step that handles one row at a time, or the collector at the end of them.
enum Stage<'p> {
    Match(&'p Pattern, bool),
    /// Whether nothing reads the slot of the list later.
    Unwind(&'p Expr, bool),
    Project(&'p [Expr], bool),
    Distinct(BTreeSet<Key>),
    Skip(u64),
    Limit(u64),
    Filter(&'p Expr),
    Cut(usize),
    Call(&'p Procedure, &'p [Expr], &'p [usize]),
    Group(Groups<'p>),
    /// Counts the rows that come out of this step, for `PROFILE`.
    Count(&'p Step, usize),
    Rows(Vec<Row>),
}

/// How many integers [`Groups::recent`] has room for.
const RECENT: usize = 256;

/// The place of an integer in [`Groups::recent`].
fn remainder(key: i64) -> usize {
    usize::from(key.to_le_bytes()[0])
}

struct Groups<'p> {
    keys: &'p [Expr],
    aggregates: &'p [Aggregate],
    places: BTreeMap<Key, usize>,
    /// The places of single integers and texts once more, as they are common and quick to
    /// find.
    integers: QuickMap<i64, usize>,
    texts: QuickMap<String, usize>,
    /// The same for the last integer with each remainder.
    recent: Vec<Option<(i64, usize)>>,
    /// In the order in which they first appeared.
    found: Vec<(Row, Vec<Accumulator>)>,
    /// How many values all accumulators hold on to.
    kept: usize,
}

/// What stops a run of stages.
enum Stop<'p> {
    /// The end of the steps, or a step that changes the graph.
    Here,
    Sort(&'p [(Expr, bool)]),
    Group,
}

impl<'t> Engine<'t> {
    /// For the plan with this number.
    pub(crate) fn new(
        graph: Graph<'t>,
        parameters: &'t BTreeMap<String, Value>,
        plan: u64,
        began: Option<i128>,
    ) -> Self {
        Self {
            graph,
            parameters,
            now: OnceCell::new(),
            began,
            plan,
            trace: None,
            deleted_nodes: HashSet::new(),
            deleted_kinds: HashMap::new(),
        }
    }

    /// The time of the query, which stays the same while it runs.
    pub(crate) fn now(&self) -> i128 {
        *self.now.get_or_init(clock)
    }

    /// The time of the transaction, which is that of the query if it is the only one.
    pub(crate) fn began(&self) -> i128 {
        self.began.unwrap_or_else(|| self.now())
    }

    /// Runs the whole plan and stores its changes in the transaction, or shows its steps.
    pub(crate) fn run(mut self, plan: &Plan) -> Result<Vec<Vec<Value>>> {
        if plan.mode != Mode::Run {
            self.trace = Some(Trace::default());
        }
        let mut rows = Vec::new();
        if plan.mode == Mode::Explain {
            for steps in &plan.parts {
                self.trace_order(steps)?;
            }
        } else {
            rows = self.run_all(plan)?;
        }
        if plan.mode != Mode::Run {
            rows = self.describe(plan)?;
        }
        if plan.writes {
            self.graph.finish()?;
        }
        Ok(rows)
    }

    fn run_all(&mut self, plan: &Plan) -> Result<Vec<Vec<Value>>> {
        let mut rows = Vec::new();
        for steps in &plan.parts {
            let part = self.part(steps)?;
            part.iter()
                .try_for_each(|row| self.graph.watch.hold_row(row))?;
            rows.extend(part);
            self.graph.watch.keep(rows.len())?;
        }
        if plan.columns.is_empty() {
            rows.clear();
        }
        if plan.distinct {
            let mut seen = BTreeSet::new();
            rows.retain(|row| seen.insert(Key(row.clone())));
            if let Some(trace) = &self.trace {
                trace.add(plan, rows.len());
            }
        }
        // Counts them again, now with all that is in them.
        self.graph.watch.release(0);
        let rows = rows.into_iter().map(|row| {
            let values = row.into_iter().map(|slot| {
                self.graph.watch.tick()?;
                let mut value = slot.into_value();
                self.fill(&mut value)?;
                Ok(value)
            });
            values.collect()
        });
        let rows = rows.collect::<Result<_>>()?;
        if plan.writes {
            for id in &self.deleted_nodes {
                if !self.graph.hops(*id, Direction::Both, None)?.is_empty() {
                    let message = "a deleted node still has relationships; use DETACH DELETE";
                    let kind = ErrorKind::ConstraintVerificationFailed;
                    return Err(failed(kind, "DeleteConnectedNode", message));
                }
            }
        }
        Ok(rows)
    }

    fn part(&mut self, mut steps: &[Step]) -> Result<Vec<Row>> {
        let mut rows = vec![Row::new()];
        loop {
            (rows, steps) = self.read(steps, rows)?;
            let Some((step, rest)) = steps.split_first() else {
                return Ok(rows);
            };
            self.change(step, &mut rows)?;
            if let Some(trace) = &self.trace {
                trace.add(step, rows.len());
            }
            // The change can have added labels and types that a route takes for missing.
            self.graph.forget_routes();
            steps = rest;
        }
    }

    /// Runs steps up to the first one that changes the graph. Returns the rows and
    /// the steps that are left.
    pub(crate) fn read<'p>(
        &self,
        mut steps: &'p [Step],
        mut rows: Vec<Row>,
    ) -> Result<(Vec<Row>, &'p [Step])> {
        let held = self.graph.watch.held();
        loop {
            let all = steps;
            let (mut stages, stop);
            (stages, stop, steps) = self.stages(steps)?;
            if let (Stop::Sort(keys), [row]) = (&stop, &rows[..])
                && self.read_in_order(&mut stages, row, keys, steps)?
            {
                rows.clear();
            }
            if let ([row], [Stage::Match(pattern, false), Stage::Group(groups)]) =
                (&rows[..], &mut stages[..])
                && row.is_empty()
                && is_stored(pattern, groups.keys, groups.aggregates)
            {
                self.read_stored(pattern, groups)?;
                rows.clear();
            }
            for row in rows {
                if !self.push(&mut stages, row)? {
                    break;
                }
            }
            rows = match stages.pop() {
                Some(Stage::Rows(rows)) => rows,
                Some(Stage::Group(groups)) => groups.finish()?,
                _ => Vec::new(),
            };
            if let Some(trace) = &self.trace {
                for stage in &stages {
                    if let Stage::Count(step, rows) = stage {
                        trace.add(*step, *rows);
                    }
                }
                if !matches!(stop, Stop::Here) {
                    // The sort or the group is the last of the steps that are done.
                    trace.add(&all[all.len() - steps.len() - 1], rows.len());
                }
            }
            if let Stop::Sort(keys) = stop {
                rows = self.sort(rows, keys)?;
            }
            // The next stages take these rows, and count what they keep of them.
            self.graph.watch.release(held);
            if matches!(stop, Stop::Here) {
                return Ok((rows, steps));
            }
        }
    }

    /// Fills the groups with counts that the graph has stored, if [`is_stored`] says so.
    fn read_stored(&self, pattern: &Pattern, groups: &mut Groups<'_>) -> Result<()> {
        if let [relationship] = &pattern.relationships[..] {
            for (kind, count) in self.graph.type_counts()? {
                let name = self.graph.name(kind)?;
                if relationship.types.is_empty() || relationship.types.contains(&name) {
                    self.trace_stored(pattern, count);
                    groups.add_stored(self, &name, count);
                }
            }
            return groups.check(self);
        }
        let count = match pattern.nodes[0].labels.first() {
            None => self.graph.node_count()?,
            Some(label) => match self.graph.find_name(label)? {
                Some(label) => self.graph.label_count(label)?,
                None => 0,
            },
        };
        self.trace_stored(pattern, count);
        groups.add_stored(self, "", count);
        Ok(())
    }

    fn trace_stored(&self, pattern: &Pattern, count: u64) {
        if let Some(trace) = &self.trace {
            trace.add(pattern, usize::try_from(count).unwrap_or(usize::MAX));
        }
    }

    /// The stages for the steps up to the first one that needs all rows or changes the
    /// graph. Returns also the steps after it.
    fn stages<'p>(&self, mut steps: &'p [Step]) -> Result<(Vec<Stage<'p>>, Stop<'p>, &'p [Step])> {
        let mut stages = Vec::new();
        let stop = loop {
            let Some((step, rest)) = steps.split_first() else {
                break Stop::Here;
            };
            stages.push(match step {
                Step::Match { pattern, optional } => Stage::Match(pattern, *optional),
                Step::Unwind { list, last } => Stage::Unwind(list, *last),
                Step::Project { exprs, append } => Stage::Project(exprs, *append),
                Step::Distinct => Stage::Distinct(BTreeSet::new()),
                Step::Skip(count) => Stage::Skip(self.row_count(count)?),
                Step::Limit(count) => Stage::Limit(self.row_count(count)?),
                Step::Filter(test) => Stage::Filter(test),
                Step::Cut(count) => Stage::Cut(*count),
                Step::Call {
                    procedure,
                    arguments,
                    results,
                } => Stage::Call(procedure, arguments, results),
                Step::Sort(keys) => {
                    steps = rest;
                    break Stop::Sort(keys);
                }
                Step::Group { keys, aggregates } => {
                    steps = rest;
                    stages.push(Stage::Group(Groups::new(keys, aggregates)));
                    break Stop::Group;
                }
                Step::Create(_) | Step::Merge { .. } | Step::Change(_) | Step::Delete { .. } => {
                    break Stop::Here;
                }
            });
            // The others keep the number of rows, or count it on their own.
            let is_counted = !matches!(
                step,
                Step::Match { .. } | Step::Project { .. } | Step::Cut(_)
            );
            if is_counted && self.trace.is_some() {
                stages.push(Stage::Count(step, 0));
            }
            steps = rest;
        };
        if !matches!(stop, Stop::Group) {
            stages.push(Stage::Rows(Vec::new()));
        }
        Ok((stages, stop, steps))
    }

    /// Finds out whether `EXPLAIN` has to show a search in the order of an index. Only the
    /// first search is sure to begin with a single row.
    fn trace_order(&self, steps: &[Step]) -> Result<()> {
        let (stages, stop, rest) = self.stages(steps)?;
        if let Stop::Sort(keys) = stop
            && let Some((pattern, order, most)) = self.order_of(&stages, keys, rest)?
            && let InOrder::Search(search) = self.in_order(pattern, &Row::new(), &order, most)?
        {
            self.trace_search(pattern, &search.route, Some(&order), &[])?;
        }
        Ok(())
    }

    /// Fills the last stage with the rows that can be among the first ones after the sort,
    /// if there is a limit and an index to find them. Returns false if it did not.
    fn read_in_order<'p>(
        &self,
        stages: &mut [Stage<'p>],
        row: &Row,
        keys: &'p [(Expr, bool)],
        steps: &[Step],
    ) -> Result<bool> {
        let Some((pattern, order, most)) = self.order_of(stages, keys, steps)? else {
            return Ok(false);
        };
        let [_, rest @ ..] = stages else {
            return Ok(false);
        };
        let held = self.graph.watch.held();
        let is_found = self.matches_in_order(pattern, row, &order, most, &mut |row| {
            self.push(rest, pattern.copy(row))?;
            Ok(match rest {
                [.., Stage::Rows(rows)] => rows.len() as u64,
                _ => 0,
            })
        })?;
        if !is_found && let [.., Stage::Rows(rows)] = rest {
            rows.clear();
            self.graph.watch.release(held);
        }
        Ok(is_found)
    }

    /// The search that can go in the order of an index, if nothing but its first rows after
    /// the sort are needed: its pattern, the order and the number of rows.
    fn order_of<'p>(
        &self,
        stages: &[Stage<'p>],
        keys: &'p [(Expr, bool)],
        steps: &[Step],
    ) -> Result<Option<(&'p Pattern, ByProperty<'p>, u64)>> {
        let [
            Stage::Match(first, false),
            between @ ..,
            Stage::Project(columns, true),
            Stage::Rows(_),
        ] = stages
        else {
            return Ok(None);
        };
        let mut width = first.width;
        for stage in between {
            let Stage::Match(pattern, _) = stage else {
                return Ok(None);
            };
            width = pattern.width;
        }
        let Some(order) = ByProperty::new(keys, width, columns) else {
            return Ok(None);
        };
        let most = match steps {
            [Step::Limit(limit), ..] => self.row_count(limit)?,
            [Step::Skip(skip), Step::Limit(limit), ..] => {
                self.row_count(skip)?.saturating_add(self.row_count(limit)?)
            }
            _ => return Ok(None),
        };
        Ok(Some((first, order, most)))
    }

    /// Sends a row through the stages. Returns false when they need no more rows.
    #[allow(
        clippy::too_many_lines,
        reason = "one short arm for each kind of stage"
    )]
    fn push(&self, stages: &mut [Stage<'_>], mut row: Row) -> Result<bool> {
        let Some((stage, rest)) = stages.split_first_mut() else {
            return Ok(true);
        };
        self.graph.watch.tick()?;
        match stage {
            Stage::Match(pattern, optional) => {
                let mut empty = *optional;
                let spare = optional.then(|| row.clone());
                let held = self.graph.watch.held();
                self.graph.watch.hold_row(&row)?;
                let size = self.graph.watch.held() - held;
                let group = match &*rest {
                    [Stage::Group(groups)] => Some((groups.keys, groups.aggregates)),
                    _ => None,
                };
                let go_on = self.matches_for(pattern, row, group, &mut |row, found| {
                    empty = false;
                    match &mut *rest {
                        // These two only read the row, so they need no copy of it.
                        [Stage::Group(groups)] => {
                            match found {
                                Found::Row => groups.add(self, row, 1),
                                Found::Times(times) => groups.add(self, row, times),
                                Found::Nodes(slot, nodes) => {
                                    groups.add_nodes(self, row, slot, nodes)
                                }
                            }?;
                            Ok(true)
                        }
                        [Stage::Project(exprs, false), rest @ ..] => {
                            self.push(rest, self.project(exprs, row)?)
                        }
                        rest => self.push(rest, pattern.copy(row)),
                    }
                })?;
                let held = self.graph.watch.held();
                self.graph.watch.release(held.saturating_sub(size));
                match spare {
                    Some(mut row) if empty => {
                        if let Some(trace) = &self.trace {
                            trace.add(*pattern, 1);
                        }
                        row.resize(pattern.width, Slot::NULL);
                        self.push(rest, row)
                    }
                    _ => Ok(go_on),
                }
            }
            Stage::Unwind(list, is_last) => {
                let list = match list {
                    // Otherwise every row would get a copy of the whole list.
                    Expr::Slot(slot) if *is_last => {
                        std::mem::replace(&mut row[*slot], Slot::NULL).into_value()
                    }
                    list => self.eval(list, &mut row)?,
                };
                let items = match list {
                    Value::List(items) => items,
                    Value::Null => return Ok(true),
                    other => vec![other],
                };
                let held = self.graph.watch.held();
                self.graph.watch.hold_row(&row)?;
                self.graph.watch.hold(&items)?;
                let size = self.graph.watch.held() - held;
                for item in items {
                    let mut row = row.clone();
                    row.push(item.into());
                    if !self.push(rest, row)? {
                        return Ok(false);
                    }
                }
                let held = self.graph.watch.held();
                self.graph.watch.release(held.saturating_sub(size));
                Ok(true)
            }
            Stage::Project(exprs, append) => {
                let mut values = self.project(exprs, &mut row)?;
                if *append {
                    row.extend(values);
                    values = row;
                }
                self.push(rest, values)
            }
            Stage::Distinct(seen) => {
                if seen.insert(Key(row.clone())) {
                    self.graph.watch.hold_row(&row)?;
                    self.graph.watch.keep(seen.len())?;
                    self.push(rest, row)
                } else {
                    Ok(true)
                }
            }
            Stage::Skip(left) => {
                if *left > 0 {
                    *left -= 1;
                    return Ok(true);
                }
                self.push(rest, row)
            }
            Stage::Limit(left) => {
                if *left == 0 {
                    return Ok(false);
                }
                *left -= 1;
                let more = *left > 0;
                Ok(self.push(rest, row)? && more)
            }
            Stage::Filter(test) => {
                if self.truth(test, &mut row)? == Some(true) {
                    self.push(rest, row)
                } else {
                    Ok(true)
                }
            }
            Stage::Cut(count) => {
                row.drain(..*count);
                self.push(rest, row)
            }
            Stage::Call(procedure, arguments, results) => {
                let mut values = Vec::with_capacity(arguments.len());
                let held = self.graph.watch.held();
                for argument in *arguments {
                    let mut value = self.eval(argument, &mut row)?;
                    self.fill(&mut value)?;
                    values.push(value);
                }
                let found = procedure.call(values)?;
                self.graph.watch.release(held);
                if procedure.outputs.is_empty() {
                    return self.push(rest, row);
                }
                for found in found {
                    let mut row = row.clone();
                    row.extend(results.iter().map(|place| found[*place].clone().into()));
                    if !self.push(rest, row)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            Stage::Group(groups) => groups.add(self, &mut row, 1).map(|()| true),
            Stage::Count(_, rows) => {
                *rows += 1;
                self.push_counted(rest, row)
            }
            Stage::Rows(rows) => {
                self.graph.watch.hold_row(&row)?;
                rows.push(row);
                self.graph.watch.keep(rows.len())?;
                Ok(true)
            }
        }
    }

    /// The same after a [`Stage::Count`]. One more call inside of [`Self::push`] would make
    /// queries that count nothing up to 10% slower.
    #[cold]
    #[inline(never)]
    fn push_counted(&self, rest: &mut [Stage<'_>], row: Row) -> Result<bool> {
        self.push(rest, row)
    }

    pub(crate) fn row_count(&self, count: &Expr) -> Result<u64> {
        let wrong = |code, message: &str| failed(ErrorKind::Syntax, code, message);
        match self.eval(count, &mut Row::new())? {
            Value::Integer(count) => u64::try_from(count).map_err(|_| {
                wrong(
                    "NegativeIntegerArgument",
                    "SKIP and LIMIT cannot be negative",
                )
            }),
            _ => Err(wrong(
                "InvalidArgumentType",
                "SKIP and LIMIT need an integer",
            )),
        }
    }

    fn sort(&self, rows: Vec<Row>, keys: &[(Expr, bool)]) -> Result<Vec<Row>> {
        let mut keyed = Vec::with_capacity(rows.len());
        for mut row in rows {
            let values = keys.iter().map(|(key, _)| {
                let value = self.eval(key, &mut row)?;
                self.graph.watch.hold(from_ref(&value))?;
                Ok(value)
            });
            keyed.push((values.collect::<Result<Vec<_>>>()?, row));
        }
        keyed.sort_by(|(a, _), (b, _)| {
            let orders = a.iter().zip(b).zip(keys).map(|((a, b), (_, descending))| {
                let order = a.order(b);
                if *descending { order.reverse() } else { order }
            });
            orders.fold(std::cmp::Ordering::Equal, std::cmp::Ordering::then)
        });
        Ok(keyed.into_iter().map(|(_, row)| row).collect())
    }

    pub(crate) fn parameter(&self, name: &str) -> Result<&Value> {
        self.parameters.get(name).ok_or_else(|| {
            let message = format!("the parameter `${name}` was not given");
            failed(ErrorKind::ParameterMissing, "MissingParameter", message)
        })
    }

    // Reading nodes and relationships

    pub(crate) fn labels(&self, node: u64) -> Result<Vec<String>> {
        let record = self.graph.node(node)?.ok_or_else(deleted)?;
        let mut labels: Vec<String> = record
            .labels
            .into_iter()
            .map(|label| self.graph.name(label))
            .collect::<Result<_>>()?;
        labels.sort_unstable();
        Ok(labels)
    }

    /// The type of a relationship, even of a deleted one.
    pub(crate) fn kind(&self, relationship: u64) -> Result<String> {
        if let Some(kind) = self.deleted_kinds.get(&relationship) {
            return Ok(kind.clone());
        }
        let record = self.graph.relationship(relationship)?.ok_or_else(deleted)?;
        self.graph.name(record.kind)
    }

    /// Reads the nodes and relationships in a value, which until now are only ids, and counts
    /// what is in the value.
    fn fill(&self, value: &mut Value) -> Result<()> {
        match value {
            Value::Node(node) => self.fill_node(node)?,
            Value::Relationship(relationship) => self.fill_relationship(relationship)?,
            Value::Path(path) => {
                path.nodes
                    .iter_mut()
                    .try_for_each(|node| self.fill_node(node))?;
                path.relationships
                    .iter_mut()
                    .try_for_each(|r| self.fill_relationship(r))?;
            }
            Value::List(items) => return items.iter_mut().try_for_each(|item| self.fill(item)),
            Value::Map(map) => return map.values_mut().try_for_each(|item| self.fill(item)),
            _ => {}
        }
        self.graph.watch.hold(from_ref(value))
    }

    fn fill_node(&self, node: &mut crate::Node) -> Result<()> {
        if !self.deleted_nodes.contains(&node.id) {
            node.labels = self.labels(node.id)?;
            node.properties = self.properties(&Value::node(node.id))?;
        }
        Ok(())
    }

    fn fill_relationship(&self, relationship: &mut crate::Relationship) -> Result<()> {
        relationship.kind = self.kind(relationship.id)?;
        if !self.deleted_kinds.contains_key(&relationship.id) {
            let value = Value::Relationship(Box::new(relationship.clone()));
            relationship.properties = self.properties(&value)?;
        }
        Ok(())
    }

    // Changes

    fn change(&mut self, step: &Step, rows: &mut Vec<Row>) -> Result<()> {
        match step {
            Step::Create(pattern) => {
                for row in rows {
                    self.graph.watch.tick()?;
                    row.resize(pattern.width, Slot::NULL);
                    self.create(pattern, row)?;
                }
            }
            Step::Merge {
                pattern,
                on_create,
                on_match,
            } => {
                let mut merged = Vec::new();
                let held = self.graph.watch.held();
                for row in std::mem::take(rows) {
                    let old = merged.len();
                    self.check_merge(pattern, &row)?;
                    self.matches(pattern, row.clone(), &mut |row| {
                        let row = pattern.copy(row);
                        self.graph.watch.hold_row(&row)?;
                        merged.push(row);
                        self.graph.watch.keep(merged.len())?;
                        Ok(true)
                    })?;
                    let changes = if merged.len() == old {
                        let mut row = row;
                        row.resize(pattern.width, Slot::NULL);
                        self.create(pattern, &mut row)?;
                        self.graph.forget_routes();
                        self.graph.watch.hold_row(&row)?;
                        merged.push(row);
                        on_create
                    } else {
                        on_match
                    };
                    self.graph.watch.keep(merged.len())?;
                    for row in &mut merged[old..] {
                        self.apply(changes, row)?;
                    }
                }
                self.graph.watch.release(held);
                *rows = merged;
            }
            Step::Change(changes) => {
                for row in rows {
                    self.graph.watch.tick()?;
                    self.apply(changes, row)?;
                }
            }
            Step::Delete { detach, targets } => {
                let mut gone = Vec::new();
                for row in rows {
                    for target in targets {
                        gone.push(self.eval(target, row)?);
                    }
                }
                self.delete(gone, *detach)?;
            }
            // `read` runs all others.
            _ => {}
        }
        Ok(())
    }

    /// Creates what the pattern has and the row does not have yet.
    fn create(&mut self, pattern: &Pattern, row: &mut Row) -> Result<()> {
        for path in &pattern.paths {
            self.create_node(pattern, path.first, row)?;
            let mut value = crate::Path {
                nodes: vec![node_at(pattern, path.first, row)?],
                ..crate::Path::default()
            };
            for relationship in &path.relationships {
                let relationship = &pattern.relationships[*relationship];
                self.create_node(pattern, relationship.to, row)?;
                let from = node_at(pattern, relationship.from, row)?;
                let to = node_at(pattern, relationship.to, row)?;
                if self.deleted_nodes.contains(&from.id) || self.deleted_nodes.contains(&to.id) {
                    return Err(deleted());
                }
                let (start, end) = match relationship.direction {
                    Direction::Incoming => (to.id, from.id),
                    Direction::Outgoing | Direction::Both => (from.id, to.id),
                };
                let kind = self.graph.make_name(&relationship.types[0])?;
                let properties = self.new_properties(relationship.properties.as_ref(), row)?;
                let record = RelationshipRecord {
                    kind,
                    start,
                    end,
                    properties,
                };
                let id = self.graph.create_relationship(&record)?;
                let new = crate::Relationship {
                    id,
                    start,
                    end,
                    ..crate::Relationship::default()
                };
                row[relationship.slot] = Value::Relationship(Box::new(new.clone())).into();
                value.relationships.push(new);
                value.nodes.push(to);
            }
            if let Some(slot) = path.slot {
                row[slot] = Value::Path(Box::new(value)).into();
            }
        }
        Ok(())
    }

    fn create_node(&mut self, pattern: &Pattern, node: usize, row: &mut Row) -> Result<()> {
        let node = &pattern.nodes[node];
        if node.bound || !row[node.slot].is_null() {
            return Ok(());
        }
        let labels = node.labels.iter().map(|label| self.graph.make_name(label));
        let labels = labels.collect::<Result<_>>()?;
        let properties = self.new_properties(node.properties.as_ref(), row)?;
        row[node.slot] = Value::node(self.graph.create_node(labels, properties)?).into();
        Ok(())
    }

    fn new_properties(&mut self, properties: Option<&Expr>, row: &mut Row) -> Result<Properties> {
        let Some(properties) = properties else {
            return Ok(Properties::new());
        };
        match self.eval(properties, row)? {
            Value::Map(map) => self.store_properties(map),
            Value::Null => Ok(Properties::new()),
            other => Err(wrong_type("a map", &other)),
        }
    }

    fn store_properties(&mut self, map: BTreeMap<String, Value>) -> Result<Properties> {
        let mut properties = Properties::new();
        for (name, value) in map.into_iter().filter(|(_, value)| !value.is_null()) {
            check_property(&name, &value)?;
            properties.push((self.graph.make_name(&name)?, value));
        }
        properties.sort_by_key(|(name, _)| *name);
        Ok(properties)
    }

    /// A null property matches nothing, so MERGE would create a new node every time.
    fn check_merge(&self, pattern: &Pattern, row: &Row) -> Result<()> {
        let mut row = row.clone();
        row.resize(pattern.width, Slot::NULL);
        let nodes = pattern
            .nodes
            .iter()
            .filter(|n| !n.bound)
            .map(|n| &n.properties);
        let relationships = pattern.relationships.iter().map(|r| &r.properties);
        for properties in nodes.chain(relationships).flatten() {
            if let Value::Map(map) = self.eval(properties, &mut row)?
                && let Some((name, _)) = map.iter().find(|(_, value)| value.is_null())
            {
                let message = format!("MERGE cannot look for `{name}`, as its value is null");
                return Err(failed(ErrorKind::Semantic, "MergeReadOwnWrites", message));
            }
        }
        Ok(())
    }

    fn apply(&mut self, changes: &[Change], row: &mut Row) -> Result<()> {
        for change in changes {
            match change {
                Change::Property {
                    target,
                    name,
                    value,
                } => {
                    let target = self.eval(target, row)?;
                    let value = self.eval(value, row)?;
                    self.update(&target, |engine, properties| {
                        let name_id = engine.graph.make_name(name)?;
                        properties.retain(|(id, _)| *id != name_id);
                        if !value.is_null() {
                            check_property(name, &value)?;
                            properties.push((name_id, value));
                            properties.sort_by_key(|(name, _)| *name);
                        }
                        Ok(())
                    })?;
                }
                Change::Properties {
                    target,
                    value,
                    keep,
                } => {
                    let target = self.eval(target, row)?;
                    if target.is_null() {
                        continue;
                    }
                    let value = self.eval(value, row)?;
                    let mut new = if *keep {
                        self.properties(&target)?
                    } else {
                        BTreeMap::new()
                    };
                    new.extend(self.properties(&value)?);
                    self.update(&target, |engine, properties| {
                        *properties = engine.store_properties(new)?;
                        Ok(())
                    })?;
                }
                Change::AddLabels { target, labels } => {
                    let target = self.eval(target, row)?;
                    self.relabel(&target, labels, true)?;
                }
                Change::RemoveLabels { target, labels } => {
                    let target = self.eval(target, row)?;
                    self.relabel(&target, labels, false)?;
                }
            }
        }
        Ok(())
    }

    /// Changes the properties of a node or relationship. Null has none, which is fine.
    fn update(
        &mut self,
        target: &Value,
        change: impl FnOnce(&mut Self, &mut Properties) -> Result<()>,
    ) -> Result<()> {
        match target {
            Value::Null => Ok(()),
            Value::Node(node) => {
                let mut record = self.graph.node(node.id)?.ok_or_else(deleted)?;
                change(self, &mut record.properties)?;
                let labels = record.labels.clone();
                self.graph.put_node(node.id, &record, &labels)
            }
            Value::Relationship(relationship) => {
                let record = self.graph.relationship(relationship.id)?;
                let mut record = record.ok_or_else(deleted)?;
                change(self, &mut record.properties)?;
                self.graph.put_relationship(relationship.id, &record)
            }
            other => Err(wrong_type("a node or a relationship", other)),
        }
    }

    fn relabel(&mut self, target: &Value, labels: &[String], add: bool) -> Result<()> {
        let node = match target {
            Value::Null => return Ok(()),
            Value::Node(node) => node.id,
            other => return Err(wrong_type("a node", other)),
        };
        let mut record = self.graph.node(node)?.ok_or_else(deleted)?;
        let old = record.labels.clone();
        for label in labels {
            if add {
                record.labels.push(self.graph.make_name(label)?);
            } else if let Some(label) = self.graph.find_name(label)? {
                record.labels.retain(|other| *other != label);
            }
        }
        record.labels.sort_unstable();
        record.labels.dedup();
        self.graph.put_node(node, &record, &old)
    }

    fn delete(&mut self, values: Vec<Value>, detach: bool) -> Result<()> {
        let mut nodes = BTreeSet::new();
        let mut relationships = BTreeSet::new();
        for value in values {
            match value {
                Value::Null => {}
                Value::Node(node) => {
                    nodes.insert(node.id);
                }
                Value::Relationship(relationship) => {
                    relationships.insert(relationship.id);
                }
                Value::Path(path) => {
                    nodes.extend(path.nodes.iter().map(|node| node.id));
                    relationships.extend(path.relationships.iter().map(|r| r.id));
                }
                other => return Err(wrong_type("a node, a relationship or a path", &other)),
            }
        }
        if detach {
            for node in &nodes {
                let hops = self.graph.hops(*node, Direction::Both, None)?;
                relationships.extend(hops.iter().map(|hop| hop.relationship));
            }
        }
        for id in relationships {
            self.graph.watch.tick()?;
            if let Some(record) = self.graph.relationship(id)? {
                self.deleted_kinds.insert(id, self.graph.name(record.kind)?);
                self.graph.delete_relationship(id)?;
            }
        }
        for id in nodes {
            self.graph.watch.tick()?;
            self.graph.delete_node(id)?;
            self.deleted_nodes.insert(id);
        }
        Ok(())
    }
}

/// Whether an aggregate holds on to the values, and not only to a number.
fn keeps_values(aggregate: &Aggregate) -> bool {
    aggregate.distinct
        || matches!(
            aggregate.kind,
            AggregateKind::Collect
                | AggregateKind::PercentileContinuous
                | AggregateKind::PercentileDiscrete
        )
}

impl<'p> Groups<'p> {
    fn new(keys: &'p [Expr], aggregates: &'p [Aggregate]) -> Self {
        Self {
            keys,
            aggregates,
            places: BTreeMap::new(),
            integers: QuickMap::default(),
            texts: QuickMap::default(),
            recent: Vec::new(),
            found: Vec::new(),
            kept: 0,
        }
    }

    /// Adds a row that stands for this many, which is more than one only for counts.
    fn add(&mut self, engine: &Engine<'_>, row: &mut Row, times: u64) -> Result<()> {
        let place = self.place_of_row(engine, row)?;
        self.add_to(place, engine, row, times)
    }

    /// Adds this many rows. The only key that there can be is `name`.
    fn add_stored(&mut self, engine: &Engine<'_>, name: &str, count: u64) {
        let key = self
            .keys
            .iter()
            .map(|_| Value::String(name.to_owned()).into());
        let place = self.place(engine, Key(key.collect()));
        for accumulator in &mut self.found[place].1 {
            accumulator.count(true, count);
        }
    }

    fn place_of_row(&mut self, engine: &Engine<'_>, row: &mut Row) -> Result<usize> {
        Ok(if let [key] = self.keys {
            if let Expr::Slot(slot) = key
                && let Slot::Shared(_) = &row[*slot]
            {
                return Ok(self.place(engine, Key(vec![row[*slot].clone()])));
            }
            self.place_of(engine, &engine.eval(key, row)?)
        } else {
            self.place(engine, Key(engine.project(self.keys, row)?))
        })
    }

    fn add_to(
        &mut self,
        place: usize,
        engine: &Engine<'_>,
        row: &mut Row,
        times: u64,
    ) -> Result<()> {
        for (aggregate, accumulator) in self.aggregates.iter().zip(&mut self.found[place].1) {
            if aggregate.kind == AggregateKind::Count && !aggregate.distinct {
                // Only whether it is null counts, so a variable needs no copy.
                let counts = match &aggregate.argument {
                    Some(Expr::Slot(slot)) => !row[*slot].is_null(),
                    Some(argument) => !engine.eval(argument, row)?.is_null(),
                    None => true,
                };
                accumulator.count(counts, times);
                continue;
            }
            let value = match &aggregate.argument {
                Some(argument) => engine.eval(argument, row)?,
                None => Value::Boolean(true),
            };
            let extra = aggregate
                .extra
                .as_ref()
                .map(|e| engine.eval(e, row))
                .transpose()?;
            if keeps_values(aggregate) {
                self.kept -= accumulator.kept();
                accumulator.add(value, extra.as_ref(), &engine.graph.watch)?;
                self.kept += accumulator.kept();
            } else {
                accumulator.add(value, extra.as_ref(), &engine.graph.watch)?;
            }
        }
        self.check(engine)
    }

    /// Adds a row for each of these nodes, which all belong into the same slot.
    fn add_nodes(
        &mut self,
        engine: &Engine<'_>,
        row: &mut Row,
        slot: usize,
        nodes: &[u64],
    ) -> Result<()> {
        let property = |value: &'p Expr| match value {
            Expr::Property(of, name) if matches!(**of, Expr::Slot(of) if of == slot) => Some(name),
            _ => None,
        };
        let counts_nodes = |aggregate: &Aggregate| {
            let value = aggregate.argument.as_ref();
            is_count(aggregate)
                && value.is_none_or(|value| matches!(value, Expr::Slot(of) if *of == slot))
        };
        let aggregates = self.aggregates;
        let key = match self.keys {
            [key] => property(key),
            _ => None,
        };
        if let Some(key) = key
            && aggregates.iter().all(counts_nodes)
        {
            engine.graph.each_property(nodes, key, |value| {
                let place = self.place_of(engine, value);
                for accumulator in &mut self.found[place].1 {
                    accumulator.count(true, 1);
                }
                Ok(())
            })?;
            return self.check(engine);
        }
        // First all groups, one for each node or one for all.
        let mut places = Vec::new();
        if let Some(key) = key {
            places.reserve(nodes.len());
            engine.graph.each_property(nodes, key, |value| {
                places.push(self.place_of(engine, value));
                Ok(())
            })?;
        } else if self.keys.iter().all(|key| is_known(key, &[slot])) {
            places.push(self.place_of_row(engine, row)?);
        } else {
            for id in nodes {
                row[slot] = Value::node(*id).into();
                places.push(self.place_of_row(engine, row)?);
            }
        }
        let place = |at: usize| {
            if places.len() == 1 {
                places[0]
            } else {
                places[at]
            }
        };
        let is_column = |aggregate: &'p Aggregate| {
            let value = aggregate.argument.as_ref();
            counts_nodes(aggregate)
                || (aggregate.extra.is_none() && value.and_then(property).is_some())
        };
        if !aggregates.iter().all(is_column) {
            for (at, id) in nodes.iter().enumerate() {
                row[slot] = Value::node(*id).into();
                self.add_to(place(at), engine, row, 1)?;
            }
            return Ok(());
        }
        for (column, aggregate) in aggregates.iter().enumerate() {
            let mut at = 0;
            let Some(name) = aggregate.argument.as_ref().and_then(property) else {
                for at in 0..nodes.len() {
                    self.found[place(at)].1[column].count(true, 1);
                }
                continue;
            };
            if keeps_values(aggregate) {
                engine.graph.each_property(nodes, name, |value| {
                    let accumulator = &mut self.found[place(at)].1[column];
                    at += 1;
                    self.kept -= accumulator.kept();
                    accumulator.add(value.clone(), None, &engine.graph.watch)?;
                    self.kept += accumulator.kept();
                    Ok(())
                })?;
                continue;
            }
            engine.graph.each_property(nodes, name, |value| {
                let accumulator = &mut self.found[place(at)].1[column];
                at += 1;
                accumulator.add(value.clone(), None, &engine.graph.watch)
            })?;
        }
        self.check(engine)
    }

    /// Fails if it holds on to more than the query may.
    #[inline]
    fn check(&self, engine: &Engine<'_>) -> Result<()> {
        engine.graph.watch.keep(self.found.len() + self.kept)
    }

    /// Where the group with this only key is in `found`. Adds the group if it is new.
    #[inline]
    fn place_of(&mut self, engine: &Engine<'_>, key: &Value) -> usize {
        if let Value::Integer(key) = key
            && let Some(Some((found, place))) = self.recent.get(remainder(*key))
            && found == key
        {
            return *place;
        }
        self.find_place_of(engine, key)
    }

    fn find_place_of(&mut self, engine: &Engine<'_>, key: &Value) -> usize {
        match key {
            Value::Integer(key) => {
                let place = if let Some(place) = self.integers.get(key) {
                    *place
                } else {
                    let place = self.place(engine, Key(vec![Value::Integer(*key).into()]));
                    self.integers.insert(*key, place);
                    place
                };
                if self.recent.is_empty() {
                    self.recent.resize(RECENT, None);
                }
                self.recent[remainder(*key)] = Some((*key, place));
                place
            }
            Value::String(text) => {
                if let Some(place) = self.texts.get(text) {
                    return *place;
                }
                let place = self.place(engine, Key(vec![key.clone().into()]));
                self.texts.insert(text.clone(), place);
                place
            }
            key => self.place(engine, Key(vec![key.clone().into()])),
        }
    }

    fn place(&mut self, engine: &Engine<'_>, key: Key) -> usize {
        if let Some(place) = self.places.get(&key) {
            return *place;
        }
        let accumulators = self.aggregates.iter().map(Accumulator::new).collect();
        // The caller looks whether it is too much.
        let _ = engine.graph.watch.hold_row(&key.0);
        self.found.push((key.0.clone(), accumulators));
        self.places.insert(key, self.found.len() - 1);
        self.found.len() - 1
    }

    fn finish(mut self) -> Result<Vec<Row>> {
        // Without keys there is one group, even if there were no rows.
        if self.keys.is_empty() && self.found.is_empty() {
            let accumulators = self.aggregates.iter().map(Accumulator::new).collect();
            self.found.push((Vec::new(), accumulators));
        }
        let rows = self.found.into_iter().map(|(mut row, accumulators)| {
            for accumulator in accumulators {
                row.push(accumulator.finish()?.into());
            }
            Ok(row)
        });
        rows.collect()
    }
}

/// The time in nanoseconds since 1970.
pub(crate) fn clock() -> i128 {
    let since = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i128::try_from(since.as_nanos()).unwrap_or_default()
}

fn node_at(pattern: &Pattern, node: usize, row: &Row) -> Result<crate::Node> {
    match &*row[pattern.nodes[node].slot] {
        Value::Node(node) => Ok((**node).clone()),
        other => Err(wrong_type("a node", other)),
    }
}

/// Whether a value can be stored: a simple one, or a list of those.
fn check_property(name: &str, value: &Value) -> Result<()> {
    let is_simple = |value: &Value| {
        matches!(
            value,
            Value::Boolean(_)
                | Value::Integer(_)
                | Value::Float(_)
                | Value::String(_)
                | Value::Date(_)
                | Value::LocalTime(_)
                | Value::Time(_)
                | Value::LocalDateTime(_)
                | Value::DateTime(_)
                | Value::Duration(_)
        )
    };
    let wrong = match value {
        Value::List(items) => items.iter().find(|item| !is_simple(item)),
        value => Some(value).filter(|value| !is_simple(value)),
    };
    match wrong {
        None => Ok(()),
        Some(wrong) => Err(invalid_property(name, wrong)),
    }
}

fn invalid_property(name: &str, value: &Value) -> Error {
    let message = format!("the property `{name}` cannot hold {}", value.type_name());
    failed(ErrorKind::Type, "InvalidPropertyType", message)
}
