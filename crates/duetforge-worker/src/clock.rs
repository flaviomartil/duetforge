//! Clock abstraction so reservation/deadline/cap logic is testable without sleeping.
//!
//! The the ledger takes `clock=time.time` and tests inject `lambda: self.now`.
//! Port equivalent: [`Clock::now_secs`] (unix seconds, matching the ledger's
//! integer-second timestamps), [`SystemClock`] for production, [`FakeClock`]
//! for tests (advance manually, exactly like the `self.now += …`).

use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

/// Source of "now" in unix seconds.
pub trait Clock: Send + Sync {
    fn now_secs(&self) -> i64;
}

/// Wall clock (production wiring).
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_secs(&self) -> i64 {
        match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(d) => d.as_secs() as i64,
            // Clock before epoch: saturate rather than panic in a request path.
            Err(_) => 0,
        }
    }
}

/// Manually advanced clock for tests. Clone shares the same cell.
#[derive(Debug, Clone)]
pub struct FakeClock {
    now: Arc<Mutex<i64>>,
}

impl FakeClock {
    pub fn new(now: i64) -> Self {
        Self {
            now: Arc::new(Mutex::new(now)),
        }
    }

    /// Move time forward by `secs` (the tests do `self.now += 121` etc.).
    pub fn advance(&self, secs: i64) {
        let mut guard = self.now.lock().unwrap_or_else(|p| p.into_inner());
        *guard += secs;
    }

    pub fn set(&self, now: i64) {
        let mut guard = self.now.lock().unwrap_or_else(|p| p.into_inner());
        *guard = now;
    }
}

impl Clock for FakeClock {
    fn now_secs(&self) -> i64 {
        *self.now.lock().unwrap_or_else(|p| p.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fake_clock_advances_and_shares_cell() {
        let clock = FakeClock::new(200_000);
        let clone = clock.clone();
        assert_eq!(clock.now_secs(), 200_000);
        clone.advance(121);
        assert_eq!(clock.now_secs(), 200_121);
        clock.set(5);
        assert_eq!(clone.now_secs(), 5);
    }

    #[test]
    fn system_clock_is_sane() {
        assert!(SystemClock.now_secs() > 1_000_000_000);
    }
}
