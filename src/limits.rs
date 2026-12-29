//! Stops a query that takes too long or keeps too much in memory.

use std::cell::Cell;
use std::time::{Duration, Instant};

use crate::error::{ErrorKind, Result, failed};

/// How many ticks pass between two looks at the clock. A look takes longer than most
/// ticks.
const TICKS: u32 = 64;

/// How much a query may use, for [`Database::run_within`](crate::Database::run_within).
/// By default there is no limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct Limits {
    /// How long it may run. Waiting for another query that writes does not count, and
    /// neither does storing the changes at the end.
    pub time: Option<Duration>,
    /// How many rows it may keep in memory at once. Groups and the values that `collect`
    /// and `DISTINCT` keep count like rows.
    pub rows: Option<usize>,
}

/// Watches over the limits of one query while it runs.
#[derive(Debug, Default)]
pub(crate) struct Watch {
    end: Option<Instant>,
    limits: Limits,
    ticks: Cell<u32>,
}

impl Watch {
    pub(crate) fn new(limits: Limits) -> Self {
        Self {
            // A time that no clock can show never comes.
            end: limits
                .time
                .and_then(|time| Instant::now().checked_add(time)),
            limits,
            ticks: Cell::new(0),
        }
    }

    /// Fails if the time is over. Every loop that can go on for long calls this.
    #[inline]
    pub(crate) fn tick(&self) -> Result<()> {
        let Some(end) = self.end else { return Ok(()) };
        let ticks = self.ticks.get().wrapping_add(1);
        self.ticks.set(ticks);
        if ticks.is_multiple_of(TICKS) && Instant::now() >= end {
            let time = self.limits.time.unwrap_or_default();
            let message = format!("the query took longer than {time:?}");
            return Err(failed(ErrorKind::LimitExceeded, "TimeLimit", message));
        }
        Ok(())
    }

    /// Fails if a query may not keep this many rows.
    #[inline]
    pub(crate) fn keep(&self, rows: usize) -> Result<()> {
        match self.limits.rows {
            Some(most) if rows > most => {
                let message = format!("the query keeps more than {most} rows in memory");
                Err(failed(ErrorKind::LimitExceeded, "RowLimit", message))
            }
            _ => Ok(()),
        }
    }
}
