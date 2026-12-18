//! Controllable test clock shared across test binaries.
//!
//! Moved from `src/daemon/orchestration/active_run.rs`: a test
//! double for [`caduceus::Clock`] with no production callers, so
//! it lives with the other fixtures instead of carrying
//! `#[cfg_attr(not(test), allow(dead_code))]` in `src/`.

// Module-level allow retained per #623 item-3 decision
// (2026-12-18): shared fixture compiled into multiple test
// binaries; items unused in a given binary are normal. See
// `tests/fixtures/mod.rs` for the standing policy.
#![allow(dead_code)]

use caduceus::Clock;
use chrono::{DateTime, Utc};

/// Controllable clock for deterministic testing. Holds an
/// `Arc<Mutex<i64>>` so clones share the same time source.
/// Use [`FakeClock::advance`] and [`FakeClock::set`] to control
/// the reported time.
#[derive(Clone, Debug)]
pub struct FakeClock {
    now_unix: std::sync::Arc<std::sync::Mutex<i64>>,
}

impl FakeClock {
    /// Create a new fake clock at Unix epoch 0.
    pub fn new() -> Self {
        Self {
            now_unix: std::sync::Arc::new(std::sync::Mutex::new(0)),
        }
    }

    /// Create a new fake clock at the given Unix timestamp.
    pub fn at(unix: i64) -> Self {
        Self {
            now_unix: std::sync::Arc::new(std::sync::Mutex::new(unix)),
        }
    }

    /// Advance the clock by `seconds`.
    pub fn advance(&self, seconds: i64) {
        let mut val = self.now_unix.lock().expect("fake clock lock");
        *val += seconds;
    }

    /// Set the clock to an exact Unix timestamp.
    pub fn set(&self, unix: i64) {
        let mut val = self.now_unix.lock().expect("fake clock lock");
        *val = unix;
    }

    fn read(&self) -> i64 {
        *self.now_unix.lock().expect("fake clock lock")
    }
}

impl Default for FakeClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for FakeClock {
    fn now(&self) -> DateTime<Utc> {
        let unix = self.read();
        DateTime::from_timestamp(unix, 0).unwrap_or_default()
    }
}
