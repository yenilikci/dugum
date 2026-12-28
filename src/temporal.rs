//! Dates, times and durations.
//!
//! The calendar is the Gregorian one for all years, also those before it existed.
//! The table of time zones comes from `jiff`; everything else is computed here, as
//! openCypher allows years with nine digits.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;
use std::ops::RangeInclusive;
use std::str::FromStr;
use std::sync::Arc;

use jiff::Timestamp;
use jiff::tz::{AmbiguousOffset, Offset, TimeZone};

use crate::error::{Error, ErrorKind, Result, failed};
use crate::functions::whole;
use crate::value::Value;

const SECOND: i64 = 1_000_000_000;
const MINUTE: i64 = 60 * SECOND;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;
const LAST_YEAR: i64 = 999_999_999;
/// In seconds.
const LARGEST_OFFSET: i32 = 18 * 3600;
/// The mean length of a month, for fractions of one.
const DAYS_IN_MONTH: f64 = 30.436_875;

/// A day of the calendar.
///
/// Its text form is `2015-07-21`. [`str::parse`] also reads the other forms of
/// ISO 8601, such as `20150721`, `2015-W30-2` and `2015-202`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Date {
    days: i64,
}

/// A time of day without a time zone, such as `21:40:32.142`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LocalTime {
    nanoseconds: i64,
}

/// A time of day with its offset from UTC, such as `21:40:32+01:00`.
///
/// Times are in the order in which they happen; if they happen together, the smaller
/// offset is first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Time {
    local: LocalTime,
    offset: i32,
}

/// A day and a time without a time zone, such as `2015-07-21T21:40:32`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LocalDateTime {
    date: Date,
    time: LocalTime,
}

/// A day and a time with an offset from UTC and maybe the name of a time zone, such
/// as `2015-07-21T21:40:32+02:00[Europe/Stockholm]`.
///
/// They are in the order in which they happen, then in that of their time zones.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DateTime {
    local: LocalDateTime,
    offset: i32,
    zone: Option<Arc<str>>,
}

/// An amount of time, such as `P1Y2M3DT4H5M6.7S`.
///
/// Months, days and seconds are counted apart, because months and days do not always
/// have the same length. Each can be negative.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct Duration {
    months: i64,
    days: i64,
    seconds: i64,
    /// From 0 up to a second.
    nanoseconds: i64,
}

// Building blocks

impl Date {
    fn new(year: i64, month: i64, day: i64) -> Result<Self> {
        if !(-LAST_YEAR..=LAST_YEAR).contains(&year) {
            return Err(out_of_range("the year", &(-LAST_YEAR..=LAST_YEAR)));
        }
        // Years start in March here, so that the leap day is the last one.
        let year = if month <= 2 { year - 1 } else { year };
        let of_cycle = year.rem_euclid(400);
        let of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
        let of_cycle = of_cycle * 365 + of_cycle / 4 - of_cycle / 100 + of_year;
        Ok(Self {
            days: year.div_euclid(400) * 146_097 + of_cycle - 719_468,
        })
    }

    pub(crate) fn from_days(days: i64) -> Result<Self> {
        let date = Self { days };
        // Beyond this the calculation of the year could overflow.
        let near = days.unsigned_abs() < 1 << 40;
        if near && date.year().abs() <= LAST_YEAR {
            Ok(date)
        } else {
            Err(out_of_range("the year", &(-LAST_YEAR..=LAST_YEAR)))
        }
    }

    fn parts(self) -> (i64, i64, i64) {
        let days = self.days + 719_468;
        let of_cycle = days.rem_euclid(146_097);
        let year = (of_cycle - of_cycle / 1460 + of_cycle / 36_524 - of_cycle / 146_096) / 365;
        let of_year = of_cycle - (365 * year + year / 4 - year / 100);
        let month = (5 * of_year + 2) / 153;
        let day = of_year - (153 * month + 2) / 5 + 1;
        let month = if month < 10 { month + 3 } else { month - 9 };
        let year = year + days.div_euclid(146_097) * 400;
        (if month <= 2 { year + 1 } else { year }, month, day)
    }

    /// The year, negative before the year 0.
    #[must_use]
    pub fn year(self) -> i64 {
        self.parts().0
    }

    /// The month, from 1 to 12.
    #[must_use]
    pub fn month(self) -> i64 {
        self.parts().1
    }

    /// The day of the month, from 1 to 31.
    #[must_use]
    pub fn day(self) -> i64 {
        self.parts().2
    }

    /// The days since 1970-01-01, negative before it.
    #[must_use]
    pub fn days_since_epoch(self) -> i64 {
        self.days
    }

    /// From Monday, 1, to Sunday, 7.
    fn weekday(self) -> i64 {
        (self.days + 3).rem_euclid(7) + 1
    }

    /// The year that the week belongs to, and the number of the week in it.
    fn week(self) -> (i64, i64) {
        // A week belongs to the year of its Thursday.
        let thursday = Self {
            days: self.days - self.weekday() + 4,
        };
        (thursday.year(), (thursday.ordinal() - 1) / 7 + 1)
    }

    /// The day of the year, from 1.
    fn ordinal(self) -> i64 {
        let (year, month, day) = self.parts();
        let before = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334];
        let index = usize::try_from(month - 1).unwrap_or(0);
        before[index] + day + i64::from(month > 2 && days_in_month(year, 2) == 29)
    }

    /// The first day of the quarter that a day is in.
    fn quarter_start(self) -> Result<Self> {
        let (year, month, _) = self.parts();
        Self::new(year, (month - 1) / 3 * 3 + 1, 1)
    }

    /// The Monday of the first week of a year.
    fn first_monday(year: i64) -> Result<Self> {
        let fourth = Self::new(year, 1, 4)?;
        Self::from_days(fourth.days - fourth.weekday() + 1)
    }

    /// A day that the new month does not have becomes its last one.
    fn add_months(self, months: i64) -> Result<Self> {
        let (year, month, day) = self.parts();
        let total = (year * 12 + month - 1)
            .checked_add(months)
            .ok_or_else(too_large)?;
        let (year, month) = (total.div_euclid(12), total.rem_euclid(12) + 1);
        Self::new(year, month, day.min(days_in_month(year, month)))
    }

    fn add_days(self, days: i64) -> Result<Self> {
        Self::from_days(self.days.checked_add(days).ok_or_else(too_large)?)
    }
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

const MIDNIGHT: LocalTime = LocalTime { nanoseconds: 0 };

impl LocalTime {
    pub(crate) fn from_nanoseconds(nanoseconds: i64) -> Result<Self> {
        let range = 0..=DAY - 1;
        if range.contains(&nanoseconds) {
            Ok(Self { nanoseconds })
        } else {
            Err(out_of_range("the time", &range))
        }
    }

    /// The nanoseconds since midnight.
    #[must_use]
    pub fn nanoseconds_since_midnight(self) -> i64 {
        self.nanoseconds
    }

    /// Goes past midnight as a clock does.
    fn add(self, nanoseconds: i128) -> Self {
        let total = (i128::from(self.nanoseconds) + nanoseconds).rem_euclid(DAY.into());
        // The remainder is less than a day.
        Self {
            nanoseconds: i64::try_from(total).unwrap_or(0),
        }
    }
}

impl Time {
    pub(crate) fn new(local: LocalTime, offset: i32) -> Result<Self> {
        if offset.abs() <= LARGEST_OFFSET {
            Ok(Self { local, offset })
        } else {
            let largest = i64::from(LARGEST_OFFSET);
            Err(out_of_range("the offset in seconds", &(-largest..=largest)))
        }
    }

    /// The time that a clock in this place shows.
    #[must_use]
    pub fn local(self) -> LocalTime {
        self.local
    }

    /// The seconds that the local time is ahead of UTC.
    #[must_use]
    pub fn offset(self) -> i32 {
        self.offset
    }
}

impl LocalDateTime {
    pub(crate) fn new(date: Date, time: LocalTime) -> Self {
        Self { date, time }
    }

    /// The day.
    #[must_use]
    pub fn date(self) -> Date {
        self.date
    }

    /// The time of that day.
    #[must_use]
    pub fn time(self) -> LocalTime {
        self.time
    }

    /// Nanoseconds since 1970 on a clock that is never changed.
    pub(crate) fn total(self) -> i128 {
        i128::from(self.date.days) * i128::from(DAY) + i128::from(self.time.nanoseconds)
    }

    fn from_total(nanoseconds: i128) -> Result<Self> {
        let days = nanoseconds.div_euclid(DAY.into());
        let date = Date::from_days(i64::try_from(days).map_err(|_| too_large())?)?;
        Ok(Self {
            date,
            time: MIDNIGHT.add(nanoseconds),
        })
    }
}

impl DateTime {
    pub(crate) fn new(local: LocalDateTime, offset: i32, zone: Option<&str>) -> Result<Self> {
        Time::new(local.time, offset)?;
        Ok(Self {
            local,
            offset,
            zone: zone.map(Into::into),
        })
    }

    /// The day and time that a clock in this place shows.
    #[must_use]
    pub fn local(&self) -> LocalDateTime {
        self.local
    }

    /// The seconds that the local time is ahead of UTC.
    #[must_use]
    pub fn offset(&self) -> i32 {
        self.offset
    }

    /// The name of the time zone, if it has one.
    #[must_use]
    pub fn zone(&self) -> Option<&str> {
        self.zone.as_deref()
    }

    /// Nanoseconds since 1970 in UTC.
    pub(crate) fn instant(&self) -> i128 {
        self.local.total() - in_nanoseconds(self.offset)
    }
}

impl Time {
    pub(crate) fn instant(self) -> i128 {
        i128::from(self.local.nanoseconds) - in_nanoseconds(self.offset)
    }
}

impl Ord for Time {
    fn cmp(&self, other: &Self) -> Ordering {
        self.instant()
            .cmp(&other.instant())
            .then(self.offset.cmp(&other.offset))
    }
}

impl PartialOrd for Time {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for DateTime {
    fn cmp(&self, other: &Self) -> Ordering {
        let zone = self
            .offset
            .cmp(&other.offset)
            .then_with(|| self.zone.cmp(&other.zone));
        self.instant().cmp(&other.instant()).then(zone)
    }
}

impl PartialOrd for DateTime {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn in_nanoseconds(offset: i32) -> i128 {
    i128::from(offset) * i128::from(SECOND)
}

// Time zones

/// A time zone as a query names it.
#[derive(Debug, Clone, Default)]
struct Zone {
    /// Without a name, the zone always has the same offset.
    name: Option<Arc<str>>,
    /// With a name, only the offset to prefer when a clock shows a time twice.
    offset: i32,
}

/// Rules repeat every 400 years, and before the first clocks they never change, so
/// years that `jiff` does not know get the offset of one that it does.
fn known_second(second: i128) -> Timestamp {
    const LAST: i128 = 190_000_000_000;
    const CYCLE: i128 = 146_097 * 86_400;
    let second = if second > LAST {
        LAST + (second - LAST) % CYCLE
    } else {
        second.max(-LAST)
    };
    i64::try_from(second)
        .ok()
        .and_then(|s| Timestamp::from_second(s).ok())
        .unwrap_or_default()
}

impl Zone {
    fn named(name: &str) -> Result<Self> {
        let rules = Self::rules(name)?;
        Ok(Self {
            name: Some(rules.iana_name().unwrap_or(name).into()),
            offset: i32::MIN,
        })
    }

    fn parse(text: &str) -> Result<Self> {
        match parse_offset(text) {
            Some(offset) => Ok(Self { name: None, offset }),
            None => Self::named(text),
        }
    }

    fn rules(name: &str) -> Result<TimeZone> {
        TimeZone::get(name)
            .map_err(|_| invalid(format!("there is no time zone `{}`", name.escape_debug())))
    }

    /// The moment when a clock in this zone shows `local`.
    fn at_local(&self, local: LocalDateTime) -> Result<DateTime> {
        let Some(name) = &self.name else {
            return Ok(DateTime {
                local,
                offset: self.offset,
                zone: None,
            });
        };
        let shown = Offset::UTC.to_datetime(known_second(local.total().div_euclid(SECOND.into())));
        let (local, offset) = match Self::rules(name)?.to_ambiguous_timestamp(shown).offset() {
            AmbiguousOffset::Unambiguous { offset } => (local, offset.seconds()),
            AmbiguousOffset::Fold { after, .. } if after.seconds() == self.offset => {
                (local, self.offset)
            }
            AmbiguousOffset::Fold { before, .. } => (local, before.seconds()),
            // Clocks skip this time, so it is read as if they had not been changed yet.
            AmbiguousOffset::Gap { before, after } => {
                let skipped = in_nanoseconds(after.seconds() - before.seconds());
                (
                    LocalDateTime::from_total(local.total() + skipped)?,
                    after.seconds(),
                )
            }
        };
        Ok(DateTime {
            local,
            offset,
            zone: Some(name.clone()),
        })
    }

    /// What a clock in this zone shows at a moment.
    fn at_instant(&self, instant: i128) -> Result<DateTime> {
        let offset = match &self.name {
            None => self.offset,
            Some(name) => {
                let second = known_second(instant.div_euclid(SECOND.into()));
                Self::rules(name)?.to_offset(second).seconds()
            }
        };
        let local = LocalDateTime::from_total(instant + in_nanoseconds(offset))?;
        Ok(DateTime {
            local,
            offset,
            zone: self.name.clone(),
        })
    }
}

// Making values

/// The types that a query can make from a map, a string or each other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Type {
    Date,
    LocalTime,
    Time,
    LocalDateTime,
    DateTime,
}

impl Type {
    fn name(self) -> &'static str {
        match self {
            Self::Date => "a date",
            Self::LocalTime => "a local time",
            Self::Time => "a time",
            Self::LocalDateTime => "a local date and time",
            Self::DateTime => "a date and time",
        }
    }

    fn has_date(self) -> bool {
        !matches!(self, Self::LocalTime | Self::Time)
    }

    fn has_time(self) -> bool {
        self != Self::Date
    }

    fn has_zone(self) -> bool {
        matches!(self, Self::Time | Self::DateTime)
    }
}

/// What a value knows about a moment.
#[derive(Debug, Clone, Default)]
struct Parts {
    date: Option<Date>,
    time: Option<LocalTime>,
    zone: Option<Zone>,
}

impl Parts {
    fn of(value: &Value) -> Option<Self> {
        let (date, time, zone) = match value {
            Value::Date(date) => (Some(*date), None, None),
            Value::LocalTime(time) => (None, Some(*time), None),
            Value::Time(time) => (
                None,
                Some(time.local),
                Some(Zone {
                    name: None,
                    offset: time.offset,
                }),
            ),
            Value::LocalDateTime(both) => (Some(both.date), Some(both.time), None),
            Value::DateTime(all) => {
                let zone = Zone {
                    name: all.zone.clone(),
                    offset: all.offset,
                };
                (Some(all.local.date), Some(all.local.time), Some(zone))
            }
            _ => return None,
        };
        Some(Self { date, time, zone })
    }

    fn expect(value: &Value) -> Result<Self> {
        Self::of(value).ok_or_else(|| {
            let message = format!("expected a date or a time, not {}", value.type_name());
            failed(ErrorKind::Type, "InvalidArgumentType", message)
        })
    }

    /// Makes a value. With `to`, it is the same moment as seen in that zone, unless
    /// there was no zone before.
    fn finish(self, wanted: Type, to: Option<Zone>, now: i128) -> Result<Value> {
        let lacks = |what: &str| invalid(format!("there is no {what} for {}", wanted.name()));
        let date = self.date.ok_or_else(|| lacks("date"));
        let time = match self.time {
            None if wanted.has_date() => Ok(MIDNIGHT),
            time => time.ok_or_else(|| lacks("time")),
        };
        Ok(match wanted {
            Type::Date => Value::Date(date?),
            Type::LocalTime => Value::LocalTime(time?),
            Type::LocalDateTime => Value::LocalDateTime(LocalDateTime::new(date?, time?)),
            Type::Time => {
                let time = time?;
                let today = LocalDateTime::from_total(now)?.date;
                // An offset is all that a time keeps of a zone. A name without an
                // offset gets the one of today.
                let offset = |zone: Zone| match zone.offset {
                    i32::MIN => Ok(zone.at_local(LocalDateTime::new(today, time))?.offset),
                    offset => Ok::<_, Error>(offset),
                };
                let old = self.zone.map(offset).transpose()?;
                let new = to.map(offset).transpose()?;
                Value::Time(match (old, new) {
                    (Some(old), Some(new)) => {
                        let shift = in_nanoseconds(new) - in_nanoseconds(old);
                        Time {
                            local: time.add(shift),
                            offset: new,
                        }
                    }
                    (old, new) => Time {
                        local: time,
                        offset: new.or(old).unwrap_or(0),
                    },
                })
            }
            Type::DateTime => {
                let local = LocalDateTime::new(date?, time?);
                Value::DateTime(match (self.zone, to) {
                    (Some(old), Some(new)) => new.at_instant(old.at_local(local)?.instant())?,
                    (old, new) => new.or(old).unwrap_or_default().at_local(local)?,
                })
            }
        })
    }
}

/// `date()`, `time('Europe/Stockholm')` and so on. `now` is in nanoseconds since 1970.
pub(crate) fn current(wanted: Type, zone: Option<&Value>, now: i128) -> Result<Value> {
    let zone = match zone {
        None => Zone::default(),
        Some(Value::String(name)) => Zone::parse(name)?,
        Some(other) => return Err(not_a_zone(other)),
    };
    let moment = Value::DateTime(zone.at_instant(now)?);
    Parts::expect(&moment)?.finish(wanted, None, now)
}

/// `date(value)` and so on.
pub(crate) fn make(wanted: Type, value: &Value, now: i128) -> Result<Value> {
    match value {
        Value::String(text) => parse(wanted, text, now),
        Value::Map(map) if map.len() == 1 && map.contains_key("timezone") => {
            current(wanted, map.get("timezone"), now)
        }
        Value::Map(map) => {
            let mut base = Parts::default();
            for name in ["date", "time", "datetime"] {
                let Some(value) = map.get(name) else { continue };
                let parts = Parts::expect(value)?;
                if name != "time" {
                    base.date = parts.date;
                }
                if name != "date" {
                    base.time = parts.time;
                    base.zone = parts.zone;
                }
            }
            let fields = Fields::new(wanted, map)?;
            let zone = fields.zone.clone();
            fields.fill(wanted, base, false)?.finish(wanted, zone, now)
        }
        other => Parts::expect(other)?.finish(wanted, None, now),
    }
}

/// `date.truncate(unit, value, map)` and so on.
pub(crate) fn truncate(
    wanted: Type,
    unit: &str,
    value: &Value,
    map: Option<&Value>,
    now: i128,
) -> Result<Value> {
    let mut base = Parts::expect(value)?;
    let time = base.time.unwrap_or(MIDNIGHT);
    let part = match unit.to_ascii_lowercase().as_str() {
        "hour" => Some(HOUR),
        "minute" => Some(MINUTE),
        "second" => Some(SECOND),
        "millisecond" => Some(1_000_000),
        "microsecond" => Some(1000),
        _ => None,
    };
    if let (Some(part), true) = (part, wanted.has_time()) {
        base.time = Some(LocalTime {
            nanoseconds: time.nanoseconds / part * part,
        });
    } else {
        base.time = if wanted.has_date() {
            Some(MIDNIGHT)
        } else {
            base.time.map(|_| MIDNIGHT)
        };
        base.date = match base.date {
            Some(date) if wanted.has_date() => Some(truncate_date(unit, date)?),
            date if unit.eq_ignore_ascii_case("day") => date,
            _ => return Err(unknown_unit(unit, wanted)),
        };
    }
    let Some(map) = map else {
        return base.finish(wanted, None, now);
    };
    let Value::Map(map) = map else {
        let message = format!("expected a map, not {}", map.type_name());
        return Err(failed(ErrorKind::Type, "InvalidArgumentType", message));
    };
    let fields = Fields::new(wanted, map)?;
    if fields.zone.is_some() {
        base.zone.clone_from(&fields.zone);
    }
    fields.fill(wanted, base, true)?.finish(wanted, None, now)
}

fn truncate_date(unit: &str, date: Date) -> Result<Date> {
    let (year, month, _) = date.parts();
    let year_of = |years: i64| Date::new(year - year.rem_euclid(years), 1, 1);
    match unit.to_ascii_lowercase().as_str() {
        "millennium" => year_of(1000),
        "century" => year_of(100),
        "decade" => year_of(10),
        "year" => year_of(1),
        "weekyear" => Date::first_monday(date.week().0),
        "quarter" => date.quarter_start(),
        "month" => Date::new(year, month, 1),
        "week" => date.add_days(1 - date.weekday()),
        "day" => Ok(date),
        _ => Err(unknown_unit(unit, Type::Date)),
    }
}

/// The numbers that a map or a string gives, by the names that openCypher has for them.
#[derive(Default)]
struct Fields<'a> {
    numbers: BTreeMap<&'a str, i64>,
    zone: Option<Zone>,
}

const DATE_FIELDS: [&str; 8] = [
    "year",
    "quarter",
    "month",
    "week",
    "day",
    "ordinalDay",
    "dayOfWeek",
    "dayOfQuarter",
];
const TIME_FIELDS: [&str; 6] = [
    "hour",
    "minute",
    "second",
    "millisecond",
    "microsecond",
    "nanosecond",
];

impl<'a> Fields<'a> {
    fn new(wanted: Type, map: &'a BTreeMap<String, Value>) -> Result<Self> {
        let mut fields = Self::default();
        for (name, value) in map {
            let name = name.as_str();
            let fits = match name {
                "timezone" => wanted.has_zone(),
                "date" => wanted.has_date(),
                "time" => wanted.has_time(),
                "datetime" => wanted.has_date() && wanted.has_time(),
                _ => {
                    wanted.has_date() && DATE_FIELDS.contains(&name)
                        || wanted.has_time() && TIME_FIELDS.contains(&name)
                }
            };
            if !fits {
                let message = format!("`{}` is no part of {}", name.escape_debug(), wanted.name());
                return Err(invalid(message));
            }
            match (name, value) {
                ("date" | "time" | "datetime", _) => {}
                ("timezone", Value::String(zone)) => fields.zone = Some(Zone::parse(zone)?),
                ("timezone", other) => return Err(not_a_zone(other)),
                (_, Value::Integer(number)) => {
                    fields.numbers.insert(name, *number);
                }
                (_, other) => {
                    let message =
                        format!("`{name}` has to be an integer, not {}", other.type_name());
                    return Err(failed(ErrorKind::Type, "InvalidArgumentType", message));
                }
            }
        }
        Ok(fields)
    }

    fn has(&self, names: &[&str]) -> bool {
        names.iter().any(|name| self.numbers.contains_key(name))
    }

    fn get(&self, name: &str, range: RangeInclusive<i64>) -> Result<Option<i64>> {
        match self.numbers.get(name) {
            Some(number) if !range.contains(number) => {
                Err(out_of_range(&format!("`{name}`"), &range))
            }
            number => Ok(number.copied()),
        }
    }

    fn fill(&self, wanted: Type, mut base: Parts, truncated: bool) -> Result<Parts> {
        if wanted.has_date() {
            base.date = Some(self.date(base.date)?);
        }
        if wanted.has_time() {
            base.time = Some(self.time(base.time, wanted, truncated)?);
        }
        Ok(base)
    }

    /// The date with these fields. What is missing comes from `base`; without one, the
    /// year is needed, and everything after the last field is the first of its kind.
    fn date(&self, base: Option<Date>) -> Result<Date> {
        let groups: [&[&str]; 4] = [
            &["month", "day"],
            &["week", "dayOfWeek"],
            &["ordinalDay"],
            &["quarter", "dayOfQuarter"],
        ];
        if groups.iter().filter(|names| self.has(names)).count() > 1 {
            return Err(invalid(
                "a date is given by months, weeks, quarters or days of the year",
            ));
        }
        let given = self.get("year", -LAST_YEAR..=LAST_YEAR)?;
        let year = |own: fn(Date) -> i64| {
            given
                .or(base.map(own))
                .ok_or_else(|| invalid("a date needs a `year`"))
        };
        // The larger unit in front of a smaller one: `day` needs `month`.
        let larger = |name: &str, smaller: &str, number: Option<i64>, own: Option<i64>| match number
            .or(own)
        {
            None if self.has(&[smaller]) => Err(needs(smaller, name)),
            number => Ok(number.unwrap_or(1)),
        };
        if self.has(&["week", "dayOfWeek"]) {
            let year = year(|date| date.week().0)?;
            let monday = Date::first_monday(year)?;
            let weeks = match Date::first_monday(year + 1) {
                Ok(next) => (next.days - monday.days) / 7,
                Err(_) => 52,
            };
            let own = base.map(|date| date.week().1.min(weeks));
            let week = larger("week", "dayOfWeek", self.get("week", 1..=weeks)?, own)?;
            let day = self
                .get("dayOfWeek", 1..=7)?
                .unwrap_or(base.map_or(1, Date::weekday));
            monday.add_days(week * 7 - 7 + day - 1)
        } else if self.has(&["ordinalDay"]) {
            let year = year(Date::year)?;
            let days = 337 + days_in_month(year, 2);
            let day = self.get("ordinalDay", 1..=days)?.unwrap_or(1);
            Date::new(year, 1, 1)?.add_days(day - 1)
        } else if self.has(&["quarter", "dayOfQuarter"]) {
            let year = year(Date::year)?;
            let own = base.map(|date| (date.month() - 1) / 3 + 1);
            let quarter = larger("quarter", "dayOfQuarter", self.get("quarter", 1..=4)?, own)?;
            let first = Date::new(year, quarter * 3 - 2, 1)?;
            let days = (0..3)
                .map(|month| days_in_month(year, quarter * 3 - 2 + month))
                .sum();
            let own = match base {
                Some(date) => date.days - date.quarter_start()?.days + 1,
                None => 1,
            };
            let day = self.get("dayOfQuarter", 1..=days)?.unwrap_or(own.min(days));
            first.add_days(day - 1)
        } else {
            let year = year(Date::year)?;
            let month = self.get("month", 1..=12)?;
            let month = larger("month", "day", month, base.map(Date::month))?;
            let days = days_in_month(year, month);
            let own = base.map_or(1, Date::day).min(days);
            Date::new(year, month, self.get("day", 1..=days)?.unwrap_or(own))
        }
    }

    /// The time with these fields. What is missing comes from `base`. After truncating,
    /// a fraction of a second is added to the one that is left.
    fn time(&self, base: Option<LocalTime>, wanted: Type, truncated: bool) -> Result<LocalTime> {
        if base.is_none() {
            for (i, name) in TIME_FIELDS.iter().enumerate().skip(1) {
                let larger = TIME_FIELDS[(i - 1).min(2)];
                if self.has(&[name]) && !self.has(&[larger]) {
                    return Err(needs(name, larger));
                }
            }
            if !wanted.has_date() && !self.has(&["hour"]) {
                return Err(invalid("a time needs an `hour`"));
            }
        }
        let own = base.unwrap_or(MIDNIGHT).nanoseconds;
        let hour = self.get("hour", 0..=23)?.unwrap_or(own / HOUR);
        let minute = self.get("minute", 0..=59)?.unwrap_or(own / MINUTE % 60);
        let second = self.get("second", 0..=59)?.unwrap_or(own / SECOND % 60);
        // Next to a larger unit, a smaller one counts only up to that.
        let milli = self.get("millisecond", 0..=999)?;
        let most = if milli.is_some() { 999 } else { 999_999 };
        let micro = self.get("microsecond", 0..=most)?;
        let most = match (milli, micro) {
            (_, Some(_)) => 999,
            (Some(_), None) => 999_999,
            (None, None) => SECOND - 1,
        };
        let nano = self.get("nanosecond", 0..=most)?;
        let given = milli.unwrap_or(0) * 1_000_000 + micro.unwrap_or(0) * 1000 + nano.unwrap_or(0);
        let replaces = !truncated && self.has(&TIME_FIELDS[3..]);
        let fraction = if replaces {
            given
        } else {
            own % SECOND + given
        };
        if fraction >= SECOND {
            return Err(out_of_range(
                "the fraction of the second",
                &(0..=SECOND - 1),
            ));
        }
        LocalTime::from_nanoseconds(hour * HOUR + minute * MINUTE + second * SECOND + fraction)
    }
}

// Reading text

fn parse(wanted: Type, text: &str, now: i128) -> Result<Value> {
    let unreadable = || {
        // Only the start, as the text can be of any length.
        let start: String = text.chars().take(50).collect();
        invalid(format!(
            "`{}` is not {}",
            start.escape_debug(),
            wanted.name()
        ))
    };
    let (date, time) = match (wanted.has_date(), text.split_once('T')) {
        (true, Some((date, time))) if wanted.has_time() => (Some(date), Some(time)),
        (true, _) => (Some(text), None),
        (false, _) => (None, Some(text)),
    };
    let mut fields = Fields::default();
    if let Some(date) = date {
        read_date(date, &mut fields.numbers).ok_or_else(unreadable)?;
    }
    let mut zone = None;
    let mut offset = None;
    if let Some(time) = time {
        let end = time.find(['Z', '+', '-', '[']).unwrap_or(time.len());
        let (time, rest) = time.split_at(end);
        read_time(time, &mut fields.numbers).ok_or_else(unreadable)?;
        if !rest.is_empty() {
            if !wanted.has_zone() {
                return Err(unreadable());
            }
            let (before, name) = match rest.split_once('[') {
                Some((before, name)) => {
                    (before, Some(name.strip_suffix(']').ok_or_else(unreadable)?))
                }
                None => (rest, None),
            };
            if !before.is_empty() {
                offset = Some(parse_offset(before).ok_or_else(unreadable)?);
            }
            zone = Some(match name {
                Some(name) => Zone {
                    offset: offset.unwrap_or(i32::MIN),
                    ..Zone::named(name)?
                },
                None => Zone {
                    name: None,
                    offset: offset.unwrap_or(0),
                },
            });
        }
    }
    let base = Parts {
        zone,
        ..Parts::default()
    };
    let value = fields
        .fill(wanted, base, false)?
        .finish(wanted, None, now)?;
    match (&value, offset) {
        (Value::DateTime(found), Some(offset)) if found.offset != offset => Err(invalid(format!(
            "the time zone does not have the offset in `{}`",
            text.escape_debug()
        ))),
        _ => Ok(value),
    }
}

/// Splits a text into its form, such as `dd:dd`, and its digits.
fn form(text: &str) -> (String, String) {
    let form = text
        .chars()
        .map(|c| if c.is_ascii_digit() { 'd' } else { c })
        .collect();
    (form, text.chars().filter(char::is_ascii_digit).collect())
}

/// Cuts digits into numbers with these lengths, and names them.
fn name_digits<'a>(
    mut digits: &str,
    names: &[(&'a str, usize)],
    numbers: &mut BTreeMap<&'a str, i64>,
) -> Option<()> {
    for (name, length) in names {
        let (number, rest) = digits.split_at_checked(*length)?;
        numbers.insert(name, number.parse().ok()?);
        digits = rest;
    }
    Some(())
}

fn read_date(text: &str, numbers: &mut BTreeMap<&str, i64>) -> Option<()> {
    let signed = text.starts_with(['+', '-']);
    // Only a year with a sign can have more than four digits.
    let length = if signed {
        text[1..].find('-').map_or(text.len(), |at| at + 1)
    } else {
        4
    };
    let (year, rest) = text.split_at_checked(length)?;
    if !year[usize::from(signed)..]
        .bytes()
        .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    numbers.insert("year", year.parse().ok()?);
    let (form, digits) = form(rest);
    let names: &[(&str, usize)] = match form.as_str() {
        "" => &[],
        "-dd" | "dd" => &[("month", 2)],
        "-dd-dd" | "dddd" => &[("month", 2), ("day", 2)],
        "-Wdd" | "Wdd" => &[("week", 2)],
        "-Wdd-d" | "Wddd" => &[("week", 2), ("dayOfWeek", 1)],
        "-ddd" | "ddd" => &[("ordinalDay", 3)],
        "-Qd" | "Qd" => &[("quarter", 1)],
        "-Qd-dd" | "Qddd" => &[("quarter", 1), ("dayOfQuarter", 2)],
        _ => return None,
    };
    name_digits(&digits, names, numbers)
}

fn read_time(text: &str, numbers: &mut BTreeMap<&str, i64>) -> Option<()> {
    let (text, fraction) = match text.split_once(['.', ',']) {
        Some((text, fraction)) => (text, Some(fraction)),
        None => (text, None),
    };
    let (form, digits) = form(text);
    let names = [("hour", 2), ("minute", 2), ("second", 2)];
    let count = match form.as_str() {
        "dd" => 1,
        "dd:dd" | "dddd" => 2,
        "dd:dd:dd" | "dddddd" => 3,
        _ => return None,
    };
    name_digits(&digits, &names[..count], numbers)?;
    if let Some(fraction) = fraction {
        let is_number = fraction.bytes().all(|b| b.is_ascii_digit());
        if count < 3 || fraction.is_empty() || fraction.len() > 9 || !is_number {
            return None;
        }
        numbers.insert("nanosecond", format!("{fraction:0<9}").parse().ok()?);
    }
    Some(())
}

/// Reads `Z`, `+01`, `+0130`, `+01:30` or `+01:30:15` as seconds.
fn parse_offset(text: &str) -> Option<i32> {
    if text == "Z" {
        return Some(0);
    }
    let (sign, rest) = match text.strip_prefix('+') {
        Some(rest) => (1, rest),
        None => (-1, text.strip_prefix('-')?),
    };
    let (form, digits) = form(rest);
    if !matches!(
        form.as_str(),
        "dd" | "dddd" | "dd:dd" | "dddddd" | "dd:dd:dd"
    ) {
        return None;
    }
    let part = |at: usize| {
        digits
            .get(at..at + 2)
            .map_or(Some(0), |part| part.parse::<i32>().ok())
    };
    let (hours, minutes, seconds) = (part(0)?, part(2)?, part(4)?);
    let offset = hours * 3600 + minutes * 60 + seconds;
    let fits = minutes < 60 && seconds < 60 && offset <= LARGEST_OFFSET;
    fits.then_some(sign * offset)
}

// Durations

#[derive(Debug, Clone, Copy)]
enum Amount {
    Whole(i64),
    Decimal(f64),
}

impl Amount {
    fn of(value: &Value) -> Option<Self> {
        match value {
            Value::Integer(number) => Some(Self::Whole(*number)),
            Value::Float(number) => Some(Self::Decimal(*number)),
            _ => None,
        }
    }
}

/// How many of the parts of a duration a unit has.
#[derive(Debug, Clone, Copy)]
enum Unit {
    Months(i64),
    Days(i64),
    Nanoseconds(i64),
}

const DURATION_UNITS: [(&str, Unit); 11] = [
    ("years", Unit::Months(12)),
    ("quarters", Unit::Months(3)),
    ("months", Unit::Months(1)),
    ("weeks", Unit::Days(7)),
    ("days", Unit::Days(1)),
    ("hours", Unit::Nanoseconds(HOUR)),
    ("minutes", Unit::Nanoseconds(MINUTE)),
    ("seconds", Unit::Nanoseconds(SECOND)),
    ("milliseconds", Unit::Nanoseconds(1_000_000)),
    ("microseconds", Unit::Nanoseconds(1000)),
    ("nanoseconds", Unit::Nanoseconds(1)),
];

/// A duration while it is put together.
#[derive(Default)]
struct Sum {
    months: i64,
    days: i64,
    nanoseconds: i128,
}

impl Sum {
    /// Adds some of a unit. A fraction that a part cannot hold goes to the next one.
    fn add(&mut self, amount: Amount, unit: Unit) -> Result<()> {
        let split = |number: f64| {
            let whole = whole(number).ok_or_else(too_large)?;
            Ok::<_, Error>((whole, number.fract()))
        };
        let count = |old: i64, amount: i64, factor: i64| {
            let added = amount
                .checked_mul(factor)
                .and_then(|added| old.checked_add(added));
            added.ok_or_else(too_large)
        };
        match (unit, amount) {
            (Unit::Months(n), Amount::Whole(amount)) => {
                self.months = count(self.months, amount, n)?;
            }
            (Unit::Months(n), Amount::Decimal(amount)) => {
                let (whole, fraction) = split(amount * approximate(n))?;
                self.months = count(self.months, whole, 1)?;
                self.add(Amount::Decimal(fraction * DAYS_IN_MONTH), Unit::Days(1))?;
            }
            (Unit::Days(n), Amount::Whole(amount)) => self.days = count(self.days, amount, n)?,
            (Unit::Days(n), Amount::Decimal(amount)) => {
                let (whole, fraction) = split(amount * approximate(n))?;
                self.days = count(self.days, whole, 1)?;
                self.nanoseconds += i128::from(split((fraction * approximate(DAY)).round())?.0);
            }
            (Unit::Nanoseconds(n), Amount::Whole(amount)) => {
                self.nanoseconds += i128::from(amount) * i128::from(n);
            }
            (Unit::Nanoseconds(n), Amount::Decimal(amount)) => {
                let (whole, fraction) = split(amount)?;
                self.nanoseconds += i128::from(whole) * i128::from(n);
                // Less than a nanosecond is dropped.
                if n > 1 {
                    self.nanoseconds += i128::from(split((fraction * approximate(n)).round())?.0);
                }
            }
        }
        Ok(())
    }

    fn finish(self) -> Result<Duration> {
        let second = i128::from(SECOND);
        let seconds = self.nanoseconds.div_euclid(second);
        let rest = self.nanoseconds.rem_euclid(second);
        Ok(Duration {
            months: self.months,
            days: self.days,
            seconds: i64::try_from(seconds).map_err(|_| too_large())?,
            // The remainder is less than a second.
            nanoseconds: i64::try_from(rest).unwrap_or(0),
        })
    }
}

#[allow(
    clippy::cast_precision_loss,
    reason = "the numbers are small or already approximate"
)]
fn approximate(number: i64) -> f64 {
    number as f64
}

impl Duration {
    pub(crate) fn new(months: i64, days: i64, seconds: i64, nanoseconds: i64) -> Result<Self> {
        LocalTime::from_nanoseconds(nanoseconds.saturating_mul(86_400))?;
        Ok(Self {
            months,
            days,
            seconds,
            nanoseconds,
        })
    }

    /// The months, twelve for each year.
    #[must_use]
    pub fn months(self) -> i64 {
        self.months
    }

    /// The days, seven for each week.
    #[must_use]
    pub fn days(self) -> i64 {
        self.days
    }

    /// The seconds of the hours, minutes and seconds together, rounded down.
    #[must_use]
    pub fn seconds(self) -> i64 {
        self.seconds
    }

    /// What is left after [`Self::seconds`], from 0 up to a second.
    #[must_use]
    pub fn nanoseconds(self) -> i64 {
        self.nanoseconds
    }

    /// The part that is not months or days.
    fn clock(self) -> i128 {
        i128::from(self.seconds) * i128::from(SECOND) + i128::from(self.nanoseconds)
    }

    /// By their mean length, so that every duration has a place in `ORDER BY`.
    pub(crate) fn order(&self, other: &Self) -> Ordering {
        let length = |d: &Self| {
            i128::from(d.months) * 2_629_746 + i128::from(d.days) * 86_400 + i128::from(d.seconds)
        };
        let parts = |d: &Self| (d.nanoseconds, d.months, d.days);
        length(self)
            .cmp(&length(other))
            .then_with(|| parts(self).cmp(&parts(other)))
    }

    pub(crate) fn add(self, other: Self, sign: i64) -> Result<Self> {
        let mut sum = Sum::default();
        for (duration, sign) in [(self, 1), (other, sign)] {
            sum.add(Amount::Whole(duration.months), Unit::Months(sign))?;
            sum.add(Amount::Whole(duration.days), Unit::Days(sign))?;
            sum.nanoseconds += duration.clock() * i128::from(sign);
        }
        sum.finish()
    }

    /// Multiplies or divides every part. `None` if `by` is not a number.
    pub(crate) fn scale(self, by: &Value, divide: bool) -> Option<Result<Self>> {
        let by = Amount::of(by)?;
        let scale = |part: i64| match by {
            Amount::Whole(by) if !divide => part
                .checked_mul(by)
                .map(Amount::Whole)
                .ok_or_else(too_large),
            Amount::Whole(0) => Err(failed(
                ErrorKind::Argument,
                "DivisionByZero",
                "division by zero",
            )),
            Amount::Whole(by) => Ok(match part.checked_rem(by) {
                Some(0) => Amount::Whole(part / by),
                _ => Amount::Decimal(approximate(part) / approximate(by)),
            }),
            Amount::Decimal(by) if divide => Ok(Amount::Decimal(approximate(part) / by)),
            Amount::Decimal(by) => Ok(Amount::Decimal(approximate(part) * by)),
        };
        let result = || {
            let mut sum = Sum::default();
            sum.add(scale(self.months)?, Unit::Months(1))?;
            sum.add(scale(self.days)?, Unit::Days(1))?;
            sum.add(scale(self.seconds)?, Unit::Nanoseconds(SECOND))?;
            sum.add(scale(self.nanoseconds)?, Unit::Nanoseconds(1))?;
            sum.finish()
        };
        Some(result())
    }

    /// Reads `P1Y2M3W4DT5H6M7.8S` or `P2012-02-02T14:37:21.545`.
    fn parse(text: &str) -> Option<Result<Self>> {
        let rest = text.strip_prefix('P')?;
        let (date, time) = match rest.split_once('T') {
            Some((_, "")) => return None,
            Some((date, time)) => (date, time),
            None => (rest, ""),
        };
        let mut sum = Sum::default();
        if form(date).0 == "dddd-dd-dd" {
            let mut numbers = BTreeMap::new();
            read_date(date, &mut numbers)?;
            if !time.is_empty() {
                read_time(time, &mut numbers)?;
            }
            for (name, number) in numbers {
                let unit = DURATION_UNITS
                    .iter()
                    .find(|(n, _)| n.strip_suffix('s') == Some(name))?;
                if let Err(error) = sum.add(Amount::Whole(number), unit.1) {
                    return Some(Err(error));
                }
            }
            return Some(sum.finish());
        }
        let date_units = [
            ("Y", "years"),
            ("M", "months"),
            ("W", "weeks"),
            ("D", "days"),
        ];
        let time_units = [("H", "hours"), ("M", "minutes"), ("S", "seconds")];
        let mut found = false;
        for (mut text, units) in [(date, &date_units[..]), (time, &time_units[..])] {
            for (letter, name) in units {
                let Some((number, rest)) = text.split_once(letter) else {
                    continue;
                };
                let digits = number.strip_prefix(['-', '+']).unwrap_or(number);
                let is_number = |c: char| c.is_ascii_digit() || c == '.' || c == ',';
                if !digits.starts_with(|c: char| c.is_ascii_digit())
                    || !digits.chars().all(is_number)
                {
                    return None;
                }
                let amount = match number.parse() {
                    Ok(number) => Amount::Whole(number),
                    Err(_) => Amount::Decimal(number.replace(',', ".").parse().ok()?),
                };
                let unit = DURATION_UNITS.iter().find(|(n, _)| n == name)?.1;
                if let Err(error) = sum.add(amount, unit) {
                    return Some(Err(error));
                }
                (text, found) = (rest, true);
            }
            if !text.is_empty() {
                return None;
            }
        }
        found.then(|| sum.finish())
    }
}

/// `duration(value)`.
pub(crate) fn make_duration(value: &Value) -> Result<Value> {
    match value {
        Value::Duration(duration) => Ok(Value::Duration(*duration)),
        Value::String(text) => text.parse().map(Value::Duration),
        Value::Map(map) => {
            let mut sum = Sum::default();
            for (name, value) in map {
                let Some((_, unit)) = DURATION_UNITS.iter().find(|(n, _)| n == name) else {
                    let name = name.escape_debug();
                    return Err(invalid(format!("`{name}` is no part of a duration")));
                };
                let Some(amount) = Amount::of(value) else {
                    let message = format!("`{name}` has to be a number, not {}", value.type_name());
                    return Err(failed(ErrorKind::Type, "InvalidArgumentType", message));
                };
                sum.add(amount, *unit)?;
            }
            sum.finish().map(Value::Duration)
        }
        other => {
            let message = format!("`duration` does not take {}", other.type_name());
            Err(failed(ErrorKind::Type, "InvalidArgumentType", message))
        }
    }
}

/// The units that a difference is counted in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Between {
    /// As many months as fit, then days, then seconds.
    Everything,
    Months,
    Days,
    Seconds,
}

/// `duration.between(from, to)` and so on.
///
/// A value without a date gets that of the other one, and so does one without a zone.
pub(crate) fn between(unit: Between, from: &Value, to: &Value) -> Result<Value> {
    let (from, to) = (Parts::expect(from)?, Parts::expect(to)?);
    let moment = |own: &Parts, other: &Parts| {
        let date = own.date.or(other.date).unwrap_or(Date { days: 0 });
        let local = LocalDateTime::new(date, own.time.unwrap_or(MIDNIGHT));
        let zone = own.zone.clone().or(other.zone.clone()).unwrap_or_default();
        Ok::<_, Error>((zone.at_local(local)?, zone))
    };
    let ((mut start, zone), (end, _)) = (moment(&from, &to)?, moment(&to, &from)?);
    let end = zone.at_instant(end.instant())?;
    let mut difference = Sum::default();
    if matches!(unit, Between::Everything | Between::Months) {
        difference.months = months_between(start.local, end.local);
        let date = start.local.date.add_months(difference.months)?;
        start = zone.at_local(LocalDateTime::new(date, start.local.time))?;
    }
    if matches!(unit, Between::Everything | Between::Days) {
        let days = (end.local.total() - start.local.total()) / i128::from(DAY);
        difference.days = i64::try_from(days).map_err(|_| too_large())?;
        let date = start.local.date.add_days(difference.days)?;
        start = zone.at_local(LocalDateTime::new(date, start.local.time))?;
    }
    if matches!(unit, Between::Everything | Between::Seconds) {
        difference.nanoseconds = end.instant() - start.instant();
    }
    difference.finish().map(Value::Duration)
}

/// The whole months between two moments.
fn months_between(from: LocalDateTime, to: LocalDateTime) -> i64 {
    let ((year, month, day), (to_year, to_month, to_day)) = (from.date.parts(), to.date.parts());
    let months = (to_year - year) * 12 + to_month - month;
    match (to_day, to.time).cmp(&(day, from.time)) {
        Ordering::Less if months > 0 => months - 1,
        Ordering::Greater if months < 0 => months + 1,
        _ => months,
    }
}

/// Adds a duration to a date or a time. `None` if `value` is neither.
pub(crate) fn shift(value: &Value, by: Duration, sign: i64) -> Option<Result<Value>> {
    let clock = by.clock() * i128::from(sign);
    let move_date = |date: Date| {
        let months = by.months.checked_mul(sign).ok_or_else(too_large)?;
        let days = by.days.checked_mul(sign).ok_or_else(too_large)?;
        date.add_months(months)?.add_days(days)
    };
    let result = || {
        Ok(match value {
            Value::Date(date) => {
                // A date keeps only whole days.
                let days = i64::try_from(clock / i128::from(DAY)).map_err(|_| too_large())?;
                Value::Date(move_date(*date)?.add_days(days)?)
            }
            Value::LocalTime(time) => Value::LocalTime(time.add(clock)),
            Value::Time(time) => Value::Time(Time {
                local: time.local.add(clock),
                ..*time
            }),
            Value::LocalDateTime(both) => {
                let moved = LocalDateTime::new(move_date(both.date)?, both.time);
                Value::LocalDateTime(LocalDateTime::from_total(moved.total() + clock)?)
            }
            Value::DateTime(all) => {
                let zone = Zone {
                    name: all.zone.clone(),
                    offset: all.offset,
                };
                let moved = LocalDateTime::new(move_date(all.local.date)?, all.local.time);
                Value::DateTime(zone.at_instant(zone.at_local(moved)?.instant() + clock)?)
            }
            _ => Value::Null,
        })
    };
    Parts::of(value).map(|_| result())
}

/// `value.year` and so on. `None` if there is no such component.
pub(crate) fn component(value: &Value, name: &str) -> Option<Value> {
    if let Value::Duration(duration) = value {
        return duration_component(*duration, name);
    }
    let Parts { date, time, zone } = Parts::of(value)?;
    if let (Some(date), true) = (date, DATE_COMPONENTS.contains(&name)) {
        return Some(Value::Integer(match name {
            "year" => date.year(),
            "quarter" => (date.month() - 1) / 3 + 1,
            "month" => date.month(),
            "week" => date.week().1,
            "weekYear" => date.week().0,
            "day" => date.day(),
            "ordinalDay" => date.ordinal(),
            "dayOfQuarter" => date.days - date.quarter_start().ok()?.days + 1,
            _ => date.weekday(),
        }));
    }
    let own = time?.nanoseconds;
    let number = match name {
        "hour" => own / HOUR,
        "minute" => own / MINUTE % 60,
        "second" => own / SECOND % 60,
        "millisecond" => own % SECOND / 1_000_000,
        "microsecond" => own % SECOND / 1000,
        "nanosecond" => own % SECOND,
        _ => {
            let zone = zone?;
            let instant = match value {
                Value::DateTime(all) => Some(all.instant()),
                _ => None,
            };
            let since = |unit: i64| i64::try_from(instant?.div_euclid(unit.into())).ok();
            return Some(match name {
                "timezone" => match &zone.name {
                    Some(name) => name.to_string().into(),
                    None => ShownOffset(zone.offset).to_string().into(),
                },
                "offset" => ShownOffset(zone.offset).to_string().into(),
                "offsetMinutes" => Value::Integer((zone.offset / 60).into()),
                "offsetSeconds" => Value::Integer(zone.offset.into()),
                "epochSeconds" => Value::Integer(since(SECOND)?),
                "epochMillis" => Value::Integer(since(1_000_000)?),
                _ => return None,
            });
        }
    };
    Some(Value::Integer(number))
}

const DATE_COMPONENTS: [&str; 10] = [
    "year",
    "quarter",
    "month",
    "week",
    "weekYear",
    "day",
    "ordinalDay",
    "dayOfQuarter",
    "dayOfWeek",
    "weekDay",
];

fn duration_component(duration: Duration, name: &str) -> Option<Value> {
    let Duration {
        months,
        days,
        seconds,
        nanoseconds,
    } = duration;
    let in_unit = |unit: i64| i64::try_from(duration.clock().div_euclid(unit.into())).ok();
    Some(Value::Integer(match name {
        "years" => months / 12,
        "quarters" => months / 3,
        "months" => months,
        "weeks" => days / 7,
        "days" => days,
        "hours" => seconds / 3600,
        "minutes" => seconds / 60,
        "seconds" => seconds,
        "milliseconds" => in_unit(1_000_000)?,
        "microseconds" => in_unit(1000)?,
        "nanoseconds" => in_unit(1)?,
        "quartersOfYear" => months / 3 % 4,
        "monthsOfQuarter" => months % 3,
        "monthsOfYear" => months % 12,
        "daysOfWeek" => days % 7,
        "minutesOfHour" => seconds / 60 % 60,
        "secondsOfMinute" => seconds % 60,
        "millisecondsOfSecond" => nanoseconds / 1_000_000,
        "microsecondsOfSecond" => nanoseconds / 1000,
        "nanosecondsOfSecond" => nanoseconds,
        _ => return None,
    }))
}

/// `datetime.fromepoch(seconds, nanoseconds)`.
pub(crate) fn from_epoch(seconds: i64, nanoseconds: i64) -> Result<Value> {
    let instant = i128::from(seconds) * i128::from(SECOND) + i128::from(nanoseconds);
    Zone::default().at_instant(instant).map(Value::DateTime)
}

// Text forms

impl fmt::Display for Date {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (year, month, day) = self.parts();
        match year {
            0..=9999 => write!(f, "{year:04}")?,
            10_000.. => write!(f, "+{year}")?,
            _ => write!(f, "-{:04}", -year)?,
        }
        write!(f, "-{month:02}-{day:02}")
    }
}

impl fmt::Display for LocalTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let own = self.nanoseconds;
        write!(f, "{:02}:{:02}", own / HOUR, own / MINUTE % 60)?;
        if own % MINUTE != 0 {
            write!(f, ":{:02}", own / SECOND % 60)?;
        }
        // Three digits at a time, as other tools do it.
        match own % SECOND {
            0 => Ok(()),
            rest if rest % 1_000_000 == 0 => write!(f, ".{:03}", rest / 1_000_000),
            rest if rest % 1000 == 0 => write!(f, ".{:06}", rest / 1000),
            rest => write!(f, ".{rest:09}"),
        }
    }
}

/// An offset in seconds as `+01:00`.
struct ShownOffset(i32);

impl fmt::Display for ShownOffset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0 == 0 {
            return f.write_str("Z");
        }
        let offset = self.0.abs();
        let sign = if self.0 < 0 { '-' } else { '+' };
        write!(f, "{sign}{:02}:{:02}", offset / 3600, offset / 60 % 60)?;
        if offset % 60 == 0 {
            Ok(())
        } else {
            write!(f, ":{:02}", offset % 60)
        }
    }
}

impl fmt::Display for Time {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}", self.local, ShownOffset(self.offset))
    }
}

impl fmt::Display for LocalDateTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}T{}", self.date, self.time)
    }
}

impl fmt::Display for DateTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}", self.local, ShownOffset(self.offset))?;
        match &self.zone {
            Some(zone) => write!(f, "[{}]", zone.escape_debug()),
            None => Ok(()),
        }
    }
}

impl fmt::Display for Duration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if *self == Self::default() {
            return f.write_str("PT0S");
        }
        let write = |f: &mut fmt::Formatter<'_>, number: i128, letter: char| match number {
            0 => Ok(()),
            number => write!(f, "{number}{letter}"),
        };
        f.write_str("P")?;
        write(f, (self.months / 12).into(), 'Y')?;
        write(f, (self.months % 12).into(), 'M')?;
        write(f, self.days.into(), 'D')?;
        let clock = self.clock();
        if clock == 0 {
            return Ok(());
        }
        f.write_str("T")?;
        write(f, clock / i128::from(HOUR), 'H')?;
        write(f, clock / i128::from(MINUTE) % 60, 'M')?;
        let rest = clock % i128::from(MINUTE);
        let fraction = (rest % i128::from(SECOND)).unsigned_abs();
        if fraction == 0 {
            return write(f, rest / i128::from(SECOND), 'S');
        }
        let sign = if rest < 0 { "-" } else { "" };
        let fraction = format!("{fraction:09}");
        let seconds = (rest / i128::from(SECOND)).unsigned_abs();
        write!(f, "{sign}{seconds}.{}S", fraction.trim_end_matches('0'))
    }
}

macro_rules! from_str {
    ($($type:ident),*) => {$(
        impl FromStr for $type {
            type Err = Error;

            /// Reads the form that [`fmt::Display`] writes and the others of ISO 8601.
            fn from_str(text: &str) -> Result<Self> {
                // Only a time with the name of a zone would need to know today's date.
                match parse(Type::$type, text, 0)? {
                    Value::$type(value) => Ok(value),
                    other => Err(invalid(format!("`{other}` has another type"))),
                }
            }
        }
    )*};
}
from_str!(Date, LocalTime, Time, LocalDateTime, DateTime);

impl FromStr for Duration {
    type Err = Error;

    /// Reads the form that [`fmt::Display`] writes, also with decimals and weeks.
    fn from_str(text: &str) -> Result<Self> {
        Self::parse(text).unwrap_or_else(|| {
            let start: String = text.chars().take(50).collect();
            Err(invalid(format!(
                "`{}` is not a duration",
                start.escape_debug()
            )))
        })
    }
}

// Errors

fn invalid(message: impl Into<String>) -> Error {
    failed(ErrorKind::Argument, "InvalidArgumentValue", message)
}

fn needs(name: &str, larger: &str) -> Error {
    invalid(format!("`{name}` needs `{larger}` too"))
}

fn not_a_zone(value: &Value) -> Error {
    let message = format!("a time zone is a string, not {}", value.type_name());
    failed(ErrorKind::Type, "InvalidArgumentType", message)
}

fn unknown_unit(unit: &str, wanted: Type) -> Error {
    let start: String = unit.chars().take(50).collect();
    invalid(format!(
        "{} cannot be cut at a `{}`",
        wanted.name(),
        start.escape_debug()
    ))
}

fn out_of_range(what: &str, range: &RangeInclusive<i64>) -> Error {
    let message = format!("{what} has to be from {} to {}", range.start(), range.end());
    failed(ErrorKind::Argument, "NumberOutOfRange", message)
}

fn too_large() -> Error {
    failed(
        ErrorKind::Argument,
        "NumberOutOfRange",
        "the date or duration is too large",
    )
}
