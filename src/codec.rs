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
