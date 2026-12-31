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
    /// Classify a live observation. Elapsed resets are
    /// [`Self::Normal`]. `remaining == 0` is [`Self::Exhausted`]
    /// even when `limit` is missing; percentage tiers need a
    /// positive limit.
    pub fn from_info(info: &RateLimitInfo, now: DateTime<Utc>) -> Self {
        if info.reset_at(now) <= now {
            return Self::Normal;
        }
        if info.remaining == 0 {
            return Self::Exhausted;
        }
        let Some(limit) = info.limit.filter(|limit| *limit > 0) else {
            return Self::Normal;
        };
        if u64::from(info.remaining) * 100 < u64::from(limit) * 5 {
            return Self::ReserveForPublish;
        }
        if u64::from(info.remaining) * 100 < u64::from(limit) * 20 {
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

/// Same-window dominance matching [`crate::state::meta::RateLimitObservation::is_newer_than`].
fn observation_dominates(info: &RateLimitInfo, prev: &RateLimitInfo) -> bool {
    info.reset_at_unix > prev.reset_at_unix
        || (info.reset_at_unix == prev.reset_at_unix
            && (info.remaining < prev.remaining
                || (info.remaining == prev.remaining && info.observed_at > prev.observed_at)))
}

impl RateLimitTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a header observation for `bucket`. Persistent state
    /// accepts only a dominating same-window snapshot so an
    /// out-of-order success cannot un-shed the bucket. Tick-local
    /// remaining:0 stays sticky within the bucket.
    pub fn observe(&self, bucket: &str, info: RateLimitInfo) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        match state.buckets.get(bucket) {
            Some(prev) if !observation_dominates(&info, prev) => {}
            _ => {
                state.buckets.insert(bucket.to_string(), info.clone());
            }
        }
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
        state
            .tick
            .values()
            .min_by_key(|info| info.reset_at_unix)
            .cloned()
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
    /// Expired reset windows are dropped so the set stays bounded.
    pub fn should_warn(
        &self,
        bucket: &str,
        reset_at_unix: i64,
        tier: RateLimitBudgetTier,
        now_unix: i64,
    ) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return true;
        };
        state.warned.retain(|(_, reset, _)| *reset > now_unix);
        state
            .warned
            .insert((bucket.to_string(), reset_at_unix, tier))
    }
}
