//! In-memory per-bucket GitHub rate-limit tracker.
//!
//! Buckets isolate PAT (`pat`), anonymous (`anon`), and App
//! installations (`inst:<id>`, falling back to `app:<app_id>`
//! before the owner map is warm). Persistent bucket state survives
//! ticks until GitHub's reset boundary; tick observations feed
//! [`crate::github::Client::last_rate_limit`].

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use chrono::{DateTime, Utc};

use super::response::RateLimitInfo;

/// Budget remaining relative to the installation/PAT limit.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum RateLimitBudgetTier {
    Normal,
    Conserve,
    ReserveForPublish,
    Exhausted,
}

impl RateLimitBudgetTier {
    /// Classify a live observation. Missing/zero limits and elapsed
    /// resets are [`Self::Normal`] so a stale snapshot cannot shed.
    pub fn from_info(info: &RateLimitInfo, now: DateTime<Utc>) -> Self {
        let Some(limit) = info.limit.filter(|limit| *limit > 0) else {
            return Self::Normal;
        };
        if info.reset_at(now) <= now {
            return Self::Normal;
        }
        if info.remaining == 0 {
            return Self::Exhausted;
        }
        if info.remaining.saturating_mul(100) < limit.saturating_mul(5) {
            return Self::ReserveForPublish;
        }
        if info.remaining.saturating_mul(100) < limit.saturating_mul(20) {
            return Self::Conserve;
        }
        Self::Normal
    }
}

#[derive(Debug, Default)]
struct TrackerState {
    buckets: HashMap<String, RateLimitInfo>,
    tick: HashMap<String, RateLimitInfo>,
    warned: HashSet<(String, i64, RateLimitBudgetTier)>,
}

/// Process-local rate-limit map keyed by [`AuthProvider::rate_limit_bucket`].
#[derive(Debug, Default)]
pub struct RateLimitTracker {
    state: Mutex<TrackerState>,
}

impl RateLimitTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a header observation for `bucket`. Tick-local
    /// remaining:0 is sticky within the bucket so a later success
    /// cannot hide exhaustion of that same credential.
    pub fn observe(&self, bucket: &str, info: RateLimitInfo) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        state.buckets.insert(bucket.to_string(), info.clone());
        match state.tick.get(bucket) {
            Some(prev) if prev.remaining == 0 && info.remaining > 0 => {}
            _ => {
                state.tick.insert(bucket.to_string(), info);
            }
        }
    }

    /// Drop tick-local observations. Persistent buckets stay until reset.
    pub fn clear_tick(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.tick.clear();
        }
    }

    /// Snapshot used by cadence / `StateMeta`. A single bucket keeps
    /// the historical remaining:0 stickiness. Multiple buckets report
    /// remaining:0 only when every tick observation is exhausted, so
    /// one spent installation cannot pause the others.
    pub fn last_tick_observation(&self) -> Option<RateLimitInfo> {
        let state = self.state.lock().ok()?;
        if state.tick.is_empty() {
            return None;
        }
        if state.tick.len() == 1 {
            return state.tick.values().next().cloned();
        }
        let any_remaining = state.tick.values().any(|info| info.remaining > 0);
        if any_remaining {
            return state
                .tick
                .values()
                .filter(|info| info.remaining > 0)
                .max_by_key(|info| info.observed_at)
                .cloned();
        }
        state.tick.values().next().cloned()
    }

    /// Persistent bucket snapshot if the GitHub reset is still ahead.
    pub fn current(&self, bucket: &str, now: DateTime<Utc>) -> Option<RateLimitInfo> {
        let state = self.state.lock().ok()?;
        let info = state.buckets.get(bucket)?.clone();
        if info.reset_at(now) <= now {
            None
        } else {
            Some(info)
        }
    }

    pub fn tier(&self, bucket: &str, now: DateTime<Utc>) -> RateLimitBudgetTier {
        match self.current(bucket, now) {
            Some(info) => RateLimitBudgetTier::from_info(&info, now),
            None => RateLimitBudgetTier::Normal,
        }
    }

    /// True the first time this `(bucket, reset, tier)` is warned.
    pub fn should_warn(&self, bucket: &str, reset_at_unix: i64, tier: RateLimitBudgetTier) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return true;
        };
        state
            .warned
            .insert((bucket.to_string(), reset_at_unix, tier))
    }
}
