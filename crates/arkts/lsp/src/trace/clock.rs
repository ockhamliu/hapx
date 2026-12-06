//! The recorder's time source.
//!
//! The trace needs two different clocks and must not conflate them: a **wall
//! clock** in UTC, which stamps each line and (captured once, at session
//! creation) names the session file, and a **monotonic** counter, which
//! measures how the session progressed and must not jump when the system clock
//! is corrected. Both come from one injectable source so a hermetic test can
//! pin a minute/day boundary, a clock rewind and an elapsed time without
//! sleeping.

use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// The time source one recorder session reads.
pub trait TraceClock: Send + Sync + 'static {
    /// Milliseconds since the Unix epoch, in UTC (negative before 1970).
    fn unix_millis(&self) -> i64;
    /// Milliseconds since the session began, monotonic, never decreasing.
    fn elapsed_millis(&self) -> u64;
}

/// The production clock: the system's wall clock plus an [`Instant`] origin.
#[derive(Debug)]
pub struct SystemClock {
    origin: Instant,
}

impl SystemClock {
    /// A clock whose monotonic origin is now.
    pub fn new() -> SystemClock {
        SystemClock {
            origin: Instant::now(),
        }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        SystemClock::new()
    }
}

impl TraceClock for SystemClock {
    fn unix_millis(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| i64::try_from(duration.as_millis()).unwrap_or(i64::MAX))
            .unwrap_or(0)
    }

    fn elapsed_millis(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_millis()).unwrap_or(u64::MAX)
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

    use super::*;

    /// A clock the test moves by hand: wall time and monotonic time are set
    /// independently, so a rewind is a wall-clock move backwards while the
    /// monotonic counter keeps rising.
    #[derive(Debug, Default)]
    pub(crate) struct ManualClock {
        unix_millis: AtomicI64,
        elapsed_millis: AtomicU64,
    }

    impl ManualClock {
        pub(crate) fn new(unix_millis: i64) -> ManualClock {
            ManualClock {
                unix_millis: AtomicI64::new(unix_millis),
                elapsed_millis: AtomicU64::new(0),
            }
        }

        pub(crate) fn set_unix_millis(&self, unix_millis: i64) {
            self.unix_millis.store(unix_millis, Ordering::SeqCst);
        }

        pub(crate) fn advance(&self, millis: u64) {
            self.elapsed_millis.fetch_add(millis, Ordering::SeqCst);
        }
    }

    impl TraceClock for ManualClock {
        fn unix_millis(&self) -> i64 {
            self.unix_millis.load(Ordering::SeqCst)
        }

        fn elapsed_millis(&self) -> u64 {
            self.elapsed_millis.load(Ordering::SeqCst)
        }
    }
}
