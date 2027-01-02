//! Turns a parsed query into steps, and rejects queries without a meaning.
//!
//! A row is a list of values, and every variable has a fixed place in it, its slot.
//! While an expression runs, the row is exactly as long as the scope was when the
//! expression was planned; variables of comprehensions are added at its end.

use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::ast::{self, Clause, Operator, Quantifier};
use crate::error::{Error, ErrorKind, Result, locate, rejected};
use crate::functions::{self, Function};
use crate::procedure::Procedure;
use crate::row::{Row, Slot};
use crate::store::Direction;
use crate::value::Value;

#[derive(Debug)]
pub(crate) struct Plan {
    pub(crate) mode: Mode,
    pub(crate) columns: Vec<String>,
    /// The steps of each part of a union.
    pub(crate) parts: Vec<Vec<Step>>,
    /// Whether the union drops duplicates.
    pub(crate) distinct: bool,
    pub(crate) writes: bool,
    pub(crate) parameters: Vec<String>,
    /// How deep the stack can get when it runs: the levels of the deepest expression, and
    /// one more for each step, each relationship and each part of a pattern.
    pub(crate) depth: usize,
    /// Different for each plan.
    pub(crate) number: u64,
}

/// What to do with a plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Run,
    /// Shows the steps.
    Explain,
    /// Runs it, and shows the steps with their rows.
    Profile,
}

impl Plan {
    /// The columns of the answer.
    pub(crate) fn shown_columns(&self) -> Vec<String> {
        match self.mode {
            Mode::Run => self.columns.clone(),
            Mode::Explain => ["step", "estimate"].map(String::from).into(),
            Mode::Profile => ["step", "estimate", "rows"].map(String::from).into(),
        }
    }
}

/// The number of the next plan.
static NUMBERS: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
pub(crate) enum Step {
    Match {
        pattern: Pattern,
        optional: bool,
    },
    /// Adds a slot for each item of the list.
    Unwind {
        list: Expr,
        /// Whether the list is in a slot that nothing reads after this step.
        last: bool,
    },
    Create(Pattern),
    Merge {
        pattern: Pattern,
        on_create: Vec<Change>,
        on_match: Vec<Change>,
    },
    Change(Vec<Change>),
    Delete {
        detach: bool,
        targets: Vec<Expr>,
    },
    /// Replaces the rows by one for each group: its keys, then its aggregates.
    Group {
        keys: Vec<Expr>,
        aggregates: Vec<Aggregate>,
    },
    /// Computes new values, after the old ones if `append` is true.
    Project {
        exprs: Vec<Expr>,
        append: bool,
    },
    Distinct,
    /// The flag is true for descending order.
    Sort(Vec<(Expr, bool)>),
    Skip(Expr),
    Limit(Expr),
    Filter(Expr),
    /// Drops this many slots from the front.
    Cut(usize),
    /// Adds the results at these places for each row that the procedure returns.
    /// Without any results, the row stays as it is.
    Call {
        procedure: Arc<Procedure>,
        arguments: Vec<Expr>,
        results: Vec<usize>,
    },
}

#[derive(Debug)]
pub(crate) enum Change {
    Property {
        target: Expr,
        name: String,
        value: Expr,
    },
    Properties {
        target: Expr,
        value: Expr,
        keep: bool,
    },
    AddLabels {
        target: Expr,
        labels: Vec<String>,
    },
    RemoveLabels {
        target: Expr,
        labels: Vec<String>,
    },
}

#[derive(Debug)]
pub(crate) struct Aggregate {
    pub(crate) kind: AggregateKind,
    pub(crate) distinct: bool,
    /// `None` for `count(*)`.
    pub(crate) argument: Option<Expr>,
    /// The second argument, which only percentiles have.
    pub(crate) extra: Option<Expr>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AggregateKind {
    Count,
    Sum,
    Average,
    Least,
    Greatest,
    Collect,
    Deviation,
    PopulationDeviation,
    PercentileContinuous,
    PercentileDiscrete,
}

impl AggregateKind {
    fn find(name: &str) -> Option<Self> {
        Some(match name.to_ascii_lowercase().as_str() {
            "count" => Self::Count,
            "sum" => Self::Sum,
            "avg" => Self::Average,
            "min" => Self::Least,
            "max" => Self::Greatest,
            "collect" => Self::Collect,
            "stdev" => Self::Deviation,
            "stdevp" => Self::PopulationDeviation,
            "percentilecont" => Self::PercentileContinuous,
            "percentiledisc" => Self::PercentileDiscrete,
            _ => return None,
        })
    }
}

/// Nodes and relationships to find or to create together.
#[derive(Debug)]
pub(crate) struct Pattern {
    pub(crate) nodes: Vec<NodePattern>,
    pub(crate) relationships: Vec<RelationshipPattern>,
    pub(crate) paths: Vec<PathPattern>,
    /// Conditions, each with the slots of this pattern that it reads.
    pub(crate) tests: Vec<(Expr, Vec<usize>)>,
    /// The length of the row with the slots of this pattern.
    pub(crate) width: usize,
    /// The slots without a name, which only this pattern can read.
    pub(crate) unnamed: Vec<usize>,
}

impl Pattern {
    /// A copy of a row that fits, without what nothing can read later.
    pub(crate) fn copy(&self, row: &Row) -> Row {
        let values = row.iter().enumerate().map(|(slot, value)| {
            if self.unnamed.contains(&slot) {
                Slot::NULL
            } else {
                value.clone()
            }
        });
        values.collect()
    }
}

#[derive(Debug)]
pub(crate) struct NodePattern {
    pub(crate) name: Option<String>,
    pub(crate) slot: usize,
    /// Whether the slot had a value before this pattern.
    pub(crate) bound: bool,
    pub(crate) labels: Vec<String>,
    /// Only for creating.
    pub(crate) properties: Option<Expr>,
}

#[derive(Debug)]
pub(crate) struct RelationshipPattern {
    pub(crate) name: Option<String>,
    pub(crate) slot: usize,
    pub(crate) bound: bool,
    pub(crate) types: Vec<String>,
    /// As seen from `from`.
    pub(crate) direction: Direction,
    /// Places in [`Pattern::nodes`].
    pub(crate) from: usize,
    pub(crate) to: usize,
    pub(crate) length: Option<(u64, Option<u64>)>,
    /// For creating, and for each relationship of a variable-length pattern.
    pub(crate) properties: Option<Expr>,
}

#[derive(Debug)]
pub(crate) struct PathPattern {
    /// `None` if the path has no name. It still tells the order of creation.
    pub(crate) slot: Option<usize>,
    pub(crate) first: usize,
    pub(crate) relationships: Vec<usize>,
}

#[derive(Debug)]
pub(crate) enum Expr {
    Constant(Value),
    Parameter(String),
    Slot(usize),
    List(Vec<Expr>),
    Map(Vec<(String, Expr)>),
    Property(Box<Expr>, String),
    Index(Box<Expr>, Box<Expr>),
    Slice(Box<Expr>, Option<Box<Expr>>, Option<Box<Expr>>),
    HasLabels(Box<Expr>, Vec<String>),
    Not(Box<Expr>),
    Negate(Box<Expr>),
    Plus(Box<Expr>),
    IsNull(Box<Expr>),
    Binary(Operator, Box<Expr>, Box<Expr>),
    Comparisons(Box<Expr>, Vec<(Operator, Expr)>),
    Case {
        input: Option<Box<Expr>>,
        whens: Vec<(Expr, Expr)>,
        otherwise: Option<Box<Expr>>,
    },
    Call(&'static Function, Vec<Expr>),
    /// The item is in the slot after the row.
    Comprehension {
        list: Box<Expr>,
        test: Option<Box<Expr>>,
        result: Option<Box<Expr>>,
    },
    Quantified {
        quantifier: Quantifier,
        list: Box<Expr>,
        test: Box<Expr>,
    },
    /// Whether the pattern matches at least once.
    Pattern(Box<Pattern>),
    PatternComprehension {
        pattern: Box<Pattern>,
        result: Box<Expr>,
    },
    /// Whether the steps produce at least one row.
    Exists(Vec<Vec<Step>>),
}

/// What is known about the type of an expression before it runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// Anything, which includes null.
    Any,
    Boolean,
    Integer,
    Float,
    Text,
    List,
    /// The list that a variable-length pattern makes.
    Relationships,
    Map,
    Node,
    Relationship,
    Path,
}

impl Kind {
    pub(crate) fn can_be(self, kinds: &[Kind]) -> bool {
        self == Self::Any || kinds.contains(&self)
    }

    pub(crate) fn of(value: &Value) -> Self {
        match value {
            Value::Boolean(_) => Self::Boolean,
            Value::Integer(_) => Self::Integer,
            Value::Float(_) => Self::Float,
            Value::String(_) => Self::Text,
            Value::List(_) => Self::List,
            Value::Map(_) => Self::Map,
            Value::Node(_) => Self::Node,
            Value::Relationship(_) => Self::Relationship,
            Value::Path(_) => Self::Path,
            _ => Self::Any,
        }
    }
}

const LISTS: [Kind; 2] = [Kind::List, Kind::Relationships];

/// What a pattern is planned for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Purpose {
    Match,
    /// A test in an expression, which cannot introduce variables.
    Test,
    Comprehension,
    Create,
    Merge,
}

#[derive(Debug, Clone)]
struct Binding {
    /// `None` for a part of a pattern that has no name.
    name: Option<String>,
    kind: Kind,
}

/// The procedures by their names.
pub(crate) type Procedures = BTreeMap<String, Arc<Procedure>>;

struct Planner<'a> {
    text: &'a str,
    procedures: &'a Procedures,
    scope: Vec<Binding>,
    /// Slots that exist but have no value yet.
    unready: Range<usize>,
    /// The slots that were read since this was last emptied.
    used: Vec<usize>,
    /// The steps that unwind a slot which nothing has read since, each with the slot.
    unwound: Vec<(usize, usize)>,
    parameters: Vec<String>,
    writes: bool,
    in_subquery: bool,
    /// The level of the expression that is being planned.
    level: usize,
    deepest: usize,
    steps: usize,
    relationships: usize,
    /// The parts of all patterns.
    parts: usize,
}

pub(crate) fn plan(
    query: &ast::Query,
    mode: Mode,
    text: &str,
    procedures: &Procedures,
) -> Result<Plan> {
    let mut planner = Planner {
        text,
        procedures,
        scope: Vec::new(),
        unready: 0..0,
        used: Vec::new(),
        unwound: Vec::new(),
        parameters: Vec::new(),
        writes: false,
        in_subquery: false,
        level: 0,
        deepest: 0,
        steps: 0,
        relationships: 0,
        parts: 0,
    };
    let (columns, parts) = if let [clauses] = &query.parts[..]
        && let [Clause::Call(call)] = &clauses[..]
    {
        let mut steps = Vec::new();
        let columns = planner.procedure(call, true, &mut steps)?;
        (columns, vec![steps])
    } else {
        planner.query(query)?
    };
    Ok(Plan {
        mode,
        columns,
        parts,
        distinct: !query.union_all && query.parts.len() > 1,
        writes: planner.writes && mode != Mode::Explain,
        parameters: planner.parameters,
        depth: planner.deepest + planner.steps + planner.relationships + planner.parts,
        number: NUMBERS.fetch_add(1, Ordering::Relaxed),
    })
}

impl Planner<'_> {
    fn query(&mut self, query: &ast::Query) -> Result<(Vec<String>, Vec<Vec<Step>>)> {
        let outer = self.scope.clone();
        let mut columns: Option<Vec<String>> = None;
        let mut parts = Vec::new();
        for part in &query.parts {
            self.scope.clone_from(&outer);
            let (names, steps) = self.part(part)?;
            if *columns.get_or_insert_with(|| names.clone()) != names {
                let message = "the parts of a UNION need the same column names";
                return Err(rejected("DifferentColumnsInUnion", message));
            }
            parts.push(steps);
        }
        self.scope = outer;
        Ok((columns.unwrap_or_default(), parts))
    }

    fn part(&mut self, clauses: &[Clause]) -> Result<(Vec<String>, Vec<Step>)> {
        let mut steps = Vec::new();
        let mut columns = Vec::new();
        for (i, clause) in clauses.iter().enumerate() {
            let is_last = i + 1 == clauses.len();
            if matches!(clause, Clause::Return(_)) && !is_last {
                let message = "RETURN has to be the last clause";
                return Err(rejected("InvalidClauseComposition", message));
            }
            let ends = matches!(
                clause,
                Clause::Return(_)
                    | Clause::Create(_)
                    | Clause::Merge { .. }
                    | Clause::Set(_)
                    | Clause::Remove(_)
                    | Clause::Delete { .. }
            );
            if is_last && !ends && !self.in_subquery {
                let message = "the query has to end with RETURN or with a change";
                return Err(rejected("InvalidClauseComposition", message));
            }
            self.clause(clause, &mut steps, &mut columns)?;
        }
        self.drop_slots(&mut steps);
        self.steps += steps.len();
        Ok((columns, steps))
    }

    /// Nothing can read the slots of the rows after this, so what was only unwound needs
    /// no copies.
    fn drop_slots(&mut self, steps: &mut [Step]) {
        // The slots outside of a subquery stay.
        if self.in_subquery {
            return;
        }
        for (step, _) in self.unwound.drain(..) {
            if let Some(Step::Unwind { last, .. }) = steps.get_mut(step) {
                *last = true;
            }
        }
    }

    fn clause(
        &mut self,
        clause: &Clause,
        steps: &mut Vec<Step>,
        columns: &mut Vec<String>,
    ) -> Result<()> {
        let reads = matches!(
            clause,
            Clause::Match { .. }
                | Clause::Unwind { .. }
                | Clause::With(_)
                | Clause::Return(_)
                | Clause::Call(_)
        );
        if !reads {
            if self.in_subquery {
                let message = "EXISTS cannot change the graph";
                return Err(rejected("InvalidClauseComposition", message));
            }
            self.writes = true;
        }
        match clause {
            Clause::Match {
                optional,
                paths,
                filter,
            } => {
                let mut pattern = self.pattern(paths, Purpose::Match)?;
                if let Some(filter) = filter {
                    self.tests(filter, &mut pattern.tests)?;
                }
                steps.push(Step::Match {
                    pattern,
                    optional: *optional,
                });
            }
            Clause::Unwind { list, name } => {
                let (list, _) = self.expr(list)?;
                self.declare(name, Kind::Any)?;
                if let Expr::Slot(slot) = list
                    && !self.in_subquery
                {
                    self.unwound.push((steps.len(), slot));
                }
                steps.push(Step::Unwind { list, last: false });
            }
            Clause::Create(paths) => {
                steps.push(Step::Create(self.pattern(paths, Purpose::Create)?));
            }
            Clause::Merge {
                path,
                on_create,
                on_match,
            } => {
                let pattern = self.pattern(std::slice::from_ref(path), Purpose::Merge)?;
                let on_create = self.changes(on_create)?;
                let on_match = self.changes(on_match)?;
                steps.push(Step::Merge {
                    pattern,
                    on_create,
                    on_match,
                });
            }
            Clause::Set(changes) | Clause::Remove(changes) => {
                steps.push(Step::Change(self.changes(changes)?));
            }
            Clause::Delete { detach, targets } => {
                let targets = targets.iter().map(|target| {
                    let (expr, kind) = self.expr(target)?;
                    let wrong = matches!(target, ast::Expr::HasLabels(..));
                    if wrong {
                        return Err(rejected("InvalidDelete", "use REMOVE to take a label away"));
                    }
                    if !kind.can_be(&[Kind::Node, Kind::Relationship, Kind::Path]) {
                        let message = "only nodes, relationships and paths can be deleted";
                        return Err(rejected("InvalidArgumentType", message));
                    }
                    Ok(expr)
                });
                let targets = targets.collect::<Result<_>>()?;
                steps.push(Step::Delete {
                    detach: *detach,
                    targets,
                });
            }
            Clause::With(projection) => {
                self.projection(projection, true, steps)?;
            }
            Clause::Return(projection) => *columns = self.projection(projection, false, steps)?,
            Clause::Call(call) => {
                self.procedure(call, false, steps)?;
            }
        }
        Ok(())
    }

    /// Returns the names of the results. A call that is `alone` is a whole query,
    /// which can leave more out than one between other clauses.
    fn procedure(
        &mut self,
        call: &ast::Call,
        alone: bool,
        steps: &mut Vec<Step>,
    ) -> Result<Vec<String>> {
        let ast::Call {
            name,
            arguments,
            yields,
            everything,
            filter,
            at,
        } = call;
        let procedure = self.procedures.get(name).cloned().ok_or_else(|| {
            let mut error = rejected(
                "ProcedureNotFound",
                format!("there is no procedure `{name}`"),
            );
            if let Error::Query(error) = &mut error {
                error.kind = ErrorKind::Procedure;
            }
            locate(error, self.text, at.0)
        })?;
        let mut planned = Vec::new();
        if let Some(arguments) = arguments {
            if arguments.len() != procedure.inputs.len() {
                return Err(locate(wrong_count(name), self.text, at.0));
            }
            for (argument, field) in arguments.iter().zip(&procedure.inputs) {
                let (expr, kind) = self.expr(argument)?;
                if !field.accepts(kind) {
                    let message = format!("`{}` of `{name}` has another type", field.name);
                    return Err(locate(
                        rejected("InvalidArgumentType", message),
                        self.text,
                        at.0,
                    ));
                }
                planned.push(expr);
            }
        } else if alone {
            for field in &procedure.inputs {
                planned.push(self.expr(&ast::Expr::Parameter(field.name.clone()))?.0);
            }
        } else {
            let message = format!("inside a query, `{name}` needs its arguments in brackets");
            return Err(rejected("InvalidArgumentPassingMode", message));
        }
        let names = || procedure.outputs.iter().map(|field| field.name.clone());
        let yields = match yields {
            Some(yields) => yields.clone(),
            None if *everything && !alone => {
                let message = "inside a query, YIELD needs the names of the results";
                return Err(rejected("UnexpectedSyntax", message));
            }
            None if !alone && !procedure.outputs.is_empty() => {
                let message = format!("the results of `{name}` need a YIELD");
                return Err(rejected("UndefinedVariable", message));
            }
            None => names().zip(names()).collect(),
        };
        let mut results = Vec::new();
        for (result, variable) in &yields {
            let place = names().position(|name| name == *result);
            results.push(place.ok_or_else(|| undefined(result))?);
            self.declare(variable, Kind::Any)?;
        }
        steps.push(Step::Call {
            procedure,
            arguments: planned,
            results,
        });
        if let Some(filter) = filter {
            steps.push(Step::Filter(self.condition(filter)?));
        }
        Ok(yields.into_iter().map(|(_, variable)| variable).collect())
    }

    // Variables

    /// The slot of a variable that something reads.
    fn find(&mut self, name: &str) -> Option<usize> {
        let slot = self
            .scope
            .iter()
            .rposition(|b| b.name.as_deref() == Some(name))?;
        self.unwound.retain(|(_, unwound)| *unwound != slot);
        (!self.unready.contains(&slot)).then_some(slot)
    }

    fn declare(&mut self, name: &str, kind: Kind) -> Result<usize> {
        if self.scope.iter().any(|b| b.name.as_deref() == Some(name)) {
            return Err(already_bound(name));
        }
        Ok(self.push(Some(name.to_owned()), kind))
    }

    fn push(&mut self, name: Option<String>, kind: Kind) -> usize {
        self.scope.push(Binding { name, kind });
        self.scope.len() - 1
    }

    // Patterns

    fn pattern(&mut self, paths: &[ast::Path], purpose: Purpose) -> Result<Pattern> {
        let old = self.scope.len();
        let mut pattern = Pattern {
            nodes: Vec::new(),
            relationships: Vec::new(),
            paths: Vec::new(),
            tests: Vec::new(),
            width: 0,
            unnamed: Vec::new(),
        };
        let mut node_properties = Vec::new();
        let mut relationship_properties = Vec::new();
        for path in paths {
            let slot = path
                .name
                .as_ref()
                .map(|name| self.declare(name, Kind::Path))
                .transpose()?;
            let alone = path.relationships.is_empty();
            let mut last = None;
            let mut relationships = Vec::new();
            for (i, node) in path.nodes.iter().enumerate() {
                if let (Some(from), Some(relationship)) = (
                    last,
                    i.checked_sub(1).and_then(|i| path.relationships.get(i)),
                ) {
                    // The node comes first, as a relationship needs both of its ends.
                    let to = self.node(node, purpose, alone, old, &mut pattern)?;
                    let at = self.relationship(relationship, purpose, old, &mut pattern)?;
                    pattern.relationships[at].from = from;
                    pattern.relationships[at].to = to;
                    node_properties.push((to, node.properties.as_ref()));
                    relationship_properties.push((at, relationship.properties.as_ref()));
                    relationships.push(at);
                    last = Some(to);
                } else {
                    let at = self.node(node, purpose, alone, old, &mut pattern)?;
                    node_properties.push((at, node.properties.as_ref()));
                    last = Some(at);
                }
            }
            self.parts += 1;
            pattern.paths.push(PathPattern {
                slot,
                first: last_first(&pattern, &relationships, last),
                relationships,
            });
        }
        pattern.width = self.scope.len();
        pattern.unnamed = (old..pattern.width)
            .filter(|slot| self.scope[*slot].name.is_none())
            .collect();
        let creates = matches!(purpose, Purpose::Create | Purpose::Merge);
        for (at, properties) in node_properties {
            let Some(properties) = properties else {
                continue;
            };
            let slot = pattern.nodes[at].slot;
            if purpose != Purpose::Create {
                self.property_tests(slot, properties, &mut pattern.tests)?;
            }
            if creates {
                self.unready = slot..pattern.width;
                let expr = self.expr(properties);
                self.unready = 0..0;
                pattern.nodes[at].properties = Some(expr?.0);
            }
        }
        for (at, properties) in relationship_properties {
            let Some(properties) = properties else {
                continue;
            };
            let RelationshipPattern { slot, length, .. } = pattern.relationships[at];
            if purpose != Purpose::Create && length.is_none() {
                self.property_tests(slot, properties, &mut pattern.tests)?;
            }
            if creates || length.is_some() {
                check_pattern_parameter(properties, purpose)?;
                pattern.relationships[at].properties = Some(self.expr(properties)?.0);
            }
        }
        Ok(pattern)
    }

    fn node(
        &mut self,
        node: &ast::Node,
        purpose: Purpose,
        alone: bool,
        old: usize,
        pattern: &mut Pattern,
    ) -> Result<usize> {
        let labels = node.labels.clone();
        let mut new = NodePattern {
            name: node.name.clone(),
            slot: 0,
            bound: false,
            labels,
            properties: None,
        };
        let known = node
            .name
            .as_deref()
            .and_then(|name| Some((name, self.find(name)?)));
        if let Some((name, slot)) = known {
            self.used.push(slot);
            if !self.scope[slot].kind.can_be(&[Kind::Node]) {
                return Err(self.conflict(name, slot, old, pattern));
            }
            let creates = matches!(purpose, Purpose::Create | Purpose::Merge);
            let says_more = alone || !node.labels.is_empty() || node.properties.is_some();
            if creates && says_more {
                return Err(already_bound(name));
            }
            if let Some(at) = pattern.nodes.iter().position(|n| n.slot == slot) {
                pattern.nodes[at].labels.extend(new.labels);
                return Ok(at);
            }
            new.slot = slot;
            new.bound = slot < old;
        } else {
            if let (Purpose::Test, Some(name)) = (purpose, &node.name) {
                return Err(undefined(name));
            }
            new.slot = self.push(node.name.clone(), Kind::Node);
        }
        pattern.nodes.push(new);
        Ok(pattern.nodes.len() - 1)
    }

    fn relationship(
        &mut self,
        relationship: &ast::Relationship,
        purpose: Purpose,
        old: usize,
        pattern: &mut Pattern,
    ) -> Result<usize> {
        self.relationships += 1;
        let ast::Relationship {
            name,
            types,
            direction,
            length,
            ..
        } = relationship;
        let known = name
            .as_deref()
            .and_then(|name| Some((name, self.find(name)?)));
        if let (Some((name, _)), Purpose::Create | Purpose::Merge) = (known, purpose) {
            return Err(already_bound(name));
        }
        if matches!(purpose, Purpose::Create | Purpose::Merge) {
            if length.is_some() {
                let message = "a variable-length relationship cannot be created";
                return Err(rejected("CreatingVarLength", message));
            }
            if types.len() != 1 {
                let message = "a new relationship needs exactly one type";
                return Err(rejected("NoSingleRelationshipType", message));
            }
            if purpose == Purpose::Create && *direction == Direction::Both {
                let message = "a new relationship needs a direction";
                return Err(rejected("RequiresDirectedRelationship", message));
            }
        }
        let kind = if length.is_some() {
            Kind::Relationships
        } else {
            Kind::Relationship
        };
        let mut new = RelationshipPattern {
            name: name.clone(),
            slot: 0,
            bound: false,
            types: types.clone(),
            direction: *direction,
            from: 0,
            to: 0,
            length: *length,
            properties: None,
        };
        if let Some((name, slot)) = known {
            self.used.push(slot);
            let known = self.scope[slot].kind;
            if !(known.can_be(&[kind]) || length.is_some() && known == Kind::List) {
                return Err(self.conflict(name, slot, old, pattern));
            }
            if slot >= old {
                let message = format!("`{name}` cannot be two relationships of one pattern");
                return Err(rejected("RelationshipUniquenessViolation", message));
            }
            new.slot = slot;
            new.bound = true;
        } else {
            if let (Purpose::Test, Some(name)) = (purpose, name) {
                return Err(undefined(name));
            }
            new.slot = self.push(name.clone(), kind);
        }
        pattern.relationships.push(new);
        Ok(pattern.relationships.len() - 1)
    }

    /// The error for a variable that already is something of another type.
    fn conflict(&self, name: &str, slot: usize, old: usize, pattern: &Pattern) -> Error {
        let is_done = pattern.paths.iter().any(|path| path.slot == Some(slot));
        // A path cannot be a part of itself.
        if self.scope[slot].kind == Kind::Path && slot >= old && !is_done {
            already_bound(name)
        } else {
            rejected(
                "VariableTypeConflict",
                format!("`{name}` is already something else"),
            )
        }
    }

    /// Turns `{a: 1, b: 2}` in a pattern into a condition for each property.
    fn property_tests(
        &mut self,
        slot: usize,
        properties: &ast::Expr,
        tests: &mut Vec<(Expr, Vec<usize>)>,
    ) -> Result<()> {
        let ast::Expr::Map(entries) = properties else {
            return check_pattern_parameter(properties, Purpose::Match);
        };
        for (name, value) in entries {
            self.used.clear();
            let (value, _) = self.expr(value)?;
            self.used.push(slot);
            let property = Expr::Property(Box::new(Expr::Slot(slot)), name.clone());
            let test = Expr::Binary(Operator::Equal, Box::new(property), Box::new(value));
            tests.push((test, std::mem::take(&mut self.used)));
        }
        Ok(())
    }

    /// Splits a condition at its ANDs, so that each part can be tested early.
    fn tests(&mut self, filter: &ast::Expr, tests: &mut Vec<(Expr, Vec<usize>)>) -> Result<()> {
        if let ast::Expr::Binary(Operator::And, a, b) = filter {
            self.tests(a, tests)?;
            return self.tests(b, tests);
        }
        self.used.clear();
        let test = self.condition(filter)?;
        tests.push((test, std::mem::take(&mut self.used)));
        Ok(())
    }

    fn changes(&mut self, changes: &[ast::Change]) -> Result<Vec<Change>> {
        changes
            .iter()
            .map(|change| {
                Ok(match change {
                    ast::Change::Property {
                        target,
                        name,
                        value,
                    } => Change::Property {
                        target: self.entity(target)?,
                        name: name.clone(),
                        value: self.expr(value)?.0,
                    },
                    ast::Change::Properties {
                        target,
                        value,
                        keep,
                    } => Change::Properties {
                        target: self.entity(target)?,
                        value: self.expr(value)?.0,
                        keep: *keep,
                    },
                    ast::Change::AddLabels { target, labels } => Change::AddLabels {
                        target: self.entity(target)?,
                        labels: labels.clone(),
                    },
                    ast::Change::RemoveLabels { target, labels } => Change::RemoveLabels {
                        target: self.entity(target)?,
                        labels: labels.clone(),
                    },
                })
            })
            .collect()
    }

    fn entity(&mut self, target: &ast::Expr) -> Result<Expr> {
        let (expr, kind) = self.expr(target)?;
        if kind.can_be(&[Kind::Node, Kind::Relationship]) {
            Ok(expr)
        } else {
            let message = "only nodes and relationships can be changed";
            Err(rejected("InvalidArgumentType", message))
        }
    }

    // Projections

    fn projection(
        &mut self,
        projection: &ast::Projection,
        is_with: bool,
        steps: &mut Vec<Step>,
    ) -> Result<Vec<String>> {
        let items = self.items(projection, is_with)?;
        let grouped = items.iter().any(|item| has_aggregate(&item.expr));
        let old = self.scope.len();
        let mut exprs = Vec::new();
        let mut bindings = Vec::new();
        if grouped {
            self.group(&items, steps, &mut exprs, &mut bindings)?;
        } else {
            for item in &items {
                let (expr, kind) = self.expr(&item.expr)?;
                exprs.push(expr);
                bindings.push(Binding {
                    name: Some(item.name.clone()),
                    kind,
                });
            }
        }

        let ast::Projection {
            distinct,
            order,
            skip,
            limit,
            filter,
            ..
        } = projection;
        // The old variables stay visible until the end, unless their rows are gone.
        let one_to_one = !grouped && !distinct;
        let append = one_to_one && (!order.is_empty() || filter.is_some());
        if append {
            self.scope.extend(bindings.iter().cloned());
        } else {
            self.drop_slots(steps);
            self.scope.clone_from(&bindings);
        }
        steps.push(Step::Project { exprs, append });
        if *distinct {
            steps.push(Step::Distinct);
        }
        if !order.is_empty() {
            let has_keys = items.iter().any(|item| !has_aggregate(&item.expr));
            let keys = order.iter().map(|(key, descending)| {
                let mut planned = key.clone();
                if !one_to_one {
                    use_columns(&mut planned, &items, true);
                }
                let planned = self.expr(&planned).map_err(|error| match &error {
                    Error::Query(e) if grouped && e.code == "InvalidAggregation" => {
                        let message = "ORDER BY can only use an aggregate that is a column too";
                        rejected("UndefinedVariable", message)
                    }
                    _ if grouped && has_keys && has_aggregate(key) => ambiguous(error, "ORDER BY"),
                    _ => error,
                })?;
                Ok((planned.0, *descending))
            });
            steps.push(Step::Sort(keys.collect::<Result<_>>()?));
        }
        if let Some(skip) = skip {
            steps.push(Step::Skip(self.row_count(skip)?));
        }
        if let Some(limit) = limit {
            steps.push(Step::Limit(self.row_count(limit)?));
        }
        if let Some(filter) = filter {
            let mut filter = filter.clone();
            if !one_to_one {
                use_columns(&mut filter, &items, true);
            }
            steps.push(Step::Filter(self.condition(&filter)?));
        }
        if append {
            self.drop_slots(steps);
            steps.push(Step::Cut(old));
        }
        self.scope = bindings;
        let nameless = projection.items.iter().find(|item| {
            is_with && !item.has_alias && !matches!(item.expr, ast::Expr::Variable(..))
        });
        if let Some(item) = nameless {
            let message = format!("`{}` needs a name: add AS and a name", item.name);
            return Err(rejected("NoExpressionAlias", message));
        }
        Ok(items.into_iter().map(|item| item.name).collect())
    }

    /// The items of a projection with `*` written out.
    fn items(&self, projection: &ast::Projection, is_with: bool) -> Result<Vec<ast::Item>> {
        let mut items = Vec::new();
        if projection.everything {
            for name in self.scope.iter().filter_map(|b| b.name.clone()) {
                let expr = ast::Expr::Variable(name.clone(), ast::At(0));
                items.push(ast::Item {
                    expr,
                    name,
                    has_alias: false,
                });
            }
            if items.is_empty() && !is_with {
                let message = "there are no variables that `*` could stand for";
                return Err(rejected("NoVariablesInScope", message));
            }
        }
        items.extend(projection.items.iter().cloned());
        for (i, item) in items.iter().enumerate() {
            if items[..i].iter().any(|other| other.name == item.name) {
                let message = format!("two columns have the name `{}`", item.name);
                return Err(rejected("ColumnNameConflict", message));
            }
        }
        Ok(items)
    }

    fn group(
        &mut self,
        items: &[ast::Item],
        steps: &mut Vec<Step>,
        exprs: &mut Vec<Expr>,
        bindings: &mut Vec<Binding>,
    ) -> Result<()> {
        let mut keys = Vec::new();
        let mut names = Vec::new();
        let mut group_scope = Vec::new();
        for item in items.iter().filter(|item| !has_aggregate(&item.expr)) {
            let (expr, kind) = self.expr(&item.expr)?;
            let name = format!("\0key{}", keys.len());
            if is_simple_key(&item.expr) {
                names.push((item.expr.clone(), name.clone()));
            }
            group_scope.push(Binding {
                name: Some(name),
                kind,
            });
            keys.push(expr);
        }
        let mut aggregates = Vec::new();
        let mut rewritten = Vec::new();
        let mut key = 0;
        for item in items {
            let mut expr = item.expr.clone();
            if has_aggregate(&item.expr) {
                self.regroup(&mut expr, &names, &mut aggregates)?;
            } else {
                expr = ast::Expr::Variable(format!("\0key{key}"), ast::At(0));
                key += 1;
            }
            rewritten.push(expr);
        }
        for (i, aggregate) in aggregates.iter().enumerate() {
            let Aggregate { kind, .. } = aggregate;
            let kind = match kind {
                AggregateKind::Count => Kind::Integer,
                AggregateKind::Collect => Kind::List,
                _ => Kind::Any,
            };
            group_scope.push(Binding {
                name: Some(format!("\0aggregate{i}")),
                kind,
            });
        }
        self.drop_slots(steps);
        let outer = std::mem::replace(&mut self.scope, group_scope);
        for (item, expr) in items.iter().zip(&rewritten) {
            let (expr, kind) = self
                .expr(expr)
                .map_err(|error| ambiguous(error, &item.name))?;
            exprs.push(expr);
            bindings.push(Binding {
                name: Some(item.name.clone()),
                kind,
            });
        }
        self.scope = outer;
        steps.push(Step::Group { keys, aggregates });
        Ok(())
    }

    /// Replaces keys and aggregates by variables that stand for their values.
    fn regroup(
        &mut self,
        expr: &mut ast::Expr,
        keys: &[(ast::Expr, String)],
        aggregates: &mut Vec<Aggregate>,
    ) -> Result<()> {
        if let Some((_, name)) = keys.iter().find(|(key, _)| key == expr) {
            *expr = ast::Expr::Variable(name.clone(), ast::At(0));
            return Ok(());
        }
        let aggregate = match &*expr {
            ast::Expr::CountAll => Some(Aggregate {
                kind: AggregateKind::Count,
                distinct: false,
                argument: None,
                extra: None,
            }),
            ast::Expr::Call {
                name,
                distinct,
                arguments,
                ..
            } => match AggregateKind::find(name) {
                Some(kind) => Some(self.aggregate(name, kind, *distinct, arguments)?),
                None => None,
            },
            _ => None,
        };
        if let Some(aggregate) = aggregate {
            let name = format!("\0aggregate{}", aggregates.len());
            aggregates.push(aggregate);
            *expr = ast::Expr::Variable(name, ast::At(0));
            return Ok(());
        }
        // Inside these, the name can mean something else than the key does.
        let local = match &*expr {
            ast::Expr::Comprehension {
                name, test, result, ..
            } => {
                if test.iter().chain(result).any(|e| has_aggregate(e)) {
                    return Err(misplaced_aggregate(name));
                }
                Some(name.clone())
            }
            ast::Expr::Quantified { name, .. } => Some(name.clone()),
            _ => None,
        };
        let visible: Vec<_> = keys
            .iter()
            .filter(
                |(key, _)| !matches!((key, &local), (ast::Expr::Variable(k, _), Some(l)) if k == l),
            )
            .cloned()
            .collect();
        let mut result = Ok(());
        expr.children(&mut |child| {
            if result.is_ok() {
                result = self.regroup(child, &visible, aggregates);
            }
        });
        result
    }

    fn aggregate(
        &mut self,
        name: &str,
        kind: AggregateKind,
        distinct: bool,
        arguments: &[ast::Expr],
    ) -> Result<Aggregate> {
        if arguments.iter().any(has_aggregate) {
            let message = "an aggregate cannot contain another one";
            return Err(rejected("NestedAggregation", message));
        }
        if arguments
            .iter()
            .any(|argument| contains_call(argument, &|name| name == "rand"))
        {
            let message = "an aggregate needs a value that stays the same, not `rand()`";
            return Err(rejected("NonConstantExpression", message));
        }
        let wanted = match kind {
            AggregateKind::PercentileContinuous | AggregateKind::PercentileDiscrete => 2,
            _ => 1,
        };
        if arguments.len() != wanted {
            return Err(wrong_count(name));
        }
        let mut arguments = arguments.iter();
        let mut next = || {
            arguments
                .next()
                .map(|a| Ok::<_, Error>(self.expr(a)?.0))
                .transpose()
        };
        Ok(Aggregate {
            kind,
            distinct,
            argument: next()?,
            extra: next()?,
        })
    }

    fn row_count(&mut self, expr: &ast::Expr) -> Result<Expr> {
        let scope = std::mem::take(&mut self.scope);
        let result = self.expr(expr);
        self.scope = scope;
        let (expr, kind) = result.map_err(|error| match &error {
            Error::Query(e) if e.code == "UndefinedVariable" => {
                let message = "SKIP and LIMIT cannot depend on the rows";
                rejected("NonConstantExpression", message)
            }
            _ => error,
        })?;
        match &expr {
            Expr::Constant(Value::Integer(count)) if *count < 0 => {
                let message = "SKIP and LIMIT cannot be negative";
                Err(rejected("NegativeIntegerArgument", message))
            }
            _ if !kind.can_be(&[Kind::Integer]) => Err(rejected(
                "InvalidArgumentType",
                "SKIP and LIMIT need an integer",
            )),
            _ => Ok(expr),
        }
    }

    // Expressions

    /// An expression that decides about rows. Only here a pattern is allowed.
    fn condition(&mut self, expr: &ast::Expr) -> Result<Expr> {
        self.one_deeper(|planner| planner.condition_at_level(expr))
    }

    fn condition_at_level(&mut self, expr: &ast::Expr) -> Result<Expr> {
        Ok(match expr {
            ast::Expr::Pattern(path) => {
                let outer = self.scope.len();
                let pattern = self.pattern(std::slice::from_ref(&**path), Purpose::Test);
                self.scope.truncate(outer);
                Expr::Pattern(Box::new(pattern?))
            }
            ast::Expr::Not(inner) => Expr::Not(Box::new(self.condition(inner)?)),
            ast::Expr::Binary(o @ (Operator::And | Operator::Or | Operator::Xor), a, b) => {
                Expr::Binary(
                    *o,
                    Box::new(self.condition(a)?),
                    Box::new(self.condition(b)?),
                )
            }
            _ => self.boolean(expr)?,
        })
    }

    fn boolean(&mut self, expr: &ast::Expr) -> Result<Expr> {
        let (expr, kind) = self.expr(expr)?;
        if kind.can_be(&[Kind::Boolean]) {
            Ok(expr)
        } else {
            let message = "expected a condition that is true or false";
            Err(rejected("InvalidArgumentType", message))
        }
    }

    fn boxed(&mut self, expr: &ast::Expr) -> Result<Box<Expr>> {
        Ok(Box::new(self.expr(expr)?.0))
    }

    fn all(&mut self, exprs: &[ast::Expr]) -> Result<Vec<Expr>> {
        exprs.iter().map(|expr| Ok(self.expr(expr)?.0)).collect()
    }

    /// Plans `plan` with one more variable, which is gone afterwards.
    fn with_local<T>(
        &mut self,
        name: &str,
        kind: Kind,
        plan: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        self.push(Some(name.to_owned()), kind);
        let result = plan(self);
        self.scope.pop();
        result
    }

    fn expr(&mut self, expr: &ast::Expr) -> Result<(Expr, Kind)> {
        self.one_deeper(|planner| planner.expr_at_level(expr))
    }

    /// Plans what takes one more level of the stack when it runs.
    fn one_deeper<T>(&mut self, plan: impl FnOnce(&mut Self) -> T) -> T {
        self.level += 1;
        self.deepest = self.deepest.max(self.level);
        let planned = plan(self);
        self.level -= 1;
        planned
    }

    #[allow(
        clippy::too_many_lines,
        reason = "one short arm for each kind of expression"
    )]
    fn expr_at_level(&mut self, expr: &ast::Expr) -> Result<(Expr, Kind)> {
        Ok(match expr {
            ast::Expr::Literal(value) => (Expr::Constant(value.clone()), Kind::of(value)),
            ast::Expr::Parameter(name) => {
                if !self.parameters.contains(name) {
                    self.parameters.push(name.clone());
                }
                (Expr::Parameter(name.clone()), Kind::Any)
            }
            ast::Expr::Variable(name, at) => {
                let slot = self
                    .find(name)
                    .ok_or_else(|| locate(undefined(name), self.text, at.0))?;
                self.used.push(slot);
                (Expr::Slot(slot), self.scope[slot].kind)
            }
            ast::Expr::List(items) => (Expr::List(self.all(items)?), Kind::List),
            ast::Expr::Map(entries) => {
                let entries = entries
                    .iter()
                    .map(|(k, v)| Ok((k.clone(), self.expr(v)?.0)));
                (Expr::Map(entries.collect::<Result<_>>()?), Kind::Map)
            }
            ast::Expr::Property(inner, name) => {
                let (inner, kind) = self.expr(inner)?;
                if !kind.can_be(&[Kind::Node, Kind::Relationship, Kind::Map]) {
                    let message = format!("only a node, relationship or map can have `{name}`");
                    let mut error = rejected("InvalidArgumentType", message);
                    // openCypher calls it a wrong type only for values that are not part
                    // of the graph.
                    if let (Error::Query(error), false) =
                        (&mut error, matches!(kind, Kind::Path | Kind::Relationships))
                    {
                        error.kind = ErrorKind::Type;
                    }
                    return Err(error);
                }
                (Expr::Property(Box::new(inner), name.clone()), Kind::Any)
            }
            ast::Expr::Index(inner, index) => (
                Expr::Index(self.boxed(inner)?, self.boxed(index)?),
                Kind::Any,
            ),
            ast::Expr::Slice(list, from, to) => {
                let list = self.boxed(list)?;
                let from = from.as_ref().map(|e| self.boxed(e)).transpose()?;
                let to = to.as_ref().map(|e| self.boxed(e)).transpose()?;
                (Expr::Slice(list, from, to), Kind::Any)
            }
            ast::Expr::HasLabels(inner, labels) => {
                let (inner, kind) = self.expr(inner)?;
                if !kind.can_be(&[Kind::Node, Kind::Relationship]) {
                    let message = "only nodes and relationships have labels";
                    return Err(rejected("InvalidArgumentType", message));
                }
                (
                    Expr::HasLabels(Box::new(inner), labels.clone()),
                    Kind::Boolean,
                )
            }
            ast::Expr::Not(inner) => (Expr::Not(Box::new(self.boolean(inner)?)), Kind::Boolean),
            ast::Expr::Negate(inner) => match self.expr(inner)? {
                (Expr::Constant(Value::Integer(i)), kind) if i != i64::MIN => {
                    (Expr::Constant(Value::Integer(-i)), kind)
                }
                (Expr::Constant(Value::Float(x)), kind) => (Expr::Constant(Value::Float(-x)), kind),
                (inner, kind) => (Expr::Negate(Box::new(inner)), kind),
            },
            ast::Expr::Plus(inner) => {
                let (inner, kind) = self.expr(inner)?;
                (Expr::Plus(Box::new(inner)), kind)
            }
            ast::Expr::IsNull(inner) => (Expr::IsNull(self.boxed(inner)?), Kind::Boolean),
            ast::Expr::Binary(operator, a, b) => self.binary(*operator, a, b)?,
            ast::Expr::Comparisons(first, rest) => {
                let first = self.boxed(first)?;
                let rest = rest.iter().map(|(o, e)| Ok((*o, self.expr(e)?.0)));
                (
                    Expr::Comparisons(first, rest.collect::<Result<_>>()?),
                    Kind::Boolean,
                )
            }
            ast::Expr::Case {
                input,
                whens,
                otherwise,
            } => {
                let input = input.as_ref().map(|e| self.boxed(e)).transpose()?;
                let whens = whens
                    .iter()
                    .map(|(a, b)| Ok((self.expr(a)?.0, self.expr(b)?.0)));
                let whens = whens.collect::<Result<_>>()?;
                let otherwise = otherwise.as_ref().map(|e| self.boxed(e)).transpose()?;
                (
                    Expr::Case {
                        input,
                        whens,
                        otherwise,
                    },
                    Kind::Any,
                )
            }
            ast::Expr::CountAll => return Err(misplaced_aggregate("count(*)")),
            ast::Expr::Call {
                name,
                arguments,
                at,
                distinct,
            } => self
                .call(name, arguments, *distinct)
                .map_err(|e| locate(e, self.text, at.0))?,
            ast::Expr::Comprehension {
                name,
                list,
                test,
                result,
            } => {
                let kind = item_kind(list);
                let list = self.boxed(list)?;
                let (test, result) = self.with_local(name, kind, |p| {
                    let test = test
                        .as_ref()
                        .map(|e| p.condition(e).map(Box::new))
                        .transpose()?;
                    Ok((test, result.as_ref().map(|e| p.boxed(e)).transpose()?))
                })?;
                (Expr::Comprehension { list, test, result }, Kind::List)
            }
            ast::Expr::Quantified {
                quantifier,
                name,
                list,
                test,
            } => {
                let kind = item_kind(list);
                let list = self.boxed(list)?;
                let test = Box::new(self.with_local(name, kind, |p| p.condition(test))?);
                (
                    Expr::Quantified {
                        quantifier: *quantifier,
                        list,
                        test,
                    },
                    Kind::Boolean,
                )
            }
            ast::Expr::Pattern(_) => {
                let message = "a pattern is a condition; to get values, use `[pattern | value]`";
                return Err(rejected("UnexpectedSyntax", message));
            }
            ast::Expr::PatternComprehension { path, test, result } => {
                let outer = self.scope.len();
                let mut plan = || -> Result<_> {
                    let path = std::slice::from_ref(&**path);
                    let mut pattern = self.pattern(path, Purpose::Comprehension)?;
                    if let Some(test) = test {
                        // `tests` starts a new list of used slots; the outer one goes on.
                        let used = std::mem::take(&mut self.used);
                        self.tests(test, &mut pattern.tests)?;
                        self.used.splice(0..0, used);
                    }
                    Ok((pattern, self.boxed(result)?))
                };
                let planned = plan();
                self.scope.truncate(outer);
                let (pattern, result) = planned?;
                (
                    Expr::PatternComprehension {
                        pattern: Box::new(pattern),
                        result,
                    },
                    Kind::List,
                )
            }
            ast::Expr::Exists(query) => {
                let was_in_subquery = std::mem::replace(&mut self.in_subquery, true);
                let used = std::mem::take(&mut self.used);
                let planned = self.query(query);
                self.in_subquery = was_in_subquery;
                self.used = used;
                // The steps can read any variable, so they wait for all of them.
                self.used.extend(0..self.scope.len());
                (Expr::Exists(planned?.1), Kind::Boolean)
            }
        })
    }

    fn binary(&mut self, operator: Operator, a: &ast::Expr, b: &ast::Expr) -> Result<(Expr, Kind)> {
        if matches!(operator, Operator::And | Operator::Or | Operator::Xor) {
            let (a, b) = (Box::new(self.boolean(a)?), Box::new(self.boolean(b)?));
            return Ok((Expr::Binary(operator, a, b), Kind::Boolean));
        }
        let ((a, left), (b, right)) = (self.expr(a)?, self.expr(b)?);
        let numbers = [Kind::Integer, Kind::Float];
        let kind = match operator {
            Operator::Subtract
            | Operator::Multiply
            | Operator::Divide
            | Operator::Remainder
            | Operator::Power
                if !(left.can_be(&numbers) && right.can_be(&numbers)) =>
            {
                return Err(rejected(
                    "InvalidArgumentType",
                    "expected numbers to calculate with",
                ));
            }
            Operator::In if !right.can_be(&LISTS) => {
                return Err(rejected(
                    "InvalidArgumentType",
                    "IN needs a list on its right side",
                ));
            }
            Operator::Add | Operator::Subtract | Operator::Multiply | Operator::Remainder
                if left == Kind::Integer && right == Kind::Integer =>
            {
                Kind::Integer
            }
            Operator::Add
            | Operator::Subtract
            | Operator::Multiply
            | Operator::Divide
            | Operator::Remainder
            | Operator::Power => Kind::Any,
            _ => Kind::Boolean,
        };
        Ok((Expr::Binary(operator, Box::new(a), Box::new(b)), kind))
    }

    fn call(
        &mut self,
        name: &str,
        arguments: &[ast::Expr],
        distinct: bool,
    ) -> Result<(Expr, Kind)> {
        if AggregateKind::find(name).is_some() {
            return Err(misplaced_aggregate(name));
        }
        if name.eq_ignore_ascii_case("exists")
            && let [argument] = arguments
        {
            if matches!(argument, ast::Expr::Pattern(_)) {
                return Ok((self.condition(argument)?, Kind::Boolean));
            }
            let is_null = Expr::IsNull(self.boxed(argument)?);
            return Ok((Expr::Not(Box::new(is_null)), Kind::Boolean));
        }
        let function = functions::find(name)
            .ok_or_else(|| rejected("UnknownFunction", format!("there is no function `{name}`")))?;
        if distinct {
            let message = format!("DISTINCT is for aggregates, and `{name}` is not one");
            return Err(rejected("UnexpectedSyntax", message));
        }
        if !function.arguments.contains(&arguments.len()) {
            return Err(wrong_count(name));
        }
        let mut planned = Vec::new();
        for (i, argument) in arguments.iter().enumerate() {
            let (expr, kind) = self.expr(argument)?;
            if i == 0 && !function.takes.is_empty() && !kind.can_be(function.takes) {
                let message = format!("`{name}` does not take a value of this type");
                return Err(rejected("InvalidArgumentType", message));
            }
            planned.push(expr);
        }
        Ok((Expr::Call(function, planned), function.returns))
    }
}

/// The node that a path starts at: the first end of its first relationship.
fn last_first(pattern: &Pattern, relationships: &[usize], last: Option<usize>) -> usize {
    relationships
        .first()
        .map_or(last.unwrap_or(0), |r| pattern.relationships[*r].from)
}

fn check_pattern_parameter(properties: &ast::Expr, purpose: Purpose) -> Result<()> {
    if purpose != Purpose::Create && matches!(properties, ast::Expr::Parameter(_)) {
        let message = "a pattern that is searched needs its property names in the query";
        return Err(rejected("InvalidParameterUse", message));
    }
    Ok(())
}

fn has_aggregate(expr: &ast::Expr) -> bool {
    contains_call(expr, &|name| AggregateKind::find(name).is_some())
}

/// Whether a function that `wanted` accepts is called. `count(*)` counts as `count`.
fn contains_call(expr: &ast::Expr, wanted: &dyn Fn(&str) -> bool) -> bool {
    fn search(expr: &mut ast::Expr, wanted: &dyn Fn(&str) -> bool) -> bool {
        let mut found = match expr {
            ast::Expr::CountAll => wanted("count"),
            ast::Expr::Call { name, .. } => wanted(&name.to_ascii_lowercase()),
            _ => false,
        };
        expr.children(&mut |child| found = found || search(child, wanted));
        found
    }
    search(&mut expr.clone(), wanted)
}

/// Replaces expressions that are already a column by that column. Inside a larger
/// expression, openCypher only allows that for simple keys and for aggregates.
fn use_columns(expr: &mut ast::Expr, items: &[ast::Item], is_whole: bool) {
    let column = items.iter().find(|item| {
        let usable = is_whole || is_simple_key(&item.expr) || has_aggregate(&item.expr);
        usable && item.expr == *expr
    });
    if let Some(item) = column {
        *expr = ast::Expr::Variable(item.name.clone(), ast::At(0));
    } else {
        expr.children(&mut |child| use_columns(child, items, false));
    }
}

/// A variable, or a property of one.
fn is_simple_key(expr: &ast::Expr) -> bool {
    match expr {
        ast::Expr::Variable(..) => true,
        ast::Expr::Property(inner, _) => is_simple_key(inner),
        _ => false,
    }
}

/// The type of the items of a list that is written out, if they all have the same.
fn item_kind(list: &ast::Expr) -> Kind {
    let ast::Expr::List(items) = list else {
        return Kind::Any;
    };
    let mut kinds = items.iter().map(|item| match item {
        ast::Expr::Literal(value) => Kind::of(value),
        _ => Kind::Any,
    });
    let first = kinds.next().unwrap_or(Kind::Any);
    if kinds.all(|kind| kind == first) {
        first
    } else {
        Kind::Any
    }
}

/// In a group, a variable is undefined only because the rows are not grouped by it.
fn ambiguous(error: Error, name: &str) -> Error {
    match &error {
        Error::Query(e) if e.code == "UndefinedVariable" => {
            let message =
                format!("`{name}` mixes an aggregate with a value that is not a group key");
            rejected("AmbiguousAggregationExpression", message)
        }
        _ => error,
    }
}

fn undefined(name: &str) -> Error {
    rejected("UndefinedVariable", format!("`{name}` is not defined"))
}

fn already_bound(name: &str) -> Error {
    rejected(
        "VariableAlreadyBound",
        format!("`{name}` already has a value"),
    )
}

fn wrong_count(name: &str) -> Error {
    rejected(
        "InvalidNumberOfArguments",
        format!("`{name}` takes another number of arguments"),
    )
}

fn misplaced_aggregate(name: &str) -> Error {
    rejected(
        "InvalidAggregation",
        format!("`{name}` can only be used in WITH and RETURN"),
    )
}
