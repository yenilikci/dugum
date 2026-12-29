//! The bytes of a node and of a relationship in the file.
//!
//! Numbers are varints. Changing any of this needs a new `FORMAT` in `store.rs`.

use crate::error::{Error, Result};
use crate::temporal::{Date, DateTime, Duration, LocalDateTime, LocalTime, Time};
use crate::value::Value;

/// Properties by the id of their name, in the order of those ids.
pub(crate) type Properties = Vec<(u32, Value)>;

#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct NodeRecord {
    /// In ascending order.
    pub(crate) labels: Vec<u32>,
    pub(crate) properties: Properties,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RelationshipRecord {
    pub(crate) kind: u32,
    pub(crate) start: u64,
    pub(crate) end: u64,
    pub(crate) properties: Properties,
}

const FALSE: u8 = 0;
const TRUE: u8 = 1;
const INTEGER: u8 = 2;
const FLOAT: u8 = 3;
const STRING: u8 = 4;
const LIST: u8 = 5;
const DATE: u8 = 6;
const LOCAL_TIME: u8 = 7;
const TIME: u8 = 8;
const LOCAL_DATE_TIME: u8 = 9;
const DATE_TIME: u8 = 10;
const DURATION: u8 = 11;

impl NodeRecord {
    pub(crate) fn to_bytes(&self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        put_len(&mut out, self.labels.len());
        for label in &self.labels {
            put_number(&mut out, u64::from(*label));
        }
        put_properties(&mut out, &self.properties)?;
        Ok(out)
    }

    pub(crate) fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let mut reader = Reader(bytes);
        let count = reader.len()?;
        let labels = (0..count).map(|_| reader.id()).collect::<Result<_>>()?;
        Ok(Self {
            labels,
            properties: reader.properties()?,
        })
    }

    /// Reads one property and skips the rest.
    pub(crate) fn property(bytes: &[u8], name: u32) -> Result<Option<Value>> {
        let mut reader = Reader(bytes);
        for _ in 0..reader.len()? {
            reader.id()?;
        }
        reader.property(name)
    }
}

impl RelationshipRecord {
    pub(crate) fn to_bytes(&self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        put_number(&mut out, u64::from(self.kind));
        put_number(&mut out, self.start);
        put_number(&mut out, self.end);
        put_properties(&mut out, &self.properties)?;
        Ok(out)
    }

    pub(crate) fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let mut reader = Reader(bytes);
        Ok(Self {
            kind: reader.id()?,
            start: reader.number()?,
            end: reader.number()?,
            properties: reader.properties()?,
        })
    }

    pub(crate) fn property(bytes: &[u8], name: u32) -> Result<Option<Value>> {
        let mut reader = Reader(bytes);
        reader.id()?;
        reader.number()?;
        reader.number()?;
        reader.property(name)
    }
}

/// Longer index keys are cut, and a hash stands for the rest.
const LONGEST_KEY: usize = 64;

/// The bytes under which an index lists a value, or `None` if it equals nothing. Equal
/// values have equal keys. Different ones can share a key, so readers compare the values.
///
/// Values that `<` can compare, except lists, sort like their keys, up to the length
/// above. [`keys_from`] and [`keys_up_to`] rely on that.
pub(crate) fn index_key(value: &Value) -> Option<Vec<u8>> {
    let mut key = Vec::new();
    put_key(&mut key, value)?;
    if key.len() > LONGEST_KEY {
        // FNV-1a, as the hash must never change.
        let hash = key.iter().fold(0xcbf2_9ce4_8422_2325, |hash: u64, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
        });
        key.truncate(LONGEST_KEY);
        key.extend_from_slice(&hash.to_be_bytes());
    }
    Some(key)
}

/// The keys of an index to read: the first, the last, and whether that one is included.
pub(crate) type KeyRange = (Vec<u8>, (Vec<u8>, bool));

/// The keys of all values that are greater than `value`, or at least it if `or_equal` is
/// true, and maybe of some others. `None` if there are no such values. Lists do not sort
/// like their keys, so do not ask for them.
pub(crate) fn keys_from(value: &Value, or_equal: bool) -> Option<KeyRange> {
    let mut first = Vec::new();
    put_key(&mut first, value)?;
    let after_type = first.first()? + 1;
    first.truncate(LONGEST_KEY);
    if !or_equal && has_exact_key(value) {
        // This is the next key after that of the value.
        first.push(0);
    }
    // The empty text has no more than its type as its key.
    Some((first, (vec![after_type], false)))
}

/// Like [`keys_from`], for the values that are less than `value`.
pub(crate) fn keys_up_to(value: &Value, or_equal: bool) -> Option<KeyRange> {
    let mut last = Vec::new();
    put_key(&mut last, value)?;
    let of_type = *last.first()?;
    if last.len() > LONGEST_KEY {
        last.truncate(LONGEST_KEY);
        // No hash is greater.
        last.extend([u8::MAX; 8]);
    }
    Some((vec![of_type], (last, or_equal || !has_exact_key(value))))
}

/// Like [`keys_from`], for the texts that start with `prefix`.
pub(crate) fn keys_with_prefix(prefix: &str) -> KeyRange {
    let mut first = vec![STRING];
    first.extend_from_slice(prefix.as_bytes());
    first.truncate(LONGEST_KEY);
    let mut last = first.clone();
    // No byte of a text is 255, so this is after all keys that start like it.
    if let Some(byte) = last.last_mut() {
        *byte += 1;
    }
    (first, (last, false))
}

/// The keys of all values, by type in the order of `ORDER BY`.
pub(crate) fn sorted_keys() -> impl DoubleEndedIterator<Item = KeyRange> {
    let types = [
        LIST,
        DATE_TIME,
        LOCAL_DATE_TIME,
        DATE,
        TIME,
        LOCAL_TIME,
        DURATION,
        STRING,
        TRUE,
        FLOAT,
    ];
    types
        .map(|tag| (vec![tag], (vec![tag + 1], false)))
        .into_iter()
}

/// The part of a key that `ORDER BY` follows: of two values of one type, the one with the
/// smaller part comes first. Values with the same part can be in any order, unless they
/// are all equal to those with this key, which is the second answer.
pub(crate) fn sorted_part(key: &[u8]) -> (&[u8], bool) {
    match key.first() {
        Some(&(LIST | DURATION)) => (&key[..1], false),
        // Those at the same moment are in the order of their time zones.
        Some(&(TIME | DATE_TIME)) => (key, false),
        _ => (&key[..key.len().min(LONGEST_KEY)], key.len() <= LONGEST_KEY),
    }
}

/// Whether the keys that are equal to that of this value, less or greater are exactly
/// those of the values that compare with it in the same way. For a text, also whether the
/// keys that start like its key are those of the texts that start with it.
pub(crate) fn has_exact_key(value: &Value) -> bool {
    match value {
        Value::Integer(_) => true,
        // One byte is for the type.
        Value::String(text) => text.len() < LONGEST_KEY,
        _ => false,
    }
}

fn put_key(key: &mut Vec<u8>, value: &Value) -> Option<()> {
    match value {
        Value::Boolean(b) => key.extend([TRUE, u8::from(*b)]),
        Value::Integer(i) => put_number_key(key, *i),
        Value::Float(x) if x.is_nan() => return None,
        Value::Float(x) => put_float_key(key, *x, 0),
        Value::String(s) => {
            key.push(STRING);
            key.extend_from_slice(s.as_bytes());
        }
        Value::Date(date) => put_time_key(key, DATE, date.days_since_epoch().into()),
        Value::LocalTime(time) => {
            put_time_key(key, LOCAL_TIME, time.nanoseconds_since_midnight().into());
        }
        Value::Time(time) => put_time_key(key, TIME, time.instant()),
        Value::LocalDateTime(both) => put_time_key(key, LOCAL_DATE_TIME, both.total()),
        Value::DateTime(all) => put_time_key(key, DATE_TIME, all.instant()),
        Value::Duration(d) => {
            for part in [d.months(), d.days(), d.seconds(), d.nanoseconds()] {
                put_time_key(key, DURATION, part.into());
            }
        }
        Value::List(items) => {
            key.push(LIST);
            for item in items {
                put_key(key, item)?;
            }
        }
        Value::Null | Value::Map(_) | Value::Node(_) | Value::Relationship(_) | Value::Path(_) => {
            return None;
        }
    }
    Some(())
}

/// An integer has the key of the nearest float, and then its distance from that.
#[allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    reason = "the rounding is made good by the distance, and the float has no fraction"
)]
fn put_number_key(key: &mut Vec<u8>, number: i64) {
    let float = number as f64;
    // Floats of this size are at most 1024 apart.
    let distance = i128::from(number) - float as i128;
    put_float_key(key, float, i16::try_from(distance).unwrap_or_default());
}

fn put_float_key(key: &mut Vec<u8>, float: f64, distance: i16) {
    // The sum turns -0.0 into 0.0, which it is equal to.
    let bits = (float + 0.0).to_bits();
    let sign = 1 << 63;
    let sorted = if bits & sign == 0 { bits | sign } else { !bits };
    key.push(FLOAT);
    key.extend_from_slice(&sorted.to_be_bytes());
    key.extend_from_slice(&(distance.cast_unsigned() ^ (1 << 15)).to_be_bytes());
}

fn put_time_key(key: &mut Vec<u8>, tag: u8, number: i128) {
    key.push(tag);
    key.extend_from_slice(&(number.cast_unsigned() ^ (1 << 127)).to_be_bytes());
}

fn put_number(out: &mut Vec<u8>, mut number: u64) {
    while number >= 0x80 {
        out.push(number.to_le_bytes()[0] | 0x80);
        number >>= 7;
    }
    out.push(number.to_le_bytes()[0]);
}

/// Zigzag, so that small negative numbers stay short too.
fn put_signed(out: &mut Vec<u8>, number: i64) {
    put_number(out, ((number << 1) ^ (number >> 63)).cast_unsigned());
}

fn put_text(out: &mut Vec<u8>, text: &str) {
    put_len(out, text.len());
    out.extend_from_slice(text.as_bytes());
}

fn put_local(out: &mut Vec<u8>, both: LocalDateTime) {
    put_signed(out, both.date().days_since_epoch());
    put_signed(out, both.time().nanoseconds_since_midnight());
}

fn put_len(out: &mut Vec<u8>, len: usize) {
    put_number(out, len as u64);
}

fn put_properties(out: &mut Vec<u8>, properties: &Properties) -> Result<()> {
    put_len(out, properties.len());
    for (name, value) in properties {
        put_number(out, u64::from(*name));
        put_value(out, value)?;
    }
    Ok(())
}

fn put_value(out: &mut Vec<u8>, value: &Value) -> Result<()> {
    match value {
        Value::Boolean(b) => out.push(if *b { TRUE } else { FALSE }),
        Value::Integer(i) => {
            out.push(INTEGER);
            put_signed(out, *i);
        }
        Value::Float(x) => {
            out.push(FLOAT);
            out.extend_from_slice(&x.to_le_bytes());
        }
        Value::String(s) => {
            out.push(STRING);
            put_text(out, s);
        }
        Value::Date(date) => {
            out.push(DATE);
            put_signed(out, date.days_since_epoch());
        }
        Value::LocalTime(time) => {
            out.push(LOCAL_TIME);
            put_signed(out, time.nanoseconds_since_midnight());
        }
        Value::Time(time) => {
            out.push(TIME);
            put_signed(out, time.local().nanoseconds_since_midnight());
            put_signed(out, time.offset().into());
        }
        Value::LocalDateTime(both) => {
            out.push(LOCAL_DATE_TIME);
            put_local(out, *both);
        }
        Value::DateTime(all) => {
            out.push(DATE_TIME);
            put_local(out, all.local());
            // The offset is stored too: the rules of a zone can change later.
            put_signed(out, all.offset().into());
            put_text(out, all.zone().unwrap_or_default());
        }
        Value::Duration(duration) => {
            out.push(DURATION);
            put_signed(out, duration.months());
            put_signed(out, duration.days());
            put_signed(out, duration.seconds());
            put_signed(out, duration.nanoseconds());
        }
        Value::List(items) => {
            out.push(LIST);
            put_len(out, items.len());
            for item in items {
                put_value(out, item)?;
            }
        }
        other => {
            let kind = other.type_name();
            return Err(Error::Damaged(format!(
                "{kind} reached the file as a property"
            )));
        }
    }
    Ok(())
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, count: usize) -> Result<&'a [u8]> {
        let (head, tail) = self.0.split_at_checked(count).ok_or_else(cut_short)?;
        self.0 = tail;
        Ok(head)
    }

    fn byte(&mut self) -> Result<u8> {
        self.take(1).map(|bytes| bytes[0])
    }

    fn number(&mut self) -> Result<u64> {
        let mut number = 0;
        for shift in (0..64).step_by(7) {
            let byte = self.byte()?;
            number |= u64::from(byte & 0x7f) << shift;
            if byte < 0x80 {
                return Ok(number);
            }
        }
        Err(Error::Damaged("a number in a record does not end".into()))
    }

    fn signed(&mut self) -> Result<i64> {
        let raw = self.number()?;
        Ok((raw >> 1).cast_signed() ^ -(raw & 1).cast_signed())
    }

    fn text(&mut self) -> Result<&'a str> {
        let len = self.len()?;
        std::str::from_utf8(self.take(len)?)
            .map_err(|_| Error::Damaged("a string is not UTF-8".into()))
    }

    fn local_time(&mut self) -> Result<LocalTime> {
        LocalTime::from_nanoseconds(self.signed()?)
    }

    fn local(&mut self) -> Result<LocalDateTime> {
        Ok(LocalDateTime::new(
            Date::from_days(self.signed()?)?,
            self.local_time()?,
        ))
    }

    fn offset(&mut self) -> Result<i32> {
        i32::try_from(self.signed()?).map_err(|_| Error::Damaged("an offset is too large".into()))
    }

    /// A date, a time or a duration.
    fn temporal(&mut self, tag: u8) -> Result<Value> {
        let value = match tag {
            DATE => Date::from_days(self.signed()?).map(Value::Date),
            LOCAL_TIME => self.local_time().map(Value::LocalTime),
            TIME => Time::new(self.local_time()?, self.offset()?).map(Value::Time),
            LOCAL_DATE_TIME => self.local().map(Value::LocalDateTime),
            DATE_TIME => {
                let (local, offset, zone) = (self.local()?, self.offset()?, self.text()?);
                let zone = Some(zone).filter(|zone| !zone.is_empty());
                DateTime::new(local, offset, zone).map(Value::DateTime)
            }
            DURATION => {
                let (months, days) = (self.signed()?, self.signed()?);
                Duration::new(months, days, self.signed()?, self.signed()?).map(Value::Duration)
            }
            tag => return Err(Error::Damaged(format!("unknown value tag {tag}"))),
        };
        value.map_err(|error| Error::Damaged(format!("a date or a time is wrong: {error}")))
    }

    fn id(&mut self) -> Result<u32> {
        u32::try_from(self.number()?).map_err(|_| Error::Damaged("a name id is too large".into()))
    }

    /// A length, which cannot be more than the bytes that are left.
    fn len(&mut self) -> Result<usize> {
        usize::try_from(self.number()?)
            .ok()
            .filter(|len| *len <= self.0.len())
            .ok_or_else(cut_short)
    }

    fn properties(&mut self) -> Result<Properties> {
        (0..self.len()?)
            .map(|_| Ok((self.id()?, self.value()?)))
            .collect()
    }

    fn property(&mut self, name: u32) -> Result<Option<Value>> {
        for _ in 0..self.len()? {
            if self.id()? == name {
                return self.value().map(Some);
            }
            self.skip()?;
        }
        Ok(None)
    }

    fn value(&mut self) -> Result<Value> {
        Ok(match self.byte()? {
            FALSE => Value::Boolean(false),
            TRUE => Value::Boolean(true),
            INTEGER => Value::Integer(self.signed()?),
            FLOAT => {
                let mut bytes = [0; 8];
                bytes.copy_from_slice(self.take(8)?);
                Value::Float(f64::from_le_bytes(bytes))
            }
            STRING => Value::String(self.text()?.to_owned()),
            LIST => Value::List(
                (0..self.len()?)
                    .map(|_| self.item())
                    .collect::<Result<_>>()?,
            ),
            tag => self.temporal(tag)?,
        })
    }

    /// A value in a list. It is never a list, which also bounds the recursion.
    fn item(&mut self) -> Result<Value> {
        match self.0.first() {
            Some(&LIST) => Err(Error::Damaged("a property holds a list in a list".into())),
            _ => self.value(),
        }
    }

    fn skip(&mut self) -> Result<()> {
        match self.byte()? {
            FALSE | TRUE => {}
            INTEGER => {
                self.number()?;
            }
            FLOAT => {
                self.take(8)?;
            }
            STRING => {
                let len = self.len()?;
                self.take(len)?;
            }
            LIST => {
                for _ in 0..self.len()? {
                    self.item()?;
                }
            }
            tag => {
                self.temporal(tag)?;
            }
        }
        Ok(())
    }
}

fn cut_short() -> Error {
    Error::Damaged("a record is cut short".into())
}

#[cfg(test)]
mod tests {
    use std::cmp::Ordering;

    use super::*;

    fn node() -> NodeRecord {
        let list = Value::List(vec![
            Value::from("ğ"),
            Value::Float(-0.5),
            Value::Boolean(false),
        ]);
        NodeRecord {
            labels: vec![0, 300],
            properties: vec![
                (1, Value::Integer(i64::MIN)),
                (2, list),
                (3, Value::Integer(-1)),
                (5, Value::Date("-999999999-01-01".parse().unwrap())),
                (6, Value::LocalTime("23:59:59.999999999".parse().unwrap())),
                (7, Value::Time("12:00-18:00".parse().unwrap())),
                (
                    8,
                    Value::LocalDateTime("+999999999-12-31T00:00".parse().unwrap()),
                ),
                (
                    9,
                    Value::DateTime("2017-10-29T02:30+01:00[Europe/Stockholm]".parse().unwrap()),
                ),
                (10, Value::DateTime("1969-12-31T23:59Z".parse().unwrap())),
                (11, Value::Duration("P-1Y2M-3DT-0.5S".parse().unwrap())),
                (900, Value::Boolean(true)),
            ],
        }
    }

    #[test]
    fn records_survive_the_round_trip() {
        let bytes = node().to_bytes().unwrap();
        assert_eq!(NodeRecord::from_bytes(&bytes).unwrap(), node());
        for (name, value) in node().properties {
            assert_eq!(NodeRecord::property(&bytes, name).unwrap(), Some(value));
        }
        assert_eq!(NodeRecord::property(&bytes, 4).unwrap(), None);
    }

    /// Checks that a range finds `a` if it compares with `b` like that, and only then if
    /// the key of `b` is exact.
    /// The place of a key in [`sorted_keys`], and its part that `ORDER BY` follows.
    fn sorted_place(key: &[u8]) -> (usize, &[u8]) {
        let mut types = sorted_keys();
        let at = types.position(|(first, (last, _))| *first <= *key && *key < *last);
        (at.unwrap(), sorted_part(key).0)
    }

    fn check_order(a: &Value, b: &Value) {
        let [key, other] = [a, b].map(|v| index_key(v).unwrap());
        let order = sorted_place(&key).cmp(&sorted_place(&other));
        if order.is_ne() {
            assert_eq!(a.order(b), order, "{a} and {b}");
        } else if key == other && sorted_part(&key).1 {
            assert_eq!(a.order(b), Ordering::Equal, "{a} and {b}");
        }
        if let (Value::String(text), Value::String(prefix)) = (a, b) {
            let (first, (last, _)) = keys_with_prefix(prefix);
            let is_found = first <= key && key < last;
            if has_exact_key(b) || !is_found {
                assert_eq!(is_found, text.starts_with(prefix), "{a} and {b}");
            }
        }
    }

    fn check_ranges(a: &Value, b: &Value) {
        if matches!(b, Value::List(_)) {
            return;
        }
        let key = index_key(a).unwrap();
        let order = a.compare(b);
        for (name, range, fits) in [
            (
                "<",
                keys_up_to(b, false),
                order.is_some_and(Ordering::is_lt),
            ),
            (
                "<=",
                keys_up_to(b, true),
                order.is_some_and(Ordering::is_le),
            ),
            (">", keys_from(b, false), order.is_some_and(Ordering::is_gt)),
            (">=", keys_from(b, true), order.is_some_and(Ordering::is_ge)),
        ] {
            let (first, (last, includes_last)) = range.unwrap();
            let is_found = first <= key && (key < last || includes_last && key == last);
            assert!(is_found || !fits, "{a} {name} {b} is not found");
            assert!(
                fits || !is_found || !has_exact_key(b),
                "{a} {name} {b} is found"
            );
        }
    }

    #[test]
    fn index_keys_are_equal_and_sorted_like_the_values() {
        let long = "x".repeat(LONGEST_KEY);
        let text = |s: &str| Value::from(s);
        let time = |s: &str| Value::Time(s.parse().unwrap());
        let date_time = |s: &str| Value::DateTime(s.parse().unwrap());
        // Each group in ascending order.
        let groups = [
            vec![
                Value::Float(f64::NEG_INFINITY),
                Value::Integer(i64::MIN),
                Value::Integer(i64::MIN + 1),
                Value::Integer(-2),
                Value::Float(-1.5),
                Value::Float(-0.0),
                Value::Integer(0),
                Value::Float(5e-324),
                Value::Integer(1),
                Value::Float(1.0),
                Value::Integer((1 << 53) + 1),
                Value::Integer((1 << 53) + 2),
                Value::Integer(i64::MAX - 1),
                Value::Integer(i64::MAX),
                Value::Float(9_223_372_036_854_775_808.0),
                Value::Float(f64::INFINITY),
            ],
            vec![
                text(""),
                text("a"),
                text("ab"),
                text("b"),
                text(&long),
                text("ş"),
            ],
            vec![time("12:00+02:00"), time("10:30Z"), time("09:00-03:00")],
            vec![
                date_time("-0001-01-01T00:00Z"),
                date_time("2020-01-01T02:00+02:00"),
                date_time("2020-01-01T00:00Z"),
                date_time("2020-01-01T00:00:01Z"),
            ],
        ];
        for group in &groups {
            for pair in group.windows(2) {
                let [a, b] = [&pair[0], &pair[1]].map(|v| index_key(v).unwrap());
                assert!(a <= b, "{} and {}", pair[0], pair[1]);
            }
        }
        let all: Vec<Value> = groups
            .into_iter()
            .flatten()
            .chain([
                text(&format!("{long}y")),
                text("a\0"),
                text(&"x".repeat(LONGEST_KEY - 2)),
                text(&"x".repeat(LONGEST_KEY - 1)),
                text(&"x".repeat(LONGEST_KEY)),
                text(&"x".repeat(LONGEST_KEY + 1)),
                text(&format!("{long}z")),
                Value::Boolean(true),
                Value::Date("1970-01-02".parse().unwrap()),
                Value::LocalTime("00:00".parse().unwrap()),
                Value::LocalDateTime("1970-01-02T00:00".parse().unwrap()),
                Value::Duration("P1M".parse().unwrap()),
                Value::Duration("P30D".parse().unwrap()),
                Value::Duration("P31D".parse().unwrap()),
                Value::List(vec![text("a")]),
                Value::List(vec![]),
                Value::List(vec![1.into(), 2.0.into()]),
                Value::List(vec![1.0.into(), 2.into()]),
            ])
            .collect();
        for a in &all {
            for b in &all {
                let same_key = index_key(a) == index_key(b);
                if a.equals(b) == Some(true) {
                    assert!(same_key, "{a} = {b}");
                } else if !matches!(a, Value::Time(_) | Value::DateTime(_)) {
                    assert!(!same_key, "{a} <> {b}");
                }
                check_ranges(a, b);
                check_order(a, b);
            }
        }
        let nan = Value::Float(f64::NAN);
        for nothing in [Value::Null, nan.clone(), Value::List(vec![1.into(), nan])] {
            assert_eq!(index_key(&nothing), None, "{nothing}");
        }
    }

    #[test]
    fn damaged_records_are_errors_not_panics() {
        let bytes = node().to_bytes().unwrap();
        for end in 0..bytes.len() {
            assert!(
                NodeRecord::from_bytes(&bytes[..end]).is_err(),
                "cut at {end}"
            );
        }
        for at in 0..bytes.len() {
            for bit in 0..8 {
                let mut bytes = bytes.clone();
                bytes[at] ^= 1 << bit;
                let _ = NodeRecord::from_bytes(&bytes);
                let _ = NodeRecord::property(&bytes, 900);
            }
        }
    }
}
