use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;

use crate::temporal::{Date, DateTime, Duration, LocalDateTime, LocalTime, Time};

/// A value in a query, a result or a property.
///
/// Lists, maps, nodes, relationships and paths can hold other values. A property
/// can hold a boolean, a number, a string, a date, a time, a duration or a list of
/// those.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Value {
    /// A missing or unknown value.
    Null,
    /// True or false.
    Boolean(bool),
    /// A whole number.
    Integer(i64),
    /// A floating-point number.
    Float(f64),
    /// Text.
    String(String),
    /// A day.
    Date(Date),
    /// A time of day.
    LocalTime(LocalTime),
    /// A time of day with its offset from UTC.
    Time(Time),
    /// A day and a time.
    LocalDateTime(LocalDateTime),
    /// A day and a time in a time zone.
    DateTime(DateTime),
    /// An amount of time.
    Duration(Duration),
    /// Values in order.
    List(Vec<Value>),
    /// Values by name.
    Map(BTreeMap<String, Value>),
    /// A node of the graph.
    Node(Box<Node>),
    /// A relationship of the graph.
    Relationship(Box<Relationship>),
    /// A walk through the graph.
    Path(Box<Path>),
}

/// A node as it was when the query returned it.
///
/// While a query runs, only `id` is filled in; the rest is read when it is needed.
#[derive(Debug, Clone, PartialEq, Default)]
#[non_exhaustive]
pub struct Node {
    /// Identifies the node in this database. An id is never used again.
    pub id: u64,
    /// Its labels, in alphabetical order.
    pub labels: Vec<String>,
    /// Its properties.
    pub properties: BTreeMap<String, Value>,
}

/// A relationship as it was when the query returned it.
///
/// While a query runs, `kind` and `properties` are empty.
#[derive(Debug, Clone, PartialEq, Default)]
#[non_exhaustive]
pub struct Relationship {
    /// Identifies the relationship in this database. An id is never used again.
    pub id: u64,
    /// The id of the node it starts at.
    pub start: u64,
    /// The id of the node it ends at.
    pub end: u64,
    /// Its type.
    pub kind: String,
    /// Its properties.
    pub properties: BTreeMap<String, Value>,
}

/// A walk from node to node. It has one node more than it has relationships.
#[derive(Debug, Clone, PartialEq, Default)]
#[non_exhaustive]
pub struct Path {
    /// The nodes, in the order of the walk.
    pub nodes: Vec<Node>,
    /// The relationships between them.
    pub relationships: Vec<Relationship>,
}

impl Node {
    fn size(&self) -> usize {
        let labels = self
            .labels
            .iter()
            .map(|label| size_of::<String>() + label.len());
        size_of::<Self>() + labels.sum::<usize>() + map_size(&self.properties)
    }
}

impl Relationship {
    fn size(&self) -> usize {
        size_of::<Self>() + self.kind.len() + map_size(&self.properties)
    }
}

fn map_size(map: &BTreeMap<String, Value>) -> usize {
    // Even a single entry takes the room of a whole node of the tree, which has 11.
    let free = if map.is_empty() {
        0
    } else {
        11_usize.saturating_sub(map.len())
    };
    let entries = map.iter().map(|(name, value)| name.len() + value.size());
    let names = (map.len() + free) * size_of::<String>();
    names + free * size_of::<Value>() + entries.sum::<usize>()
}

impl Value {
    pub(crate) fn node(id: u64) -> Self {
        Self::Node(Box::new(Node {
            id,
            ..Node::default()
        }))
    }

    /// About how many bytes it takes in memory.
    pub(crate) fn size(&self) -> usize {
        let more = match self {
            Self::String(text) => text.len(),
            Self::List(items) => items.iter().map(Self::size).sum(),
            Self::Map(map) => map_size(map),
            Self::Node(node) => node.size(),
            Self::Relationship(relationship) => relationship.size(),
            Self::Path(path) => {
                let nodes: usize = path.nodes.iter().map(Node::size).sum();
                let relationships = path.relationships.iter().map(Relationship::size);
                size_of::<Path>() + nodes + relationships.sum::<usize>()
            }
            _ => 0,
        };
        size_of::<Self>() + more
    }

    pub(crate) fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    /// The name of the type, for messages.
    pub(crate) fn type_name(&self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::Boolean(_) => "a boolean",
            Self::Integer(_) => "an integer",
            Self::Float(_) => "a float",
            Self::String(_) => "a string",
            Self::Date(_) => "a date",
            Self::LocalTime(_) => "a local time",
            Self::Time(_) => "a time",
            Self::LocalDateTime(_) => "a local date and time",
            Self::DateTime(_) => "a date and time",
            Self::Duration(_) => "a duration",
            Self::List(_) => "a list",
            Self::Map(_) => "a map",
            Self::Node(_) => "a node",
            Self::Relationship(_) => "a relationship",
            Self::Path(_) => "a path",
        }
    }

    fn is_nan(&self) -> bool {
        matches!(self, Self::Float(f) if f.is_nan())
    }

    /// `=` in a query: `None` means unknown, as null is equal to nothing.
    pub(crate) fn equals(&self, other: &Self) -> Option<bool> {
        match (self, other) {
            (Self::Null, _) | (_, Self::Null) => None,
            (Self::List(a), Self::List(b)) => {
                if a.len() != b.len() {
                    return Some(false);
                }
                all_equal(a.iter().zip(b))
            }
            (Self::Map(a), Self::Map(b)) => {
                if !a.keys().eq(b.keys()) {
                    return Some(false);
                }
                all_equal(a.values().zip(b.values()))
            }
            _ if self.is_nan() || other.is_nan() => Some(false),
            _ => Some(self.order(other) == Ordering::Equal),
        }
    }

    /// `<` and its relatives. `None` means that the two cannot be compared.
    pub(crate) fn compare(&self, other: &Self) -> Option<Ordering> {
        match (self, other) {
            (Self::List(a), Self::List(b)) => {
                for (a, b) in a.iter().zip(b) {
                    if !a.equals(b)? {
                        return a.compare(b);
                    }
                }
                Some(a.len().cmp(&b.len()))
            }
            // The length of a month is not fixed, so durations have no order in a query.
            (Self::Duration(_), Self::Duration(_)) => None,
            (
                Self::Boolean(_)
                | Self::String(_)
                | Self::Date(_)
                | Self::LocalTime(_)
                | Self::Time(_)
                | Self::LocalDateTime(_)
                | Self::DateTime(_),
                _,
            ) if self.rank() == other.rank() => Some(self.order(other)),
            _ if self.is_number() && other.is_number() => Some(self.order(other)),
            _ => None,
        }
    }

    fn is_number(&self) -> bool {
        matches!(self, Self::Integer(_) | Self::Float(_))
    }

    /// The order of `ORDER BY`, which places every value, with null last. Values that
    /// are equal here are one value to `DISTINCT` and to grouping.
    pub(crate) fn order(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Boolean(a), Self::Boolean(b)) => a.cmp(b),
            (Self::Integer(a), Self::Integer(b)) => a.cmp(b),
            (Self::Integer(a), Self::Float(b)) => order_mixed(*a, *b),
            (Self::Float(a), Self::Integer(b)) => order_mixed(*b, *a).reverse(),
            (Self::Float(a), Self::Float(b)) => a
                .partial_cmp(b)
                .unwrap_or_else(|| a.is_nan().cmp(&b.is_nan())),
            (Self::String(a), Self::String(b)) => a.cmp(b),
            (Self::Date(a), Self::Date(b)) => a.cmp(b),
            (Self::LocalTime(a), Self::LocalTime(b)) => a.cmp(b),
            (Self::Time(a), Self::Time(b)) => a.cmp(b),
            (Self::LocalDateTime(a), Self::LocalDateTime(b)) => a.cmp(b),
            (Self::DateTime(a), Self::DateTime(b)) => a.cmp(b),
            (Self::Duration(a), Self::Duration(b)) => a.order(b),
            (Self::List(a), Self::List(b)) => order_all(a, b),
            (Self::Map(a), Self::Map(b)) => a
                .keys()
                .cmp(b.keys())
                .then_with(|| order_all(a.values(), b.values())),
            (Self::Node(a), Self::Node(b)) => a.id.cmp(&b.id),
            (Self::Relationship(a), Self::Relationship(b)) => a.id.cmp(&b.id),
            (Self::Path(a), Self::Path(b)) => {
                let steps = |p: &Path| {
                    let nodes = p.nodes.first().map(|n| n.id);
                    (
                        nodes,
                        p.relationships.iter().map(|r| r.id).collect::<Vec<_>>(),
                    )
                };
                steps(a).cmp(&steps(b))
            }
            _ => self.rank().cmp(&other.rank()),
        }
    }

    fn rank(&self) -> u8 {
        match self {
            Self::Map(_) => 0,
            Self::Node(_) => 1,
            Self::Relationship(_) => 2,
            Self::List(_) => 3,
            Self::Path(_) => 4,
            Self::DateTime(_) => 5,
            Self::LocalDateTime(_) => 6,
            Self::Date(_) => 7,
            Self::Time(_) => 8,
            Self::LocalTime(_) => 9,
            Self::Duration(_) => 10,
            Self::String(_) => 11,
            Self::Boolean(_) => 12,
            Self::Integer(_) | Self::Float(_) => 13,
            Self::Null => 14,
        }
    }
}

fn all_equal<'a>(pairs: impl Iterator<Item = (&'a Value, &'a Value)>) -> Option<bool> {
    let mut known = true;
    for (a, b) in pairs {
        match a.equals(b) {
            Some(true) => {}
            Some(false) => return Some(false),
            None => known = false,
        }
    }
    known.then_some(true)
}

fn order_all<'a>(
    a: impl IntoIterator<Item = &'a Value>,
    b: impl IntoIterator<Item = &'a Value>,
) -> Ordering {
    let (mut a, mut b) = (a.into_iter(), b.into_iter());
    loop {
        match (a.next(), b.next()) {
            (None, None) => return Ordering::Equal,
            (None, _) => return Ordering::Less,
            (_, None) => return Ordering::Greater,
            (Some(a), Some(b)) => match a.order(b) {
                Ordering::Equal => {}
                other => return other,
            },
        }
    }
}

/// Compares without rounding the integer, which `as f64` would do above 2^53.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    reason = "the float is within the range of i64 and has no fraction where it is cast"
)]
fn order_mixed(a: i64, b: f64) -> Ordering {
    const LIMIT: f64 = 9_223_372_036_854_775_808.0;
    if b.is_nan() || b >= LIMIT {
        Ordering::Less
    } else if b < -LIMIT {
        Ordering::Greater
    } else {
        a.cmp(&(b.trunc() as i64))
            .then_with(|| 0.0_f64.partial_cmp(&b.fract()).unwrap_or(Ordering::Equal))
    }
}

/// Values as a key: equal when `DISTINCT` treats them as one.
#[derive(Debug, Clone)]
pub(crate) struct Key(pub(crate) Vec<Value>);

impl Ord for Key {
    fn cmp(&self, other: &Self) -> Ordering {
        order_all(&self.0, &other.0)
    }
}

impl PartialOrd for Key {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Key {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Key {}

/// Writes a value the way a query would.
impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null => f.write_str("null"),
            Self::Boolean(b) => write!(f, "{b}"),
            Self::Integer(i) => write!(f, "{i}"),
            Self::Float(x) => write!(f, "{x:?}"),
            Self::String(s) => write_string(f, s),
            Self::Date(date) => write!(f, "{date}"),
            Self::LocalTime(time) => write!(f, "{time}"),
            Self::Time(time) => write!(f, "{time}"),
            Self::LocalDateTime(both) => write!(f, "{both}"),
            Self::DateTime(all) => write!(f, "{all}"),
            Self::Duration(duration) => write!(f, "{duration}"),
            Self::List(items) => {
                f.write_str("[")?;
                for (i, item) in items.iter().enumerate() {
                    write!(f, "{}{item}", if i > 0 { ", " } else { "" })?;
                }
                f.write_str("]")
            }
            Self::Map(map) => write_map(f, map),
            Self::Node(node) => write!(f, "{node}"),
            Self::Relationship(relationship) => write!(f, "{relationship}"),
            Self::Path(path) => write!(f, "{path}"),
        }
    }
}

fn write_string(f: &mut fmt::Formatter<'_>, text: &str) -> fmt::Result {
    f.write_str("'")?;
    for c in text.chars() {
        match c {
            '\'' => f.write_str("\\'")?,
            '\\' => f.write_str("\\\\")?,
            '\n' => f.write_str("\\n")?,
            '\r' => f.write_str("\\r")?,
            '\t' => f.write_str("\\t")?,
            // Other control characters could steer the terminal that shows them.
            c if c.is_control() => write!(f, "\\u{:04X}", u32::from(c))?,
            c => write!(f, "{c}")?,
        }
    }
    f.write_str("'")
}

/// A name, in backquotes unless it is a plain one.
pub(crate) struct Name<'a>(pub(crate) &'a str);

impl fmt::Display for Name<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut chars = self.0.chars();
        let plain = chars.next().is_some_and(|c| c.is_alphabetic() || c == '_')
            && chars.all(|c| c.is_alphanumeric() || c == '_');
        if plain {
            f.write_str(self.0)
        } else {
            write!(f, "`{}`", self.0.replace('`', "``").escape_debug())
        }
    }
}

fn write_map(f: &mut fmt::Formatter<'_>, map: &BTreeMap<String, Value>) -> fmt::Result {
    f.write_str("{")?;
    for (i, (name, value)) in map.iter().enumerate() {
        write!(
            f,
            "{}{}: {value}",
            if i > 0 { ", " } else { "" },
            Name(name)
        )?;
    }
    f.write_str("}")
}

impl fmt::Display for Node {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("(")?;
        for label in &self.labels {
            write!(f, ":{}", Name(label))?;
        }
        if !self.properties.is_empty() {
            f.write_str(if self.labels.is_empty() { "" } else { " " })?;
            write_map(f, &self.properties)?;
        }
        f.write_str(")")
    }
}

impl fmt::Display for Relationship {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[:{}", Name(&self.kind))?;
        if !self.properties.is_empty() {
            f.write_str(" ")?;
            write_map(f, &self.properties)?;
        }
        f.write_str("]")
    }
}

impl fmt::Display for Path {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut nodes = self.nodes.iter();
        let Some(mut at) = nodes.next() else {
            return Ok(());
        };
        write!(f, "{at}")?;
        for (relationship, next) in self.relationships.iter().zip(nodes) {
            if relationship.start == at.id {
                write!(f, "-{relationship}->{next}")?;
            } else {
                write!(f, "<-{relationship}-{next}")?;
            }
            at = next;
        }
        Ok(())
    }
}

macro_rules! from {
    ($($type:ty => $variant:ident),*) => {$(
        impl From<$type> for Value {
            fn from(value: $type) -> Self {
                Self::$variant(value.into())
            }
        }
    )*};
}
from!(bool => Boolean, i64 => Integer, i32 => Integer, u32 => Integer, f64 => Float,
    &str => String, String => String, BTreeMap<String, Value> => Map, Date => Date,
    LocalTime => LocalTime, Time => Time, LocalDateTime => LocalDateTime, DateTime => DateTime,
    Duration => Duration);

impl<T: Into<Value>> From<Vec<T>> for Value {
    fn from(values: Vec<T>) -> Self {
        Self::List(values.into_iter().map(Into::into).collect())
    }
}

impl<T: Into<Value>> From<Option<T>> for Value {
    fn from(value: Option<T>) -> Self {
        value.map_or(Self::Null, Into::into)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_compare_without_rounding() {
        let big = 9_007_199_254_740_993_i64;
        let near = Value::Float(9_007_199_254_740_992.0);
        assert_eq!(Value::Integer(big).order(&near), Ordering::Greater);
        assert_eq!(Value::Integer(1).equals(&Value::Float(1.0)), Some(true));
        assert_eq!(
            Value::Integer(i64::MAX).order(&Value::Float(1e300)),
            Ordering::Less
        );
        assert_eq!(
            Value::Integer(-1).order(&Value::Float(-1.5)),
            Ordering::Greater
        );
        assert_eq!(
            Value::Integer(0).order(&Value::Float(f64::NEG_INFINITY)),
            Ordering::Greater
        );
    }

    #[test]
    fn text_cannot_steer_a_terminal() {
        assert_eq!(Value::from("a'\u{1b}[2J").to_string(), "'a\\'\\u001B[2J'");
    }
}
