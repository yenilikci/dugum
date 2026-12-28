use std::collections::BTreeSet;

use crate::error::{ErrorKind, Result, failed};
use crate::eval::overflow;
use crate::functions::number;
use crate::plan::{Aggregate, AggregateKind};
use crate::value::{Key, Value};

/// The running result of one aggregate in one group.
pub(crate) struct Accumulator {
    kind: AggregateKind,
    /// The values so far, if only different ones count.
    seen: Option<BTreeSet<Key>>,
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

impl Accumulator {
    pub(crate) fn new(aggregate: &Aggregate) -> Self {
        let kind = aggregate.kind;
        Self {
            kind,
            seen: aggregate.distinct.then(BTreeSet::new),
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

    pub(crate) fn add(&mut self, value: Value, extra: Option<&Value>) -> Result<()> {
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
        if let Some(seen) = &mut self.seen
            && !seen.insert(Key(vec![value.clone()]))
        {
            return Ok(());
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
                let value = number("avg", &value)?;
                let difference = value - self.mean;
                self.mean += difference / self.length();
                self.squares += difference * (value - self.mean);
            }
            AggregateKind::Least => {
                if self.value.is_null() || value.order(&self.value).is_lt() {
                    self.value = value;
                }
            }
            AggregateKind::Greatest => {
                if self.value.is_null() || value.order(&self.value).is_gt() {
                    self.value = value;
                }
            }
            AggregateKind::Collect => self.items.push(value),
            AggregateKind::PercentileContinuous | AggregateKind::PercentileDiscrete => {
                number("percentile", &value)?;
                self.items.push(value);
            }
        }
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
