//! Bounded concurrency worker pool with per-target exclusion and a
//! per-repository concurrency cap.
//!
//! The [`Pool`] gates all worker dispatch through a combination of:
//!
//! - A `tokio::sync::Semaphore` sized by `worker_parallelism` for global
//!   slot control.
//! - A per-repo counting semaphore sized by the per-repo cap
//!   (`per_repo_parallelism`, default 1): at most that many workers
//!   for one repository may be in flight at once **per pool
//!   process**, across distinct targets. Overlapping tick
//!   processes each apply their own cap (likewise the global
//!   semaphore), so host-wide same-repo concurrency can reach
//!   cap × overlapping processes; the per-target lease below is
//!   what keeps host-wide same-repo concurrency safe.
//! - A [`RepoExclusionMap`](super::exclusion::RepoExclusionMap) keyed
//!   by admission identity (the per-target lease key) that refuses a
//!   second concurrent admission for the identical target inside the
//!   process.
//! - When configured, a host-wide [`LeaseStore`](super::leases::LeaseStore)
//!   consulted before the in-process gates, keyed per target (one PR
//!   revision or one issue) with fencing tokens; this promotes the
//!   per-target exclusion from process-local to host-local so two
//!   overlapping cron ticks cannot execute the same revision twice.
//!
//! Precedence (#578): the effective same-repo concurrency per
//! process is `min(global permits available, per-repo cap)`.
//! Raising `worker_parallelism` alone widens execution across
//! repositories; overlapping same-repo targets additionally
//! requires raising the per-repo cap. At the default cap of 1
//! the pool preserves the one-worker-per-repository bound
//! (contended admissions now defer via the caller's requeue
//! path instead of waiting in-process).
//!
//! The [`Admission`] guard releases the global semaphore permit, the
//! per-repo cap permit, the per-target mutex guard, and (when
//! configured) the lease on drop.
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use chrono::Utc;
use tokio::sync::{OwnedMutexGuard, OwnedSemaphorePermit, Semaphore};

use super::exclusion::RepoExclusionMap;
use super::leases::{LeaseGuard, LeaseStore};
use crate::infra::error::CaduceusError;

/// Configuration for pool drain behaviour.
#[derive(Clone, Copy, Debug)]
pub struct DrainConfig {
    /// Maximum time to wait for in-flight workers to complete during
    /// a drain, in seconds.
    pub drain_timeout: Duration,
    /// Maximum time to wait for a semaphore permit before returning
    /// `PoolSaturated`, in milliseconds.
    pub backpressure_budget: Duration,
}

impl DrainConfig {
    /// Build a `DrainConfig` from integer config values.
    pub fn from_seconds_and_ms(drain_timeout_seconds: u64, backpressure_budget_ms: u64) -> Self {
        Self {
            drain_timeout: Duration::from_secs(drain_timeout_seconds),
            backpressure_budget: Duration::from_millis(backpressure_budget_ms),
        }
    }
}

/// Observable state of the worker pool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PoolState {
    /// No workers are currently active.
    Idle,
    /// `n` workers are active but capacity remains.
    Active(u32),
    /// All permits are held; no further slots available.
    Saturated,
    /// Drain has been triggered; new admissions are rejected.
    Draining,
}

impl std::fmt::Display for PoolState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PoolState::Idle => write!(f, "idle"),
            PoolState::Active(n) => write!(f, "active({n})"),
            PoolState::Saturated => write!(f, "saturated"),
            PoolState::Draining => write!(f, "draining"),
        }
    }
}

/// Outcome of [`Pool::admit`].
///
/// `Admitted` holds a global permit guard, a per-repo cap permit, a
/// per-target exclusion guard, and optionally a lease guard — all
/// released on drop.
pub enum Admission {
    /// Admission succeeded. The caller holds a global semaphore
    /// permit, a per-repo cap permit, a per-target exclusion lock,
    /// and (when the pool was built with a `LeaseStore`) a host-wide
    /// per-target lease. All four are released when this value is
    /// dropped.
    Admitted {
        _permit: OwnedSemaphorePermit,
        _repo_permit: OwnedSemaphorePermit,
        _exclusion: OwnedMutexGuard<()>,
        _lease: Option<LeaseGuard>,
    },
    /// Pool is saturated or admission timed out.
    PoolSaturated { current_depth: u32, max_depth: u32 },
    /// Drain is in progress; admission rejected.
    DrainTimeout { timed_out_run_ids: Vec<String> },
}

impl std::fmt::Debug for Admission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Admission::Admitted { .. } => f.debug_struct("Admission::Admitted").finish(),
            Admission::PoolSaturated {
                current_depth,
                max_depth,
            } => f
                .debug_struct("Admission::PoolSaturated")
                .field("current_depth", current_depth)
                .field("max_depth", max_depth)
                .finish(),
            Admission::DrainTimeout { timed_out_run_ids } => f
                .debug_struct("Admission::DrainTimeout")
                .field("timed_out_run_ids", timed_out_run_ids)
                .finish(),
        }
    }
}

/// Bounded concurrency worker pool with per-target exclusion and a
/// per-repository concurrency cap.
///
/// The pool is shared across tick dispatches via `Arc<Pool>`. The
/// design is in-memory only for the semaphores and exclusion map —
/// they reset on daemon restart, which is safe because scheduler
/// leases already guard against concurrent scheduler transactions.
/// When configured with a `LeaseStore`, the per-target lease
/// persists across restarts so overlapping ticks on different
/// processes (or the same process after a crash before TTL expiry)
/// cannot execute the same revision twice concurrently.
///
/// Same-repo concurrency is bounded by BOTH knobs: the global
/// semaphore (`worker_parallelism`) and the per-repo cap
/// ([`Pool::with_per_repo_parallelism`], default 1). The effective
/// same-repo concurrency is `min(global permits available,
/// per-repo cap)`.
pub struct Pool {
    /// Global slot counter. Sized by `worker_parallelism`.
    semaphore: Arc<Semaphore>,
    /// Maximum number of permits (worker_parallelism).
    max_permits: u32,
    /// Per-repository concurrency cap. At most this many distinct
    /// targets of one repository may be in flight at once.
    /// Default 1 (historical serialisation).
    per_repo_cap: u32,
    /// Lazily created per-repo counting semaphores, each sized
    /// `per_repo_cap`, keyed by lower-cased `owner/repo`.
    repo_permits: Mutex<HashMap<String, Arc<Semaphore>>>,
    /// Per-target exclusion locks, keyed by admission identity
    /// (the per-target lease key).
    excl_map: RepoExclusionMap,
    /// Draining flag. Once set, `admit` returns `DrainTimeout`.
    draining: std::sync::Mutex<bool>,
    /// Drain configuration.
    drain_config: DrainConfig,
    /// Optional host-wide lease store. When `Some`, `admit` consults
    /// the lease store before the in-process gates so the
    /// per-target exclusion (same revision never twice concurrently)
    /// is enforced across all processes sharing the store.
    /// Wrapped in `OnceLock` so the SQLite connection is opened
    /// lazily — only the first `admit` call touches disk. Idle
    /// ticks (no admissions) don't create `state.db`.
    lease_store: Option<Arc<OnceLock<Arc<Mutex<LeaseStore>>>>>,
    /// State dir used to lazily open the lease store on first
    /// admission. Set by `with_lease_store_dir`.
    lease_store_dir: Option<PathBuf>,
    /// TTL for leases acquired from `lease_store`. Default 600s.
    worker_lease_ttl: Duration,
    /// Identity used as the lease `owner_id`. Composed once per pool
    /// from `pid@start_unix_secs` so a recycled PID cannot collide
    /// with a stale lease within the TTL window.
    worker_owner_id: String,
}

impl std::fmt::Debug for Pool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pool")
            .field("max_permits", &self.semaphore.available_permits())
            .field("per_repo_cap", &self.per_repo_cap)
            .field("drain_config", &self.drain_config)
            .finish()
    }
}

impl Pool {
    /// Create a new pool with `parallelism` global slots and the
    /// given drain configuration. The per-repo cap defaults to 1
    /// (historical one-worker-per-repository behaviour); raise it
    /// with [`Pool::with_per_repo_parallelism`]. No lease store is
    /// configured — the in-process exclusion map is the only
    /// per-target gate. Production cron ticks build the pool via
    /// [`Pool::with_lease_store_dir`] so per-target exclusion is
    /// enforced host-wide.
    pub fn new(parallelism: u32, drain_config: DrainConfig) -> Self {
        Self {
            semaphore: Arc::new(Semaphore::new(parallelism as usize)),
            max_permits: parallelism,
            per_repo_cap: 1,
            repo_permits: Mutex::new(HashMap::new()),
            excl_map: RepoExclusionMap::new(),
            draining: std::sync::Mutex::new(false),
            drain_config,
            lease_store: None,
            lease_store_dir: None,
            worker_lease_ttl: Duration::from_secs(600),
            worker_owner_id: format!("{}@{}", std::process::id(), Utc::now().timestamp()),
        }
    }

    /// Builder: attach a host-wide lease store by state directory
    /// path. The connection is opened lazily on the first `admit`
    /// call (via `OnceLock`); idle ticks that never admit anything
    /// won't touch disk and won't create `state.db`.
    ///
    /// The supplied `worker_lease_ttl` is the TTL on every acquired
    /// lease and bounds the worst-case leak when a worker panics
    /// between acquire and the RAII Drop of the `LeaseGuard`.
    pub fn with_lease_store_dir(mut self, state_dir: PathBuf, worker_lease_ttl: Duration) -> Self {
        self.lease_store = Some(Arc::new(OnceLock::new()));
        self.lease_store_dir = Some(state_dir);
        self.worker_lease_ttl = worker_lease_ttl;
        self
    }

    /// Builder: attach a host-wide lease store that's already been
    /// opened. The connection is used lazily on first `admit` call
    /// (via `OnceLock`); idle ticks that never admit anything won't
    /// touch the connection.
    ///
    /// Prefer `with_lease_store_dir` for production code paths so
    /// the open happens at first use. This builder is intended for
    /// tests that need to seed a pre-opened store.
    pub fn with_lease_store(
        mut self,
        store: Arc<Mutex<LeaseStore>>,
        worker_lease_ttl: Duration,
    ) -> Self {
        let cell = Arc::new(OnceLock::new());
        let _ = cell.set(Arc::clone(&store));
        self.lease_store = Some(cell);
        self.lease_store_dir = None;
        self.worker_lease_ttl = worker_lease_ttl;
        self
    }

    /// Builder: set the per-repository concurrency cap — the
    /// maximum number of distinct targets (PR revisions or issues)
    /// of one repository that may be in flight concurrently **in
    /// this process**. Default 1. A cap of 0 is clamped to 1
    /// (config load rejects 0; the clamp only guards hand-built
    /// pools).
    ///
    /// The cap binds independently of the global `max_permits`:
    /// effective same-repo concurrency per process is
    /// `min(global permits available, per_repo_cap)`. Overlapping
    /// processes each enforce their own cap.
    pub fn with_per_repo_parallelism(mut self, cap: u32) -> Self {
        self.per_repo_cap = cap.max(1);
        self
    }

    /// The configured per-repository concurrency cap.
    pub fn per_repo_parallelism(&self) -> u32 {
        self.per_repo_cap
    }

    /// Get or lazily create the counting semaphore for `repo_key`
    /// (already lower-cased by the caller), sized `per_repo_cap`.
    fn repo_semaphore(&self, repo_key: &str) -> Arc<Semaphore> {
        let mut permits = self.repo_permits.lock().expect("repo permits lock");
        permits
            .entry(repo_key.to_string())
            .or_insert_with(|| Arc::new(Semaphore::new(self.per_repo_cap as usize)))
            .clone()
    }

    /// Attempt to admit a new worker for the given `issue_key` and
    /// `repo_key`.
    ///
    /// The two arguments are intentionally distinct: `issue_key` is
    /// the per-target admission identity — what gets recorded in the
    /// lease store and used as the in-process exclusion key.
    /// Callers build it per target with a synthetic `repo:` prefix
    /// to keep the row self-documenting in `sqlite3` inspection,
    /// e.g. `repo:<owner>/<repo>#<pr>@<head_sha>` for a review or
    /// `repo:<owner>/<repo>#<issue>` for an issue fix. `repo_key`
    /// is the bare `<owner>/<repo>` slug used only for the per-repo
    /// concurrency cap (normalised to lower case in-pool; GitHub
    /// slugs are case-insensitive).
    ///
    /// The admission flow:
    /// 1. Check the draining flag — if set, return `DrainTimeout`.
    /// 2. If a `LeaseStore` is configured, acquire the per-target
    ///    lease for `issue_key`. `LeadershipContended` (the same
    ///    revision already executing host-wide) maps to
    ///    `PoolSaturated` so the dispatch loop's existing retry
    ///    path requeues instead of failing; `LeaseStale` is
    ///    propagated as-is so the operator sees a hard
    ///    infrastructure failure.
    /// 3. Try-lock the per-target exclusion (via `excl_map`, keyed
    ///    by `issue_key`). Failure means the identical target is
    ///    already admitted in-process: return `PoolSaturated`.
    /// 4. Try-acquire a per-repo cap permit for `repo_key` (this
    ///    process's cap). Failure means `per_repo_cap` distinct
    ///    targets of this repo are already in flight here: return
    ///    `PoolSaturated` scoped to the repo (held / cap; the
    ///    caller requeues; never a terminal failure).
    /// 5. Acquire a global semaphore permit within
    ///    `backpressure_budget`. On timeout, return
    ///    `PoolSaturated`.
    /// 6. On success, return `Admitted` with global permit + repo
    ///    permit + per-target exclusion + optional lease guards.
    ///
    /// The lease is acquired first so the host-wide gate fails fast
    /// without touching the heavier in-process primitives on
    /// contention. Steps 3–4 are non-blocking try-acquires, so a
    /// saturated repo never stalls dispatch of other repos'
    /// entries behind it. Every guard acquired so far is released
    /// by RAII `Drop` on the error paths (the lease via
    /// `LeaseGuard`'s `Drop` impl).
    pub async fn admit(&self, issue_key: &str, repo_key: &str) -> Result<Admission, CaduceusError> {
        // 1. Check draining flag.
        {
            let draining = self.draining.lock().expect("draining lock");
            if *draining {
                return Err(CaduceusError::DrainTimeout {
                    timed_out_run_ids: vec![],
                });
            }
        }

        // 2. Host-wide per-target lease (when configured). The
        // connection is opened lazily here (via the OnceLock) so
        // idle ticks that never reach this point don't create
        // state.db.
        let lease_guard = if let Some(store_cell) = &self.lease_store {
            // Resolve or lazily open the lease store on first use.
            let store_arc = if let Some(dir) = &self.lease_store_dir {
                store_cell.get_or_init(|| {
                    let opened = LeaseStore::open(dir).expect("lease store open");
                    Arc::new(Mutex::new(opened))
                })
            } else {
                // Pre-opened store from with_lease_store(); the OnceLock
                // was seeded in the constructor.
                store_cell
                    .get()
                    .expect("lease store should be pre-seeded by with_lease_store")
            };
            let lease = {
                let mut store = store_arc.lock().expect("lease store lock");
                match store.acquire(issue_key, &self.worker_owner_id, self.worker_lease_ttl) {
                    Ok(l) => l,
                    Err(CaduceusError::LeadershipContended { .. }) => {
                        // Map to PoolSaturated so the dispatch loop's
                        // existing handle_infra_or_retry + classify_error
                        // retry path handles this case unchanged.
                        return Err(CaduceusError::PoolSaturated {
                            current_depth: self.current_depth(),
                            max_depth: self.max_permits,
                        });
                    }
                    Err(e) => return Err(e),
                }
            };
            Some(LeaseGuard::new(
                Arc::clone(store_arc),
                lease.issue_key,
                lease.owner_id,
                lease.fencing_token,
            ))
        } else {
            None
        };

        // 3. Per-target exclusion (in-process). Keyed by the same
        // identity as the lease and try-locked, so a duplicate
        // admission for the identical revision fails fast (the
        // caller requeues) instead of queueing behind the holder
        // or — worse — running twice concurrently.
        let excl_lock = self.excl_map.get_or_init(issue_key);
        let excl_guard = match excl_lock.try_lock_owned() {
            Ok(guard) => guard,
            Err(_) => {
                tracing::warn!(
                    repo_key,
                    issue_key,
                    "same target already admitted in-process; admission deferred (requeue)"
                );
                return Err(CaduceusError::PoolSaturated {
                    current_depth: self.current_depth(),
                    max_depth: self.max_permits,
                });
            }
        };

        // 4. Per-repo concurrency cap. At most `per_repo_cap`
        // distinct targets of one repository may be in flight in
        // this process; beyond that the admission is deferred via
        // `PoolSaturated` (requeue with backoff), never a terminal
        // failure. The error payload is scoped to the binding
        // knob — repo permits held / per-repo cap — so operator
        // logs do not suggest free global permits are the issue.
        let repo_semaphore = self.repo_semaphore(&repo_key.to_ascii_lowercase());
        let repo_permit = match repo_semaphore.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                let repo_held = self
                    .per_repo_cap
                    .saturating_sub(repo_semaphore.available_permits() as u32);
                tracing::warn!(
                    repo_key,
                    issue_key,
                    per_repo_cap = self.per_repo_cap,
                    "per-repo concurrency cap reached; admission deferred (requeue)"
                );
                return Err(CaduceusError::PoolSaturated {
                    current_depth: repo_held,
                    max_depth: self.per_repo_cap,
                });
            }
        };

        // 5. Acquire a global semaphore permit within the
        // backpressure budget.
        let max_permits = self.max_permits;
        match tokio::time::timeout(
            self.drain_config.backpressure_budget,
            self.semaphore.clone().acquire_owned(),
        )
        .await
        {
            Ok(Ok(permit)) => Ok(Admission::Admitted {
                _permit: permit,
                _repo_permit: repo_permit,
                _exclusion: excl_guard,
                _lease: lease_guard,
            }),
            Ok(Err(_)) => {
                // Semaphore closed — treat as saturated. The
                // lease_guard (if any) is dropped here, releasing
                // the per-target lease via its Drop impl.
                Err(CaduceusError::PoolSaturated {
                    current_depth: self.current_depth(),
                    max_depth: max_permits,
                })
            }
            Err(_elapsed) => {
                // Timeout — backpressure budget exceeded. The
                // lease_guard (if any) is dropped here, releasing
                // the per-target lease via its Drop impl.
                Err(CaduceusError::PoolSaturated {
                    current_depth: self.current_depth(),
                    max_depth: max_permits,
                })
            }
        }
    }

    /// Trigger a graceful drain. Sets the draining flag so new
    /// admissions are rejected, then waits for all in-flight workers
    /// to release their permits by acquiring every permit from the
    /// semaphore.
    ///
    /// Returns the list of run IDs that timed out (currently empty
    /// since we don't have a lease store reference here; the caller
    /// manages the lease cancellation).
    pub async fn drain(&self) -> Vec<String> {
        // Set the draining flag.
        {
            let mut draining = self.draining.lock().expect("draining lock");
            *draining = true;
        }

        // Acquire all permits to wait for in-flight workers to complete.
        // tokio::sync::Semaphore does not have a "wait for zero" API, so
        // we acquire all permits sequentially. Each acquire blocks until
        // a permit is released by an in-flight worker.
        let max_permits = self.max_permits;
        let deadline = tokio::time::Instant::now() + self.drain_config.drain_timeout;

        for _ in 0..max_permits {
            if tokio::time::Instant::now() >= deadline {
                // Drain timeout reached; stop waiting.
                break;
            }
            let _ = tokio::time::timeout(
                deadline.saturating_duration_since(tokio::time::Instant::now()),
                self.semaphore.clone().acquire_owned(),
            )
            .await;
        }

        // All acquired permits are dropped at end of scope, restoring
        // the semaphore's capacity. The draining flag remains set so
        // new admits are still rejected.
        Vec::new()
    }

    /// Observe the current pool state without blocking.
    pub fn state(&self) -> PoolState {
        let draining = self.draining.lock().expect("draining lock");
        if *draining {
            return PoolState::Draining;
        }
        let max_permits = self.max_permits;
        let available = self.semaphore.available_permits() as u32;
        let active = max_permits.saturating_sub(available);

        if active == 0 {
            PoolState::Idle
        } else if active >= max_permits {
            PoolState::Saturated
        } else {
            PoolState::Active(active)
        }
    }

    /// Number of permits currently held (active workers).
    fn current_depth(&self) -> u32 {
        let max = self.max_permits;
        let available = self.semaphore.available_permits() as u32;
        max.saturating_sub(available)
    }
}
