//! Bounded-concurrency worker pool.
//!
//! Admission gates, in order: host-wide per-target lease (when a
//! [`LeaseStore`](super::leases::LeaseStore) is configured), in-process
//! per-target exclusion, per-repo cap (`per_repo_parallelism`, default
//! 1), then the global semaphore (`worker_parallelism`). Lease and
//! exclusion key on admission identity, so one target revision never
//! runs twice concurrently — host-wide with a lease store, else
//! process-local. Caps are per process, so host-wide same-repo
//! concurrency can reach cap × overlapping processes; the lease
//! bounds duplicate execution of the identical target, not
//! same-repo fan-out. [`Admission`] guards release every gate on drop.
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::Utc;
use tokio::sync::{OwnedMutexGuard, OwnedSemaphorePermit, Semaphore};

use super::exclusion::RepoExclusionMap;
use super::leases::{LeaseGuard, LeaseStore};
use crate::infra::error::CaduceusError;

#[derive(Clone, Copy, Debug)]
pub struct DrainConfig {
    pub drain_timeout: Duration,
    pub backpressure_budget: Duration,
}

impl DrainConfig {
    pub fn from_seconds_and_ms(drain_timeout_seconds: u64, backpressure_budget_ms: u64) -> Self {
        Self {
            drain_timeout: Duration::from_secs(drain_timeout_seconds),
            backpressure_budget: Duration::from_millis(backpressure_budget_ms),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PoolState {
    /// No workers are currently active.
    Idle,
    /// This many workers are active; capacity remains.
    Active(u32),
    /// All permits are held; no further slots available.
    Saturated,
    /// Drain triggered; new admissions are rejected.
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

/// Outcome of an admission attempt. Held permits and guards
/// release when the `Admitted` value is dropped.
pub enum Admission {
    /// Admission succeeded.
    Admitted {
        _permit: OwnedSemaphorePermit,
        _repo_permit: OwnedSemaphorePermit,
        _exclusion: OwnedMutexGuard<()>,
        _lease: Option<LeaseGuard>,
    },
    /// Saturated or timed out. `current_depth` is the global
    /// depth, or the per-repo held count on the per-repo-cap path.
    PoolSaturated { current_depth: u32, max_depth: u32 },
    /// Drain in progress; admission rejected.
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

type SharedLeaseStore = Arc<Mutex<LeaseStore>>;
type LazyLeaseStore = Arc<Mutex<Option<SharedLeaseStore>>>;

/// Gates are in-memory (reset on restart), except the optional lease
/// store, which persists per-target exclusion across processes.
pub struct Pool {
    semaphore: Arc<Semaphore>,
    max_permits: u32,
    /// Per-repo cap (default 1); see [`Pool::with_per_repo_parallelism`].
    per_repo_cap: u32,
    repo_permits: Mutex<HashMap<String, Arc<Semaphore>>>,
    excl_map: RepoExclusionMap,
    draining: std::sync::Mutex<bool>,
    drain_config: DrainConfig,
    /// Lazily opened on first admission so idle ticks never touch
    /// disk or create `state.db`. Open failures stay uncached so a
    /// later admit can retry instead of panicking the tick.
    lease_store: Option<LazyLeaseStore>,
    lease_store_dir: Option<PathBuf>,
    worker_lease_ttl: Duration,
    /// `pid@start_unix_secs`: a recycled PID cannot collide with a stale lease.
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
    /// No lease store: in-process exclusion only. Per-repo cap
    /// defaults to 1 ([`Pool::with_per_repo_parallelism`]); production
    /// ticks use [`Pool::with_lease_store_dir`] for host-wide exclusion.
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

    /// Attach a lease store opened lazily on first admission, so idle
    /// ticks never create `state.db`. `worker_lease_ttl` bounds the
    /// leak if a worker panics before its `LeaseGuard` drops.
    pub fn with_lease_store_dir(mut self, state_dir: PathBuf, worker_lease_ttl: Duration) -> Self {
        self.lease_store = Some(Arc::new(Mutex::new(None)));
        self.lease_store_dir = Some(state_dir);
        self.worker_lease_ttl = worker_lease_ttl;
        self
    }

    /// Attach an already-opened lease store (tests seeding one);
    /// production prefers [`Pool::with_lease_store_dir`].
    pub fn with_lease_store(
        mut self,
        store: Arc<Mutex<LeaseStore>>,
        worker_lease_ttl: Duration,
    ) -> Self {
        self.lease_store = Some(Arc::new(Mutex::new(Some(store))));
        self.lease_store_dir = None;
        self.worker_lease_ttl = worker_lease_ttl;
        self
    }

    /// Set the per-process per-repo cap (default 1; 0 clamped to 1 —
    /// config load rejects 0, the clamp guards hand-built pools).
    pub fn with_per_repo_parallelism(mut self, cap: u32) -> Self {
        self.per_repo_cap = cap.max(1);
        self
    }

    /// The configured per-repository concurrency cap (per process).
    pub fn per_repo_parallelism(&self) -> u32 {
        self.per_repo_cap
    }

    fn repo_semaphore(&self, repo_key: &str) -> Arc<Semaphore> {
        let mut permits = self.repo_permits.lock().expect("repo permits lock");
        permits
            .entry(repo_key.to_string())
            .or_insert_with(|| Arc::new(Semaphore::new(self.per_repo_cap as usize)))
            .clone()
    }

    /// Admit one target. `issue_key` is the admission identity (lease and
    /// exclusion key, e.g. `repo:<owner>/<repo>#<pr>@<head_sha>`);
    /// `repo_key` is the bare `<owner>/<repo>` slug for the per-repo
    /// cap only (lower-cased here; GitHub slugs are case-insensitive).
    /// Effective same-repo concurrency per process is
    /// `min(global permits available, per-repo cap)`.
    ///
    /// Gates in order: draining flag → host-wide lease → per-target
    /// exclusion → per-repo cap → global permit (within
    /// `backpressure_budget`). Lease first fails fast on host-wide
    /// contention; exclusion and cap are try-acquires, so a saturated
    /// repo never stalls other repos — contention defers as
    /// `PoolSaturated` for requeue, never a terminal failure. All
    /// guards release via `Drop` on error paths. `LeadershipContended`
    /// maps to `PoolSaturated`; other lease errors (e.g. `LeaseStale`)
    /// propagate unchanged.
    pub async fn admit(&self, issue_key: &str, repo_key: &str) -> Result<Admission, CaduceusError> {
        {
            let draining = self.draining.lock().expect("draining lock");
            if *draining {
                return Err(CaduceusError::DrainTimeout {
                    timed_out_run_ids: vec![],
                });
            }
        }

        let lease_guard = if let Some(store_arc) = self.lease_store_handle()? {
            let lease = {
                let mut store = store_arc.lock().expect("lease store lock");
                match store.acquire(issue_key, &self.worker_owner_id, self.worker_lease_ttl) {
                    Ok(l) => l,
                    Err(CaduceusError::LeadershipContended { .. }) => {
                        return Err(CaduceusError::PoolSaturated {
                            current_depth: self.current_depth(),
                            max_depth: self.max_permits,
                        });
                    }
                    Err(e) => return Err(e),
                }
            };
            let mut guard = LeaseGuard::new(
                Arc::clone(&store_arc),
                lease.issue_key,
                lease.owner_id,
                lease.fencing_token,
            );
            // A live admission renews its lease, so the TTL need
            // not exceed the run timeout on its own.
            guard.start_renewal(self.worker_lease_ttl);
            Some(guard)
        } else {
            None
        };

        // Try-lock: a duplicate admission fails fast for requeue rather
        // than queueing behind the holder or running twice.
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

        // Payload scopes held/cap to this knob, so logs don't imply
        // free global permits are the issue.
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
                // Closed semaphore reads as saturated; guards drop here.
                Err(CaduceusError::PoolSaturated {
                    current_depth: self.current_depth(),
                    max_depth: max_permits,
                })
            }
            Err(_elapsed) => Err(CaduceusError::PoolSaturated {
                current_depth: self.current_depth(),
                max_depth: max_permits,
            }),
        }
    }

    /// Reject new admissions, then wait for in-flight workers by
    /// acquiring every global permit (no wait-for-zero API).
    /// Acquired permits are held until the wait ends, so the
    /// loop completes only once every admission has finished.
    /// If the deadline expires first, the outstanding-permit
    /// count is logged here: the pool tracks permits, not run
    /// ids, and the caller manages lease cancellation.
    /// Returns true when the deadline expired with permits still
    /// outstanding.
    pub async fn drain(&self) -> bool {
        {
            let mut draining = self.draining.lock().expect("draining lock");
            *draining = true;
        }

        let max_permits = self.max_permits;
        let deadline = tokio::time::Instant::now() + self.drain_config.drain_timeout;

        let mut held: Vec<OwnedSemaphorePermit> = Vec::new();
        while (held.len() as u32) < max_permits {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, self.semaphore.clone().acquire_owned()).await {
                Ok(Ok(permit)) => held.push(permit),
                _ => break,
            }
        }

        let timed_out = (held.len() as u32) < max_permits;
        if timed_out {
            tracing::warn!(
                event = "pool_drain_timed_out",
                outstanding_permits = max_permits - held.len() as u32,
                "worker pool drain timed out with permits still held by in-flight runs"
            );
        }

        // Permits drop here, restoring capacity; the draining flag stays set.
        timed_out
    }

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

    fn current_depth(&self) -> u32 {
        let max = self.max_permits;
        let available = self.semaphore.available_permits() as u32;
        max.saturating_sub(available)
    }

    fn lease_store_handle(&self) -> Result<Option<Arc<Mutex<LeaseStore>>>, CaduceusError> {
        let Some(cell) = &self.lease_store else {
            return Ok(None);
        };
        let mut slot = cell.lock().map_err(|_| {
            CaduceusError::Other("lease store slot poisoned during pool admit".into())
        })?;
        if let Some(existing) = slot.as_ref() {
            return Ok(Some(Arc::clone(existing)));
        }
        let Some(dir) = &self.lease_store_dir else {
            return Err(CaduceusError::Other(
                "lease store should be pre-seeded by with_lease_store".into(),
            ));
        };
        let opened = LeaseStore::open(dir)?;
        let arc = Arc::new(Mutex::new(opened));
        *slot = Some(Arc::clone(&arc));
        Ok(Some(arc))
    }

    /// Exclusion keys currently retained (tests pin map bounding).
    #[doc(hidden)]
    pub fn exclusion_len(&self) -> usize {
        self.excl_map.len()
    }
}
