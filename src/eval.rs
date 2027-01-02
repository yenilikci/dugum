use std::borrow::Cow;
use std::cmp::Ordering;
use std::slice::from_ref;

use crate::ast::{Operator, Quantifier};
use crate::engine::Engine;
use crate::error::{Error, ErrorKind, Result, failed};
use crate::functions::{not_a_map, number};
use crate::plan::Expr;
use crate::row::{Row, Slot};
use crate::temporal;
use crate::value::Value;

impl Engine<'_> {
    /// The value of an expression. The row has the same length afterwards.
    #[allow(
        clippy::too_many_lines,
        reason = "one short arm for each kind of expression"
    )]
    pub(crate) fn eval(&self, expr: &Expr, row: &mut Row) -> Result<Value> {
        Ok(match expr {
            Expr::Constant(value) => value.clone(),
            Expr::Parameter(name) => self.parameter(name)?.clone(),
            Expr::Slot(slot) => Value::clone(&row[*slot]),
            Expr::List(items) => Value::List(self.eval_all(items, row)?),
            Expr::Map(entries) => self.map(entries, row)?,
            Expr::Property(inner, name) => match &**inner {
                Expr::Slot(slot) => self.property(&row[*slot], name)?,
                inner => self.property(&*self.look(inner, row)?, name)?,
            },
            Expr::Index(inner, index) => {
                let index = self.eval(index, row)?;
                self.index(&*self.look(inner, row)?, &index)?
            }
            Expr::Slice(list, from, to) => {
                let from = from.as_ref().map(|e| self.eval(e, row)).transpose()?;
                let to = to.as_ref().map(|e| self.eval(e, row)).transpose()?;
                slice(&*self.look(list, row)?, from, to)?
            }
            Expr::HasLabels(inner, labels) => match self.eval(inner, row)? {
                Value::Null => Value::Null,
                Value::Node(node) => {
                    let mut all = true;
                    for label in labels {
                        all = all
                            && match self.graph.find_name(label)? {
                                Some(label) => self.graph.has_label(node.id, label)?,
                                None => false,
                            };
                    }
                    Value::Boolean(all)
                }
                Value::Relationship(relationship) => {
                    let kind = self.kind(relationship.id)?;
                    Value::Boolean(labels.iter().all(|label| *label == kind))
                }
                other => return Err(wrong_type("a node", &other)),
            },
            Expr::Not(inner) => from_truth(self.truth(inner, row)?.map(|b| !b)),
            Expr::Negate(inner) => match self.eval(inner, row)? {
                Value::Null => Value::Null,
                Value::Integer(i) => Value::Integer(i.checked_neg().ok_or_else(overflow)?),
                Value::Float(x) => Value::Float(-x),
                other => return Err(wrong_type("a number", &other)),
            },
            Expr::Plus(inner) => match self.eval(inner, row)? {
                value @ (Value::Null | Value::Integer(_) | Value::Float(_)) => value,
                other => return Err(wrong_type("a number", &other)),
            },
            Expr::IsNull(inner) => Value::Boolean(self.eval(inner, row)?.is_null()),
            Expr::Binary(operator, a, b) => self.binary(*operator, a, b, row)?,
            Expr::Comparisons(first, rest) => {
                let mut left = self.eval(first, row)?;
                let mut all = Some(true);
                for (operator, right) in rest {
                    let right = self.eval(right, row)?;
                    all = and(all, compare(*operator, &left, &right));
                    left = right;
                }
                from_truth(all)
            }
            Expr::Case {
                input,
                whens,
                otherwise,
            } => {
                let input = input.as_ref().map(|e| self.eval(e, row)).transpose()?;
                for (when, then) in whens {
                    let chosen = match &input {
                        Some(input) => input.equals(&self.eval(when, row)?),
                        None => self.truth(when, row)?,
                    };
                    if chosen == Some(true) {
                        return self.eval(then, row);
                    }
                }
                match otherwise {
                    Some(otherwise) => self.eval(otherwise, row)?,
                    None => Value::Null,
                }
            }
            Expr::Call(function, arguments) => {
                let value = if let [argument] = &arguments[..] {
                    function.call(self, from_ref(&*self.look(argument, row)?))?
                } else {
                    function.call(self, &self.eval_all(arguments, row)?)?
                };
                self.graph.watch.check(&value)?;
                value
            }
            Expr::Comprehension { list, test, result } => {
                self.comprehension(list, test.as_deref(), result.as_deref(), row)?
            }
            Expr::Quantified {
                quantifier,
                list,
                test,
            } => {
                let Some(items) = self.list(list, row)? else {
                    return Ok(Value::Null);
                };
                let (mut yes, mut no, mut unknown) = (0, 0, 0);
                let held = self.graph.watch.held();
                self.graph.watch.hold(&items)?;
                for item in items {
                    self.graph.watch.tick()?;
                    match Self::with_item(item, row, |row| self.truth(test, row))? {
                        Some(true) => yes += 1,
                        Some(false) => no += 1,
                        None => unknown += 1,
                    }
                }
                self.graph.watch.release(held);
                from_truth(match quantifier {
                    Quantifier::All if no > 0 => Some(false),
                    Quantifier::Any if yes > 0 => Some(true),
                    Quantifier::None if yes > 0 => Some(false),
                    Quantifier::Single if yes > 1 => Some(false),
                    _ if unknown > 0 => None,
                    Quantifier::All | Quantifier::None => Some(true),
                    Quantifier::Any => Some(false),
                    Quantifier::Single => Some(yes == 1),
                })
            }
            Expr::Pattern(pattern) => {
                let mut found = false;
                self.matches(pattern, row.clone(), &mut |_| {
                    found = true;
                    Ok(false)
                })?;
                Value::Boolean(found)
            }
            Expr::PatternComprehension { pattern, result } => {
                let mut results = Vec::new();
                let held = self.graph.watch.held();
                self.matches(pattern, row.clone(), &mut |row| {
                    let value = self.eval(result, row)?;
                    self.graph.watch.hold(from_ref(&value))?;
                    results.push(value);
                    Ok(true)
                })?;
                self.graph.watch.release(held);
                Value::List(results)
            }
            Expr::Exists(parts) => {
                let mut found = false;
                for steps in parts {
                    found = found || !self.read(steps, vec![row.clone()])?.0.is_empty();
                }
                Value::Boolean(found)
            }
        })
    }

    // These are apart because a larger [`Self::eval`] is slower for all expressions.

    #[inline(never)]
    fn map(&self, entries: &[(String, Expr)], row: &mut Row) -> Result<Value> {
        let held = self.graph.watch.held();
        let entries = entries.iter().map(|(name, value)| {
            let value = self.eval(value, row)?;
            self.graph.watch.hold(from_ref(&value))?;
            Ok((name.clone(), value))
        });
        let map = Value::Map(entries.collect::<Result<_>>()?);
        self.graph.watch.release(held);
        Ok(map)
    }

    #[inline(never)]
    fn comprehension(
        &self,
        list: &Expr,
        test: Option<&Expr>,
        result: Option<&Expr>,
        row: &mut Row,
    ) -> Result<Value> {
        let Some(items) = self.list(list, row)? else {
            return Ok(Value::Null);
        };
        let mut results = Vec::new();
        let held = self.graph.watch.held();
        self.graph.watch.hold(&items)?;
        for item in items {
            self.graph.watch.tick()?;
            let value = Self::with_item(item, row, |row| {
                if let Some(test) = test
                    && self.truth(test, row)? != Some(true)
                {
                    return Ok(None);
                }
                match result {
                    Some(result) => self.eval(result, row).map(Some),
                    None => Ok(row.last().map(|slot| Value::clone(slot))),
                }
            })?;
            if let Some(value) = value {
                self.graph.watch.hold(from_ref(&value))?;
                results.push(value);
            }
        }
        self.graph.watch.release(held);
        Ok(Value::List(results))
    }

    /// The same as [`Self::eval`], without a copy of what is there already. A list can be
    /// long, and a query can look into it once for each row. Inside of [`Self::eval`] it would
    /// make all expressions slower.
    #[inline(never)]
    fn look<'v>(&'v self, expr: &'v Expr, row: &'v mut Row) -> Result<Cow<'v, Value>> {
        Ok(match expr {
            Expr::Constant(value) => Cow::Borrowed(value),
            Expr::Parameter(name) => Cow::Borrowed(self.parameter(name)?),
            Expr::Slot(slot) => Cow::Borrowed(&row[*slot]),
            expr => Cow::Owned(self.eval(expr, row)?),
        })
    }

    /// A new row of these values. Rows go on sharing what a variable has.
    pub(crate) fn project(&self, exprs: &[Expr], row: &mut Row) -> Result<Row> {
        if self.graph.watch.measures() {
            return self.project_measured(exprs, row);
        }
        // Quicker than to collect them.
        let mut slots = Vec::with_capacity(exprs.len());
        for expr in exprs {
            slots.push(self.slot(expr, row)?);
        }
        Ok(slots)
    }

    #[cold]
    #[inline(never)]
    fn project_measured(&self, exprs: &[Expr], row: &mut Row) -> Result<Row> {
        let held = self.graph.watch.held();
        let slots = exprs.iter().map(|expr| {
            let slot = self.slot(expr, row)?;
            self.graph.watch.hold_row(from_ref(&slot))?;
            Ok(slot)
        });
        let slots = slots.collect();
        self.graph.watch.release(held);
        slots
    }

    #[inline]
    fn slot(&self, expr: &Expr, row: &mut Row) -> Result<Slot> {
        Ok(match expr {
            Expr::Slot(slot) => row[*slot].clone(),
            expr => self.eval(expr, row)?.into(),
        })
    }

    pub(crate) fn eval_all(&self, exprs: &[Expr], row: &mut Row) -> Result<Vec<Value>> {
        if !self.graph.watch.measures() {
            return exprs.iter().map(|expr| self.eval(expr, row)).collect();
        }
        let held = self.graph.watch.held();
        let values = exprs.iter().map(|expr| {
            let value = self.eval(expr, row)?;
            self.graph.watch.hold(from_ref(&value))?;
            Ok(value)
        });
        let values = values.collect();
        self.graph.watch.release(held);
        values
    }

    /// The value of a condition; `None` is null.
    pub(crate) fn truth(&self, expr: &Expr, row: &mut Row) -> Result<Option<bool>> {
        match self.eval(expr, row)? {
            Value::Boolean(b) => Ok(Some(b)),
            Value::Null => Ok(None),
            other => Err(wrong_type("true or false", &other)),
        }
    }

    fn list(&self, expr: &Expr, row: &mut Row) -> Result<Option<Vec<Value>>> {
        match self.eval(expr, row)? {
            Value::List(items) => Ok(Some(items)),
            Value::Null => Ok(None),
            other => Err(wrong_type("a list", &other)),
        }
    }

    /// Runs `run` with the item in the slot after the row.
    fn with_item<T>(
        item: Value,
        row: &mut Row,
        run: impl FnOnce(&mut Row) -> Result<T>,
    ) -> Result<T> {
        row.push(item.into());
        let result = run(row);
        row.pop();
        result
    }

    pub(crate) fn property(&self, value: &Value, name: &str) -> Result<Value> {
        let found = match value {
            Value::Null => return Ok(Value::Null),
            Value::Map(map) => return Ok(map.get(name).cloned().unwrap_or(Value::Null)),
            Value::Date(_)
            | Value::LocalTime(_)
            | Value::Time(_)
            | Value::LocalDateTime(_)
            | Value::DateTime(_)
            | Value::Duration(_) => {
                return temporal::component(value, name).ok_or_else(|| {
                    let message = format!("{} has no `{name}`", value.type_name());
                    failed(ErrorKind::Argument, "InvalidArgumentValue", message)
                });
            }
            Value::Node(node) => self.graph.node_property(node.id, name)?,
            Value::Relationship(relationship) => {
                self.graph.relationship_property(relationship.id, name)?
            }
            other => {
                let message = format!("{} has no property `{name}`", other.type_name());
                return Err(failed(ErrorKind::Type, "InvalidArgumentType", message));
            }
        };
        Ok(found.ok_or_else(deleted)?.unwrap_or(Value::Null))
    }

    fn index(&self, inner: &Value, index: &Value) -> Result<Value> {
        match (inner, index) {
            (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
            (Value::List(items), Value::Integer(i)) => {
                let at = if *i < 0 {
                    i.saturating_add_unsigned(items.len() as u64)
                } else {
                    *i
                };
                let item = usize::try_from(at).ok().and_then(|at| items.get(at));
                Ok(item.cloned().unwrap_or(Value::Null))
            }
            (Value::List(_), other) => {
                let message = format!(
                    "the index of a list is an integer, not {}",
                    other.type_name()
                );
                Err(failed(
                    ErrorKind::Type,
                    "ListElementAccessByNonInteger",
                    message,
                ))
            }
            (Value::Map(_) | Value::Node(_) | Value::Relationship(_), Value::String(name)) => {
                self.property(inner, name)
            }
            (Value::Map(_) | Value::Node(_) | Value::Relationship(_), other) => {
                let message = format!("the key of a map is a string, not {}", other.type_name());
                Err(failed(
                    ErrorKind::Type,
                    "MapElementAccessByNonString",
                    message,
                ))
            }
            _ => Err(wrong_type("a list or a map", inner)),
        }
    }

    fn binary(&self, operator: Operator, a: &Expr, b: &Expr, row: &mut Row) -> Result<Value> {
        match operator {
            Operator::And => {
                let a = self.truth(a, row)?;
                if a == Some(false) {
                    return Ok(Value::Boolean(false));
                }
                return Ok(from_truth(and(a, self.truth(b, row)?)));
            }
            Operator::Or => {
                let a = self.truth(a, row)?;
                if a == Some(true) {
                    return Ok(Value::Boolean(true));
                }
                let b = self.truth(b, row)?;
                return Ok(from_truth(match (a, b) {
                    (_, Some(true)) => Some(true),
                    (Some(false), Some(false)) => Some(false),
                    _ => None,
                }));
            }
            Operator::Xor => {
                let (a, b) = (self.truth(a, row)?, self.truth(b, row)?);
                return Ok(from_truth(a.zip(b).map(|(a, b)| a != b)));
            }
            Operator::In => return self.is_in(a, b, row),
            _ => {}
        }
        if self.graph.watch.measures() {
            return self.measured(operator, a, b, row);
        }
        let (a, b) = (self.eval(a, row)?, self.eval(b, row)?);
        operate(operator, a, b)
    }

    /// The same with a limit for the memory: the first value counts while the second is
    /// computed, and there has to be room for the result.
    #[cold]
    #[inline(never)]
    fn measured(&self, operator: Operator, a: &Expr, b: &Expr, row: &mut Row) -> Result<Value> {
        let a = self.eval(a, row)?;
        let held = self.graph.watch.held();
        self.graph.watch.hold(from_ref(&a))?;
        let b = self.eval(b, row)?;
        self.graph.watch.release(held);
        let value = operate(operator, a, b)?;
        self.graph.watch.check(&value)?;
        Ok(value)
    }

    #[inline(never)]
    fn is_in(&self, item: &Expr, list: &Expr, row: &mut Row) -> Result<Value> {
        let item = self.eval(item, row)?;
        contains(&item, &*self.look(list, row)?)
    }

    /// The properties of a node or relationship, or the map itself.
    pub(crate) fn properties(
        &self,
        value: &Value,
    ) -> Result<std::collections::BTreeMap<String, Value>> {
        let stored = match value {
            Value::Map(map) => return Ok(map.clone()),
            Value::Node(node) => self.graph.node(node.id)?.map(|r| r.properties),
            Value::Relationship(r) => self.graph.relationship(r.id)?.map(|r| r.properties),
            other => return not_a_map(other),
        };
        let stored = stored.ok_or_else(deleted)?;
        stored
            .into_iter()
            .map(|(name, value)| Ok((self.graph.name(name)?, value)))
            .collect()
    }
}

fn from_truth(truth: Option<bool>) -> Value {
    truth.map_or(Value::Null, Value::Boolean)
}

fn and(a: Option<bool>, b: Option<bool>) -> Option<bool> {
    match (a, b) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), Some(true)) => Some(true),
        _ => None,
    }
}

fn compare(operator: Operator, a: &Value, b: &Value) -> Option<bool> {
    let is_nan = |v: &Value| matches!(v, Value::Float(x) if x.is_nan());
    let order = match operator {
        Operator::Equal => return a.equals(b),
        Operator::NotEqual => return a.equals(b).map(|equal| !equal),
        _ => a.compare(b)?,
    };
    if is_nan(a) || is_nan(b) {
        return Some(false);
    }
    Some(match operator {
        Operator::Less => order == Ordering::Less,
        Operator::LessOrEqual => order != Ordering::Greater,
        Operator::Greater => order == Ordering::Greater,
        _ => order != Ordering::Less,
    })
}

fn contains(item: &Value, list: &Value) -> Result<Value> {
    let items = match list {
        Value::List(items) => items,
        Value::Null => return Ok(Value::Null),
        other => return Err(wrong_type("a list", other)),
    };
    let mut unknown = false;
    for other in items {
        match item.equals(other) {
            Some(true) => return Ok(Value::Boolean(true)),
            Some(false) => {}
            None => unknown = true,
        }
    }
    Ok(if unknown {
        Value::Null
    } else {
        Value::Boolean(false)
    })
}

fn slice(list: &Value, from: Option<Value>, to: Option<Value>) -> Result<Value> {
    let items = match list {
        Value::List(items) => items,
        Value::Null => return Ok(Value::Null),
        other => return Err(wrong_type("a list", other)),
    };
    let mut ends = [0, items.len()];
    for (end, value) in ends.iter_mut().zip([from, to]) {
        match value {
            None => {}
            Some(Value::Null) => return Ok(Value::Null),
            Some(Value::Integer(i)) => {
                let at = if i < 0 {
                    i.saturating_add_unsigned(items.len() as u64).max(0)
                } else {
                    i
                };
                *end = usize::try_from(at).unwrap_or(usize::MAX).min(items.len());
            }
            Some(other) => return Err(wrong_type("an integer", &other)),
        }
    }
    let [from, to] = ends;
    Ok(Value::List(items[from.min(to)..to].to_vec()))
}

#[inline]
fn operate(operator: Operator, a: Value, b: Value) -> Result<Value> {
    match operator {
        Operator::StartsWith | Operator::EndsWith | Operator::Contains => Ok(match (&a, &b) {
            (Value::String(a), Value::String(b)) => Value::Boolean(match operator {
                Operator::StartsWith => a.starts_with(b.as_str()),
                Operator::EndsWith => a.ends_with(b.as_str()),
                _ => a.contains(b.as_str()),
            }),
            _ => Value::Null,
        }),
        Operator::Add
        | Operator::Subtract
        | Operator::Multiply
        | Operator::Divide
        | Operator::Remainder
        | Operator::Power => calculate(operator, a, b),
        _ => Ok(from_truth(compare(operator, &a, &b))),
    }
}

fn calculate(operator: Operator, a: Value, b: Value) -> Result<Value> {
    if operator == Operator::Add {
        match (a, b) {
            (Value::Null, _) | (_, Value::Null) => return Ok(Value::Null),
            (Value::List(mut a), Value::List(b)) => {
                a.extend(b);
                return Ok(Value::List(a));
            }
            (Value::List(mut a), b) => {
                a.push(b);
                return Ok(Value::List(a));
            }
            (a, Value::List(mut b)) => {
                b.insert(0, a);
                return Ok(Value::List(b));
            }
            (Value::String(a), Value::String(b)) => return Ok(Value::String(a + &b)),
            (Value::String(a), b @ (Value::Integer(_) | Value::Float(_))) => {
                return Ok(Value::String(format!("{a}{b}")));
            }
            (a @ (Value::Integer(_) | Value::Float(_)), Value::String(b)) => {
                return Ok(Value::String(format!("{a}{b}")));
            }
            (a, b) => return arithmetic(operator, &a, &b),
        }
    }
    if a.is_null() || b.is_null() {
        Ok(Value::Null)
    } else {
        arithmetic(operator, &a, &b)
    }
}

/// Arithmetic with durations. `None` if there is none for these values.
fn calculate_time(operator: Operator, a: &Value, b: &Value) -> Option<Result<Value>> {
    match (operator, a, b) {
        (Operator::Add, Value::Duration(a), Value::Duration(b)) => {
            Some(a.add(*b, 1).map(Value::Duration))
        }
        (Operator::Subtract, Value::Duration(a), Value::Duration(b)) => {
            Some(a.add(*b, -1).map(Value::Duration))
        }
        (Operator::Add, moment, Value::Duration(by))
        | (Operator::Add, Value::Duration(by), moment) => temporal::shift(moment, *by, 1),
        (Operator::Subtract, moment, Value::Duration(by)) => temporal::shift(moment, *by, -1),
        (Operator::Multiply, Value::Duration(a), by)
        | (Operator::Multiply, by, Value::Duration(a)) => {
            Some(a.scale(by, false)?.map(Value::Duration))
        }
        (Operator::Divide, Value::Duration(a), by) => Some(a.scale(by, true)?.map(Value::Duration)),
        _ => None,
    }
}

fn arithmetic(operator: Operator, a: &Value, b: &Value) -> Result<Value> {
    if let Some(result) = calculate_time(operator, a, b) {
        return result;
    }
    if let (Value::Integer(a), Value::Integer(b)) = (a, b)
        && operator != Operator::Power
    {
        if *b == 0 && matches!(operator, Operator::Divide | Operator::Remainder) {
            return Err(failed(
                ErrorKind::Argument,
                "DivisionByZero",
                "division by zero",
            ));
        }
        let result = match operator {
            Operator::Add => a.checked_add(*b),
            Operator::Subtract => a.checked_sub(*b),
            Operator::Multiply => a.checked_mul(*b),
            Operator::Divide => a.checked_div(*b),
            // Only `i64::MIN % -1` overflows, and its result is 0.
            _ => Some(a.wrapping_rem(*b)),
        };
        return result.map(Value::Integer).ok_or_else(overflow);
    }
    let operand = |value: &Value| number("", value).map_err(|_| wrong_type("a number", value));
    let (a, b) = (operand(a)?, operand(b)?);
    Ok(Value::Float(match operator {
        Operator::Add => a + b,
        Operator::Subtract => a - b,
        Operator::Multiply => a * b,
        Operator::Divide => a / b,
        Operator::Remainder => a % b,
        _ => a.powf(b),
    }))
}

pub(crate) fn wrong_type(wanted: &str, found: &Value) -> Error {
    let message = format!("expected {wanted}, found {}", found.type_name());
    failed(ErrorKind::Type, "InvalidArgumentType", message)
}

pub(crate) fn overflow() -> Error {
    failed(
        ErrorKind::Argument,
        "NumberOutOfRange",
        "the result does not fit into an integer",
    )
}

pub(crate) fn deleted() -> Error {
    let message = "this node or relationship was deleted earlier in the query";
    failed(ErrorKind::EntityNotFound, "DeletedEntityAccess", message)
}
