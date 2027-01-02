use std::collections::BTreeSet;
use std::slice::from_ref;

use crate::dense::QuickSet;
use crate::error::{ErrorKind, Result, failed};
use crate::eval::overflow;
use crate::functions::number;
use crate::limits::Watch;
use crate::plan::{Aggregate, AggregateKind};
use crate::row::Key;
use crate::value::Value;

/// The running result of one aggregate in one group.
pub(crate) struct Accumulator {
    kind: AggregateKind,
    /// The values so far, if only different ones count.
    seen: Option<Seen>,
    count: i64,
    /// The sum, the least or the greatest value.
    value: Value,
    items: Vec<Value>,
    mean: f64,
    /// The sum of the squares of the differences from the mean.
    squares: f64,
    /// Which percentile, from 0 to 1.
    percentile: f64,
}

/// Different values. As long as they are all integers, a hash finds them.
#[derive(Default)]
struct Seen {
    integers: QuickSet<i64>,
    /// All values, once one of them was something else.
    values: BTreeSet<Key>,
}

impl Seen {
    /// Returns false if an equal value was there before.
    fn insert(&mut self, value: &Value) -> bool {
        if let Value::Integer(integer) = value
            && self.values.is_empty()
        {
            return self.integers.insert(*integer);
        }
        // A float can be equal to an integer.
        let integers = self.integers.drain();
        self.values
            .extend(integers.map(|integer| Key(vec![Value::Integer(integer).into()])));
        self.values.insert(Key(vec![value.clone().into()]))
    }
}

impl Accumulator {
    pub(crate) fn new(aggregate: &Aggregate) -> Self {
        let kind = aggregate.kind;
        Self {
            kind,
            seen: aggregate.distinct.then(Seen::default),
            count: 0,
            value: if kind == AggregateKind::Sum {
                Value::Integer(0)
            } else {
                Value::Null
            },
            items: Vec::new(),
            mean: 0.0,
            squares: 0.0,
            percentile: 0.0,
        }
    }

    /// How many values it holds on to.
    pub(crate) fn kept(&self) -> usize {
        let seen = self.seen.as_ref();
        self.items.len() + seen.map_or(0, |seen| seen.integers.len() + seen.values.len())
    }

    /// Counts this many rows, if they have a value.
    pub(crate) fn count(&mut self, has_value: bool, times: u64) {
        if has_value {
            self.count += i64::try_from(times).unwrap_or(i64::MAX);
        }
    }

    /// Fails if `watch` has no room for what it holds on to.
    pub(crate) fn add(
        &mut self,
        value: Value,
        extra: Option<&Value>,
        watch: &Watch<'_>,
    ) -> Result<()> {
        if let Some(extra) = extra {
            self.percentile = number("percentile", extra)?;
            if !(0.0..=1.0).contains(&self.percentile) {
                let message = "a percentile is a number from 0 to 1";
                return Err(failed(ErrorKind::Argument, "NumberOutOfRange", message));
            }
        }
        if value.is_null() {
            return Ok(());
        }
        if let Some(seen) = &mut self.seen {
            if !seen.insert(&value) {
                return Ok(());
            }
            watch.hold(from_ref(&value))?;
        }
        self.count += 1;
        match self.kind {
            AggregateKind::Count => {}
            AggregateKind::Sum => {
                self.value = match (&self.value, &value) {
                    (Value::Integer(a), Value::Integer(b)) => {
                        Value::Integer(a.checked_add(*b).ok_or_else(overflow)?)
                    }
                    (a, b) => Value::Float(number("sum", a)? + number("sum", b)?),
                }
            }
            AggregateKind::Average
            | AggregateKind::Deviation
            | AggregateKind::PopulationDeviation => {
                let name = match self.kind {
                    AggregateKind::Deviation => "stDev",
                    AggregateKind::PopulationDeviation => "stDevP",
                    _ => "avg",
                };
                let value = number(name, &value)?;
                let difference = value - self.mean;
                self.mean += difference / self.length();
                self.squares += difference * (value - self.mean);
            }
            AggregateKind::Least => {
                if self.value.is_null() || value.order(&self.value).is_lt() {
                    self.replace(value, watch)?;
                }
            }
            AggregateKind::Greatest => {
                if self.value.is_null() || value.order(&self.value).is_gt() {
                    self.replace(value, watch)?;
                }
            }
            AggregateKind::Collect => {
                watch.hold(from_ref(&value))?;
                self.items.push(value);
            }
            AggregateKind::PercentileContinuous | AggregateKind::PercentileDiscrete => {
                number("percentile", &value)?;
                watch.hold(from_ref(&value))?;
                self.items.push(value);
            }
        }
        Ok(())
    }

    /// Keeps a new least or greatest value.
    fn replace(&mut self, value: Value, watch: &Watch<'_>) -> Result<()> {
        if !self.value.is_null() {
            watch.let_go(from_ref(&self.value));
        }
        watch.hold(from_ref(&value))?;
        self.value = value;
        Ok(())
    }

    #[allow(clippy::cast_precision_loss, reason = "a count is far below 2^53")]
    fn length(&self) -> f64 {
        self.count as f64
    }

    pub(crate) fn finish(mut self) -> Result<Value> {
        Ok(match self.kind {
            AggregateKind::Count => Value::Integer(self.count),
            AggregateKind::Sum | AggregateKind::Least | AggregateKind::Greatest => self.value,
            AggregateKind::Average if self.count == 0 => Value::Null,
            AggregateKind::Average => Value::Float(self.mean),
            AggregateKind::Collect => Value::List(self.items),
            AggregateKind::Deviation if self.count < 2 => Value::Float(0.0),
            AggregateKind::Deviation => Value::Float((self.squares / (self.length() - 1.0)).sqrt()),
            AggregateKind::PopulationDeviation if self.count == 0 => Value::Float(0.0),
            AggregateKind::PopulationDeviation => {
                Value::Float((self.squares / self.length()).sqrt())
            }
            AggregateKind::PercentileContinuous | AggregateKind::PercentileDiscrete => {
                self.items.sort_by(Value::order);
                percentile(&self.items, self.percentile, self.kind)?
            }
        })
    }
}

/// `items` are sorted numbers.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "the places are between 0 and the number of items"
)]
fn percentile(items: &[Value], percentile: f64, kind: AggregateKind) -> Result<Value> {
    let Some(last) = items.len().checked_sub(1) else {
        return Ok(Value::Null);
    };
    if kind == AggregateKind::PercentileDiscrete {
        let place = (percentile * items.len() as f64).ceil() as usize;
        return Ok(items[place.saturating_sub(1).min(last)].clone());
    }
    let place = percentile * last as f64;
    let below = number("percentile", &items[place.floor() as usize])?;
    let above = number("percentile", &items[place.ceil() as usize])?;
    Ok(Value::Float(below + (above - below) * place.fract()))
}
