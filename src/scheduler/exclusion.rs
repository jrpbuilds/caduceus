//! Per-target exclusion map.
//!
//! [`RepoExclusionMap`] wraps a `Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>`
//! and provides a single `get_or_init` method. The returned `Arc<tokio::sync::Mutex<()>>`
//! is shared across concurrent calls for the same key, so only one worker per
//! admission identity can hold the inner lock at a time. The pool keys this
//! map by the per-target lease key (one PR revision or one issue), not by
//! repository: distinct same-repo targets take distinct locks and may run
//! concurrently up to the pool's per-repo cap. The type name is historical
//! (it originally serialised whole repositories). Unreferenced entries
//! (`Arc::strong_count == 1`) are swept once the map exceeds
//! [`EXCLUSION_PRUNE_THRESHOLD`] so per-revision keys cannot grow for
//! the life of the process.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Sweep unreferenced exclusion keys once the map grows past this size.
pub const EXCLUSION_PRUNE_THRESHOLD: usize = 64;

/// Map of admission-identity keys to exclusion mutexes. Every admission
/// for the same target acquires the same `Arc<tokio::sync::Mutex<()>>`,
/// guaranteeing the same target never executes twice concurrently
/// in-process.
pub struct RepoExclusionMap {
    inner: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl RepoExclusionMap {
    /// Create an empty exclusion map.
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
        }
    }

    /// Get or initialise the exclusion mutex for `key`.
    /// The returned `Arc` is shared — concurrent calls with the same
    /// key see the same underlying mutex.
    pub fn get_or_init(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.inner.lock().expect("exclusion map lock");
        if map.len() >= EXCLUSION_PRUNE_THRESHOLD {
            map.retain(|_, lock| Arc::strong_count(lock) > 1);
        }
        map.entry(key.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    /// Number of exclusion keys currently retained.
    pub fn len(&self) -> usize {
        self.inner.lock().expect("exclusion map lock").len()
    }

    /// True when no exclusion keys are retained.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Default for RepoExclusionMap {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for RepoExclusionMap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RepoExclusionMap")
            .field("len", &self.inner.lock().expect("exclusion map lock").len())
            .finish()
    }
}
