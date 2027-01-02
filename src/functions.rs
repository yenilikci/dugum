use std::collections::BTreeMap;
use std::hash::{BuildHasher, Hasher, RandomState};
use std::ops::RangeInclusive;

use crate::engine::{Engine, clock};
use crate::error::{Error, ErrorKind, Result, failed};
use crate::plan::Kind;
use crate::temporal::{self, Between, Type};
use crate::value::Value;

pub(crate) struct Function {
    pub(crate) name: &'static str,
    /// How many arguments it can have.
    pub(crate) arguments: RangeInclusive<usize>,
    /// The types that its first argument can have; empty if the type is checked
    /// only when the function runs.
    pub(crate) takes: &'static [Kind],
    pub(crate) returns: Kind,
    run: fn(&Engine<'_>, &[Value]) -> Result<Value>,
}

impl std::fmt::Debug for Function {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name)
    }
}

impl Function {
    pub(crate) fn call(&self, engine: &Engine<'_>, arguments: &[Value]) -> Result<Value> {
        if self.name != "coalesce" && arguments.iter().any(Value::is_null) {
            return Ok(Value::Null);
        }
        (self.run)(engine, arguments)
    }

    /// Whether two calls in one query can give different results for the same arguments.
    pub(crate) fn varies(&self) -> bool {
        self.name == "rand" || self.name.ends_with(".realtime")
    }
}

pub(crate) fn find(name: &str) -> Option<&'static Function> {
    FUNCTIONS
        .iter()
        .chain(CLOCKS)
        .find(|f| f.name.eq_ignore_ascii_case(name))
}

/// More items than this would only fill the memory.
/// shortcut: a list is built whole, lift the limit when UNWIND can read a range lazily.
const LONGEST_RANGE: u64 = 10_000_000;

macro_rules! functions {
    ($($name:literal $arguments:expr, $takes:expr => $returns:ident: $run:expr;)*) => {
        &[$(Function {
            name: $name,
            arguments: $arguments,
            takes: &$takes,
            returns: Kind::$returns,
            run: $run,
        }),*]
    };
}

const ENTITY: [Kind; 2] = [Kind::Node, Kind::Relationship];
const HOLDER: [Kind; 3] = [Kind::Node, Kind::Relationship, Kind::Map];
const SIZED: [Kind; 3] = [Kind::List, Kind::Relationships, Kind::Text];
const LISTS: [Kind; 2] = [Kind::List, Kind::Relationships];

static FUNCTIONS: &[Function] = functions! {
    // The graph
    "id" 1..=1, ENTITY => Integer: |_, a| match &a[0] {
        Value::Node(node) => id(node.id),
        Value::Relationship(relationship) => id(relationship.id),
        _ => Err(wrong("id", &a[0])),
    };
    "labels" 1..=1, [Kind::Node] => List: |engine, a| match &a[0] {
        Value::Node(node) => Ok(engine.labels(node.id)?.into()),
        _ => Err(wrong("labels", &a[0])),
    };
    "type" 1..=1, [Kind::Relationship] => Text: |engine, a| match &a[0] {
        Value::Relationship(relationship) => Ok(engine.kind(relationship.id)?.into()),
        _ => Err(wrong("type", &a[0])),
    };
    "properties" 1..=1, HOLDER => Map: |engine, a| Ok(Value::Map(engine.properties(&a[0])?));
    "keys" 1..=1, HOLDER => List: |engine, a| {
        Ok(engine.properties(&a[0])?.into_keys().collect::<Vec<_>>().into())
    };
    "startNode" 1..=1, [Kind::Relationship] => Node: |_, a| match &a[0] {
        Value::Relationship(relationship) => Ok(Value::node(relationship.start)),
        _ => Err(wrong("startNode", &a[0])),
    };
    "endNode" 1..=1, [Kind::Relationship] => Node: |_, a| match &a[0] {
        Value::Relationship(relationship) => Ok(Value::node(relationship.end)),
        _ => Err(wrong("endNode", &a[0])),
    };
    "nodes" 1..=1, [Kind::Path] => List: |_, a| match &a[0] {
        Value::Path(path) => {
            Ok(Value::List(path.nodes.iter().map(|n| Value::Node(Box::new(n.clone()))).collect()))
        }
        _ => Err(wrong("nodes", &a[0])),
    };
    "relationships" 1..=1, [Kind::Path] => List: |_, a| match &a[0] {
        Value::Path(path) => {
            let relationships = path.relationships.iter();
            let values = relationships.map(|r| Value::Relationship(Box::new(r.clone())));
            Ok(Value::List(values.collect()))
        }
        _ => Err(wrong("relationships", &a[0])),
    };
    "length" 1..=1, [Kind::Path] => Integer: |_, a| match &a[0] {
        Value::Path(path) => count(path.relationships.len()),
        _ => Err(wrong("length", &a[0])),
    };

    // Lists
    "size" 1..=1, SIZED => Integer: |_, a| match &a[0] {
        Value::List(items) => count(items.len()),
        Value::String(text) => count(text.chars().count()),
        _ => Err(wrong("size", &a[0])),
    };
    "head" 1..=1, LISTS => Any: |_, a| Ok(list("head", &a[0])?.first().cloned().unwrap_or(Value::Null));
    "last" 1..=1, LISTS => Any: |_, a| Ok(list("last", &a[0])?.last().cloned().unwrap_or(Value::Null));
    "tail" 1..=1, LISTS => List: |_, a| {
        Ok(Value::List(list("tail", &a[0])?.iter().skip(1).cloned().collect()))
    };
    "reverse" 1..=1, SIZED => Any: |_, a| match &a[0] {
        Value::List(items) => Ok(Value::List(items.iter().rev().cloned().collect())),
        Value::String(text) => Ok(text.chars().rev().collect::<String>().into()),
        _ => Err(wrong("reverse", &a[0])),
    };
    "range" 2..=3, [] => List: range;
    "coalesce" 1..=usize::MAX, [] => Any: |_, a| {
        Ok(a.iter().find(|v| !v.is_null()).cloned().unwrap_or(Value::Null))
    };

    // Text
    "toUpper" 1..=1, [Kind::Text] => Text: |_, a| Ok(text("toUpper", &a[0])?.to_uppercase().into());
    "toLower" 1..=1, [Kind::Text] => Text: |_, a| Ok(text("toLower", &a[0])?.to_lowercase().into());
    "trim" 1..=1, [Kind::Text] => Text: |_, a| Ok(text("trim", &a[0])?.trim().into());
    "lTrim" 1..=1, [Kind::Text] => Text: |_, a| Ok(text("lTrim", &a[0])?.trim_start().into());
    "rTrim" 1..=1, [Kind::Text] => Text: |_, a| Ok(text("rTrim", &a[0])?.trim_end().into());
    "replace" 3..=3, [Kind::Text] => Text: |engine, a| {
        let [text, from, to] = [0, 1, 2].map(|i| text("replace", &a[i]));
        let (text, from, to) = (text?, from?, to?);
        // The result can be as long as both together, multiplied.
        let more = to.len().saturating_sub(from.len());
        if more > 0 {
            engine.graph.watch.room(text.matches(from).count().saturating_mul(more))?;
        }
        Ok(text.replace(from, to).into())
    };
    "split" 2..=2, [Kind::Text] => List: |engine, a| {
        let parts = text("split", &a[0])?.split(text("split", &a[1])?);
        engine.graph.watch.room(parts.clone().count().saturating_mul(size_of::<Value>()))?;
        Ok(parts.collect::<Vec<_>>().into())
    };
    "substring" 2..=3, [Kind::Text] => Text: |_, a| {
        let start = position("substring", &a[1])?;
        let length = a.get(2).map_or(Ok(usize::MAX), |v| position("substring", v))?;
        let chars = text("substring", &a[0])?.chars();
        Ok(chars.skip(start).take(length).collect::<String>().into())
    };
    "left" 2..=2, [Kind::Text] => Text: |_, a| {
        let length = position("left", &a[1])?;
        Ok(text("left", &a[0])?.chars().take(length).collect::<String>().into())
    };
    "right" 2..=2, [Kind::Text] => Text: |_, a| {
        let text = text("right", &a[0])?;
        let skipped = text.chars().count().saturating_sub(position("right", &a[1])?);
        Ok(text.chars().skip(skipped).collect::<String>().into())
    };

    // Conversions
    "toString" 1..=1, [] => Text: |_, a| match &a[0] {
        Value::String(text) => Ok(text.as_str().into()),
        Value::Null
        | Value::List(_)
        | Value::Map(_)
        | Value::Node(_)
        | Value::Relationship(_)
        | Value::Path(_) => Err(wrong("toString", &a[0])),
        value => Ok(value.to_string().into()),
    };
    "toInteger" 1..=1, [] => Integer: |_, a| match &a[0] {
        Value::Integer(i) => Ok(Value::Integer(*i)),
        Value::Float(x) => Ok(whole(*x).into()),
        Value::String(text) => {
            let text = text.trim();
            let parsed = text.parse::<i64>().ok();
            Ok(parsed.or_else(|| whole(text.parse::<f64>().ok()?)).into())
        }
        other => Err(wrong("toInteger", other)),
    };
    "toFloat" 1..=1, [] => Float: |_, a| match &a[0] {
        Value::Integer(_) | Value::Float(_) => Ok(Value::Float(number("toFloat", &a[0])?)),
        Value::String(text) => Ok(text.trim().parse::<f64>().ok().into()),
        other => Err(wrong("toFloat", other)),
    };
    "toBoolean" 1..=1, [] => Boolean: |_, a| match &a[0] {
        Value::Boolean(b) => Ok(Value::Boolean(*b)),
        Value::String(text) => Ok(match text.trim().to_ascii_lowercase().as_str() {
            "true" => Value::Boolean(true),
            "false" => Value::Boolean(false),
            _ => Value::Null,
        }),
        other => Err(wrong("toBoolean", other)),
    };

    // Numbers
    "abs" 1..=1, [Kind::Integer, Kind::Float] => Any: |_, a| match &a[0] {
        Value::Integer(i) => i.checked_abs().map(Value::Integer).ok_or_else(|| {
            failed(ErrorKind::Argument, "NumberOutOfRange", "the result is too large")
        }),
        other => Ok(Value::Float(number("abs", other)?.abs())),
    };
    "sign" 1..=1, [Kind::Integer, Kind::Float] => Integer: |_, a| {
        let number = number("sign", &a[0])?;
        Ok(Value::Integer(i64::from(number > 0.0) - i64::from(number < 0.0)))
    };
    "ceil" 1..=1, [Kind::Integer, Kind::Float] => Float: |_, a| float("ceil", a, f64::ceil);
    "floor" 1..=1, [Kind::Integer, Kind::Float] => Float: |_, a| float("floor", a, f64::floor);
    "round" 1..=1, [Kind::Integer, Kind::Float] => Float: |_, a| {
        float("round", a, |x| if x - x.floor() < 0.5 { x.floor() } else { x.ceil() })
    };
    "sqrt" 1..=1, [Kind::Integer, Kind::Float] => Float: |_, a| float("sqrt", a, f64::sqrt);
    "exp" 1..=1, [Kind::Integer, Kind::Float] => Float: |_, a| float("exp", a, f64::exp);
    "log" 1..=1, [Kind::Integer, Kind::Float] => Float: |_, a| float("log", a, f64::ln);
    "log10" 1..=1, [Kind::Integer, Kind::Float] => Float: |_, a| float("log10", a, f64::log10);
    "sin" 1..=1, [Kind::Integer, Kind::Float] => Float: |_, a| float("sin", a, f64::sin);
    "cos" 1..=1, [Kind::Integer, Kind::Float] => Float: |_, a| float("cos", a, f64::cos);
    "tan" 1..=1, [Kind::Integer, Kind::Float] => Float: |_, a| float("tan", a, f64::tan);
    "cot" 1..=1, [Kind::Integer, Kind::Float] => Float: |_, a| float("cot", a, |x| x.tan().recip());
    "asin" 1..=1, [Kind::Integer, Kind::Float] => Float: |_, a| float("asin", a, f64::asin);
    "acos" 1..=1, [Kind::Integer, Kind::Float] => Float: |_, a| float("acos", a, f64::acos);
    "atan" 1..=1, [Kind::Integer, Kind::Float] => Float: |_, a| float("atan", a, f64::atan);
    "atan2" 2..=2, [Kind::Integer, Kind::Float] => Float: |_, a| {
        Ok(Value::Float(number("atan2", &a[0])?.atan2(number("atan2", &a[1])?)))
    };
    "degrees" 1..=1, [Kind::Integer, Kind::Float] => Float: |_, a| float("degrees", a, f64::to_degrees);
    "radians" 1..=1, [Kind::Integer, Kind::Float] => Float: |_, a| float("radians", a, f64::to_radians);
    "pi" 0..=0, [] => Float: |_, _| Ok(Value::Float(std::f64::consts::PI));
    "e" 0..=0, [] => Float: |_, _| Ok(Value::Float(std::f64::consts::E));
    "rand" 0..=0, [] => Float: |_, _| Ok(Value::Float(random()));
    "timestamp" 0..=0, [] => Integer: |engine, _| {
        Ok(Value::Integer(i64::try_from(engine.now() / 1_000_000).unwrap_or(i64::MAX)))
    };

    // Durations
    "duration" 1..=1, [] => Any: |_, a| temporal::make_duration(&a[0]);
    "duration.between" 2..=2, [] => Any: |_, a| {
        temporal::between(Between::Everything, &a[0], &a[1])
    };
    "duration.inMonths" 2..=2, [] => Any: |_, a| temporal::between(Between::Months, &a[0], &a[1]);
    "duration.inDays" 2..=2, [] => Any: |_, a| temporal::between(Between::Days, &a[0], &a[1]);
    "duration.inSeconds" 2..=2, [] => Any: |_, a| temporal::between(Between::Seconds, &a[0], &a[1]);
    "datetime.fromEpoch" 2..=2, [Kind::Integer] => Any: |_, a| {
        temporal::from_epoch(integer("datetime.fromEpoch", &a[0])?, integer("datetime.fromEpoch", &a[1])?)
    };
    "datetime.fromEpochMillis" 1..=1, [Kind::Integer] => Any: |_, a| {
        let millis = integer("datetime.fromEpochMillis", &a[0])?;
        temporal::from_epoch(millis.div_euclid(1000), millis.rem_euclid(1000) * 1_000_000)
    };
};

macro_rules! clocks {
    ($($name:literal $type:ident)*) => {
        &[$(
            Function {
                name: $name,
                arguments: 0..=1,
                takes: &[],
                returns: Kind::Any,
                run: |engine, a| match a.first() {
                    Some(value) => temporal::make(Type::$type, value, engine.now()),
                    None => temporal::current(Type::$type, None, engine.now()),
                },
            },
            Function {
                name: concat!($name, ".truncate"),
                arguments: 2..=3,
                takes: &[Kind::Text],
                returns: Kind::Any,
                run: |engine, a| {
                    let unit = text(concat!($name, ".truncate"), &a[0])?;
                    temporal::truncate(Type::$type, unit, &a[1], a.get(2), engine.now())
                },
            },
            clocks!(@now concat!($name, ".statement"), $type, |engine| engine.now()),
            clocks!(@now concat!($name, ".transaction"), $type, |engine| engine.began()),
            clocks!(@now concat!($name, ".realtime"), $type, |engine| {
                // The query must not have started after this.
                engine.now();
                clock()
            }),
        )*]
    };
    (@now $name:expr, $type:ident, |$engine:pat_param| $now:expr) => {
        Function {
            name: $name,
            arguments: 0..=1,
            takes: &[],
            returns: Kind::Any,
            run: |$engine, a| temporal::current(Type::$type, a.first(), $now),
        }
    };
}

/// The functions that every type of date and time has.
static CLOCKS: &[Function] = clocks! {
    "date" Date
    "localtime" LocalTime
    "time" Time
    "localdatetime" LocalDateTime
    "datetime" DateTime
};

fn wrong(name: &str, value: &Value) -> Error {
    let message = format!("`{name}` does not take {}", value.type_name());
    failed(ErrorKind::Type, "InvalidArgumentValue", message)
}

fn count(len: usize) -> Result<Value> {
    id(len as u64)
}

fn id(number: u64) -> Result<Value> {
    i64::try_from(number).map(Value::Integer).map_err(|_| {
        failed(
            ErrorKind::Argument,
            "NumberOutOfRange",
            "the number is too large",
        )
    })
}

fn text<'a>(name: &str, value: &'a Value) -> Result<&'a str> {
    match value {
        Value::String(text) => Ok(text),
        other => Err(wrong(name, other)),
    }
}

fn list<'a>(name: &str, value: &'a Value) -> Result<&'a [Value]> {
    match value {
        Value::List(items) => Ok(items),
        other => Err(wrong(name, other)),
    }
}

#[allow(
    clippy::cast_precision_loss,
    reason = "this is how integers become floats in Cypher"
)]
pub(crate) fn number(name: &str, value: &Value) -> Result<f64> {
    match value {
        Value::Integer(i) => Ok(*i as f64),
        Value::Float(x) => Ok(*x),
        other => Err(wrong(name, other)),
    }
}

fn float(name: &str, arguments: &[Value], run: fn(f64) -> f64) -> Result<Value> {
    Ok(Value::Float(run(number(name, &arguments[0])?)))
}

fn integer(name: &str, value: &Value) -> Result<i64> {
    match value {
        Value::Integer(i) => Ok(*i),
        other => Err(wrong(name, other)),
    }
}

/// A place or a length in a string.
fn position(name: &str, value: &Value) -> Result<usize> {
    match value {
        Value::Integer(i) => usize::try_from(*i).map_err(|_| {
            let message = format!("`{name}` does not take a negative number");
            failed(ErrorKind::Argument, "NumberOutOfRange", message)
        }),
        other => Err(wrong(name, other)),
    }
}

/// The whole part of a number, or `None` if an integer cannot hold it.
#[allow(
    clippy::cast_possible_truncation,
    reason = "the range is checked first"
)]
pub(crate) fn whole(number: f64) -> Option<i64> {
    const LIMIT: f64 = 9_223_372_036_854_775_808.0;
    (-LIMIT..LIMIT).contains(&number).then_some(number as i64)
}

fn range(engine: &Engine<'_>, arguments: &[Value]) -> Result<Value> {
    let mut numbers = [0, 0, 1];
    for (number, value) in numbers.iter_mut().zip(arguments) {
        let Value::Integer(i) = value else {
            let message = format!("`range` needs integers, not {}", value.type_name());
            return Err(failed(ErrorKind::Argument, "InvalidArgumentType", message));
        };
        *number = *i;
    }
    let [start, end, step] = numbers;
    if step == 0 {
        let message = "the step of `range` cannot be 0";
        return Err(failed(ErrorKind::Argument, "NumberOutOfRange", message));
    }
    if (step > 0) != (end >= start) && end != start {
        return Ok(Value::List(Vec::new()));
    }
    let steps = end.abs_diff(start) / step.unsigned_abs();
    if steps >= LONGEST_RANGE {
        let message = format!("`range` makes at most {LONGEST_RANGE} numbers");
        return Err(failed(ErrorKind::Argument, "NumberOutOfRange", message));
    }
    let steps = usize::try_from(steps).unwrap_or(usize::MAX);
    engine
        .graph
        .watch
        .room(steps.saturating_mul(size_of::<Value>()))?;
    let numbers = std::iter::successors(Some(start), |i| i.checked_add(step));
    let inside = |i: &i64| if step > 0 { *i <= end } else { *i >= end };
    Ok(Value::List(
        numbers.take_while(inside).map(Value::Integer).collect(),
    ))
}

/// From 0 up to 1. The seed of a hasher is the only random number in `std`.
#[allow(clippy::cast_precision_loss, reason = "53 bits fit into a float")]
fn random() -> f64 {
    let bits = RandomState::new().build_hasher().finish() >> 11;
    bits as f64 / (1_u64 << 53) as f64
}

/// The properties of a map-like value; needs the graph for a node or relationship.
pub(crate) fn not_a_map(value: &Value) -> Result<BTreeMap<String, Value>> {
    let message = format!(
        "expected a map, a node or a relationship, not {}",
        value.type_name()
    );
    Err(failed(ErrorKind::Type, "InvalidArgumentType", message))
}
