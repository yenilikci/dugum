//! The rows of a query while it runs.

use std::cmp::Ordering;
use std::ops::Deref;
use std::rc::Rc;

use crate::value::Value;

/// From this length on, sharing a list is worth the trouble.
const LONG: usize = 100;

pub(crate) type Row = Vec<Slot>;

/// A value in a row. The copies of a row share its long lists, as there can be a copy for
/// each item of them.
#[derive(Debug)]
pub(crate) enum Slot {
    Own(Value),
    Shared(Rc<Shared>),
}

#[derive(Debug)]
pub(crate) struct Shared {
    value: Value,
    size: usize,
}

impl Slot {
    pub(crate) const NULL: Self = Self::Own(Value::Null);

    #[cold]
    #[inline(never)]
    fn share(value: Value) -> Self {
        let size = value.size();
        Self::Shared(Rc::new(Shared { value, size }))
    }

    /// The value for its own, which is a copy if other rows have it too.
    pub(crate) fn into_value(self) -> Value {
        match self {
            Self::Own(value) => value,
            Self::Shared(shared) => match Rc::try_unwrap(shared) {
                Ok(shared) => shared.value,
                Err(shared) => shared.value.clone(),
            },
        }
    }

    /// About how many bytes the value takes in memory, even if it is shared: the answer of the
    /// query has a copy for each row.
    pub(crate) fn size(&self) -> usize {
        match self {
            Self::Own(value) => value.size(),
            Self::Shared(shared) => shared.size,
        }
    }

    #[inline]
    fn order(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Own(a), Self::Own(b)) => a.order(b),
            (Self::Shared(a), Self::Shared(b)) if Rc::ptr_eq(a, b) => Ordering::Equal,
            _ => Value::order(self, other),
        }
    }
}

impl Clone for Slot {
    #[inline]
    fn clone(&self) -> Self {
        match self {
            // The most common ones, without a call.
            Self::Own(Value::Null) => Self::NULL,
            Self::Own(Value::Integer(integer)) => Self::Own(Value::Integer(*integer)),
            Self::Own(value) => Self::Own(value.clone()),
            Self::Shared(shared) => Self::Shared(Rc::clone(shared)),
        }
    }
}

impl From<Value> for Slot {
    #[inline]
    fn from(value: Value) -> Self {
        match &value {
            Value::List(items) if items.len() >= LONG => Self::share(value),
            _ => Self::Own(value),
        }
    }
}

impl Deref for Slot {
    type Target = Value;

    #[inline]
    fn deref(&self) -> &Value {
        match self {
            Self::Own(value) => value,
            Self::Shared(shared) => &shared.value,
        }
    }
}

/// Values as a key: equal when `DISTINCT` treats them as one.
#[derive(Debug, Clone)]
pub(crate) struct Key(pub(crate) Row);

impl Ord for Key {
    fn cmp(&self, other: &Self) -> Ordering {
        for (a, b) in self.0.iter().zip(&other.0) {
            let order = a.order(b);
            if order.is_ne() {
                return order;
            }
        }
        self.0.len().cmp(&other.0.len())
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
