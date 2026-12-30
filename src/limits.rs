//! Stops a query that takes too long, keeps too much in memory, or is not wanted any more.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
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

/// All that can end a query early.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Bounds<'a> {
    pub(crate) limits: Limits,
    pub(crate) stop: Option<&'a AtomicBool>,
}

/// Watches over the bounds of one query while it runs.
#[derive(Debug, Default)]
pub(crate) struct Watch<'a> {
    /// Whether there is anything to look for from time to time.
    looks: bool,
    end: Option<Instant>,
    bounds: Bounds<'a>,
    ticks: Cell<u32>,
}

impl<'a> Watch<'a> {
    /// Fails if the query should stop before it has begun.
    pub(crate) fn new(bounds: Bounds<'a>) -> Result<Self> {
        // A time that no clock can show never comes.
        let time = bounds.limits.time;
        let end = time.and_then(|time| Instant::now().checked_add(time));
        let watch = Self {
            looks: end.is_some() || bounds.stop.is_some(),
            end,
            bounds,
            ticks: Cell::new(0),
        };
        watch.check_stop()?;
        Ok(watch)
    }

    /// Fails if the time is over or somebody stopped the query. Every loop that can go on
    /// for long calls this.
    #[inline]
    pub(crate) fn tick(&self) -> Result<()> {
        if self.looks { self.count() } else { Ok(()) }
    }

    /// Apart from [`Self::tick`], as it would make queries without bounds slower there.
    #[inline(never)]
    fn count(&self) -> Result<()> {
        let ticks = self.ticks.get().wrapping_add(1);
        self.ticks.set(ticks);
        if ticks.is_multiple_of(TICKS) {
            self.look()
        } else {
            Ok(())
        }
    }

    fn look(&self) -> Result<()> {
        self.check_stop()?;
        if self.end.is_some_and(|end| Instant::now() >= end) {
            let time = self.bounds.limits.time.unwrap_or_default();
            let message = format!("the query took longer than {time:?}");
            return Err(failed(ErrorKind::LimitExceeded, "TimeLimit", message));
        }
        Ok(())
    }

    fn check_stop(&self) -> Result<()> {
        match self.bounds.stop {
            Some(stop) if stop.load(Ordering::Relaxed) => {
                let message = "the query was stopped";
                Err(failed(ErrorKind::Stopped, "Stopped", message))
            }
            _ => Ok(()),
        }
    }

    /// Fails if a query may not keep this many rows.
    #[inline]
    pub(crate) fn keep(&self, rows: usize) -> Result<()> {
        match self.bounds.limits.rows {
            Some(most) if rows > most => {
                let message = format!("the query keeps more than {most} rows in memory");
                Err(failed(ErrorKind::LimitExceeded, "RowLimit", message))
            }
            _ => Ok(()),
        }
    }
}
