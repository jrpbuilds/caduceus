//! Tick phase: bootstrap, leader/meta/gate load, and OCI startup
//! recovery. Extracted mechanically from `tick_inner` (steps 0-3.1);
//! sequencing, side effects, and early returns are unchanged — the
//! two original early returns are encoded as [`LoadOutcome::Done`].

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use tokio_util::sync::CancellationToken;
use tracing::info;

use crate::daemon::orchestration::Services;
use crate::daemon::tick::awaiting_review::dummy_rate_limit_info;
use crate::infra::config::Config;
use crate::infra::error::CaduceusResult;
use crate::scheduler::LeaderToken;
use crate::state::meta::{CadenceDecision, CadenceGate, MetaStore, TickOutcome};
use crate::state::queue::StateStore;

/// Result of [`load_state`]: either the tick already finished at a
/// gate (the original early return, with any gate recording done
/// inside the phase), or the loaded stores are ready.
pub(super) enum LoadOutcome {
    Done(TickOutcome),
    Ready(Box<LoadedState>),
}

/// Stores opened by [`load_state`] and handed to the later phases.
pub(super) struct LoadedState {
    pub(super) meta: MetaStore,
    pub(super) gate: CadenceGate,
    pub(super) now: DateTime<Utc>,
    pub(super) use_sqlite: bool,
    pub(super) store: Arc<StateStore>,
}

pub(super) async fn bootstrap(
    cfg: &mut Config,
    services: &Services,
    cancellation: &CancellationToken,
    first_iteration: bool,
) -> CaduceusResult<()> {
    // Gateway USD pricing refresh (automatic rates sourcing):
    // at loop start (the first iteration reaches here) and
    // lazily refetched on the first tick that finds the cache
    // older than 24h, then applied to this tick's in-memory
    // cfg (the loop reuses one startup-loaded Config, so the
    // apply leg is what makes a refetch bind without a
    // restart). Best-effort and internally gated — a no-op
    // unless a USD ceiling is set; never fails the tick.
    crate::llm::pricing::maybe_refresh_pricing_cache(cfg).await;

    // 0. Initialize daemon-owned repository storage.
    //     This runs before any lock acquisition so the directories
    //     are guaranteed to exist before the first tick attempts
    //     to use them.
    let storage = crate::repo::Storage::new(cfg.repo_storage_root.clone());
    storage.ensure_dirs().map_err(|err| {
        tracing::error!(
            error = %err,
            "failed to initialize repo storage at {}",
            cfg.repo_storage_root.display()
        );
        err
    })?;

    // 0.5. Install the restrictive umask for private storage.
    //     The umask is set once at process start; GitRunner's
    //     with_worktree_umask temporarily switches to 0o022 for
    //     worktree mutations and restores 0o077.
    let _ = nix::sys::stat::umask(nix::sys::stat::Mode::from_bits_truncate(0o077));

    // 0.6. One-time bounded legacy worktree registration sweep.
    //     This runs non-fatally once per process and prunes stale
    //     `.git/worktrees/` registrations from before the move to
    //     the state directory.
    static LEGACY_SWEEP_RAN: AtomicBool = AtomicBool::new(false);
    if !LEGACY_SWEEP_RAN.swap(true, Ordering::SeqCst) {
        crate::worktree::gc::prune_legacy_registrations(cfg).await;
    }

    // 0.7. Disk-pressure sampler. When the watchdog is
    //      enabled, spawn a background loop that samples the free
    //      space of the device-ID-deduped filesystems hosting the
    //      state dir, repo storage, and worktree base every
    //      DISK_SAMPLE_INTERVAL_SECS and folds the result into the
    //      shared guard. A breach cancels the guard's token, which
    //      terminates in-flight OCI work via the existing stop path
    //      and (via try_acquire_oci) refuses new dispatch. The task
    //      dies with the tick: in-flight runs live only inside the
    //      tick's JoinSet drain, so coverage is exactly the
    //      in-flight window.
    if first_iteration && services.disk.enabled() {
        let disk_guard = Arc::clone(&services.disk);
        let sampler_cancellation = cancellation.clone();
        let sampler_cfg = cfg.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(
                crate::infra::disk::DISK_SAMPLE_INTERVAL_SECS,
            ));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = sampler_cancellation.cancelled() => break,
                    _ = interval.tick() => {
                        let paths = crate::infra::disk::watchdog_paths(&sampler_cfg);
                        match crate::infra::disk::sample_free_bytes(&paths) {
                            Ok(samples) => disk_guard.refresh(&samples),
                            Err(err) => {
                                // Sampling failure must never kill the
                                // tick; the next interval retries.
                                tracing::warn!(
                                    error = %err,
                                    "disk-pressure sampling failed; watchdog keeps previous state"
                                );
                            }
                        }
                    }
                }
            }
        });
    }
    Ok(())
}

pub(super) async fn load_state(
    cfg: &Config,
    services: &Services,
    state_dir: &Path,
    cancellation: &CancellationToken,
    first_iteration: bool,
) -> CaduceusResult<LoadOutcome> {
    // 1. Check scheduler leadership. If another tick holds the
    //    scheduler lock, skip (concurrent). Unlike the old
    //    whole-tick DaemonLock, the scheduler lock is held only
    //    during short state-mutation transactions, not the
    //    entire tick.
    let _leader_guard = match LeaderToken::try_acquire(state_dir)? {
        Some(token) => token,
        None => {
            info!("concurrent tick holds scheduler lock; skipping");
            return Ok(LoadOutcome::Done(TickOutcome::SkippedConcurrent));
        }
    };
    // Drop the leader token immediately — we only checked for
    // contention. State-mutation sections below acquire the
    // lock again via `LeaderToken::with_lock`.
    drop(_leader_guard);

    // 2. Open the metadata + state stores and enforce the
    //    rate-limit and cadence gates.
    let use_sqlite = cfg.state_backend == "sqlite";
    let (meta, oci_daemon_id) = LeaderToken::with_lock(state_dir, || {
        let meta = if use_sqlite {
            MetaStore::open_sqlite(state_dir)?
        } else {
            MetaStore::open(state_dir)?
        };
        // Establish the installation identity during daemon initialization,
        // before any OCI executor can render labels or create a container.
        // Keep generation under the scheduler lock so concurrent daemon
        // starts cannot replace the persisted identity between read/write.
        let daemon_id = if cfg.executor_mode == crate::executor::ExecutorKind::Oci {
            Some(meta.get_or_create_installation_uuid()?)
        } else {
            None
        };
        Ok((meta, daemon_id))
    })?;
    let gate = if use_sqlite {
        CadenceGate::open_with_store(MetaStore::open_sqlite(state_dir)?)
    } else {
        LeaderToken::with_lock(state_dir, || CadenceGate::open(state_dir))?
    };
    let now = services.clock.now();
    gate.record_tick_started(now)?;
    let precheck = gate.precheck(now, cfg.poll_interval_seconds);
    if let Some(gate_outcome) = precheck.tick_outcome() {
        let rate_limit = if matches!(precheck, CadenceDecision::RateLimited { .. }) {
            meta.snapshot().rate_limit
        } else {
            None
        };
        let _ = gate.record_tick_finished(
            now,
            gate_outcome,
            None,
            cfg.poll_interval_seconds,
            rate_limit.as_ref().map(dummy_rate_limit_info).as_ref(),
            None,
        );
        info!(?gate_outcome, "tick skipped by gate");
        return Ok(LoadOutcome::Done(gate_outcome));
    }

    // 3. Reap stale claims / abandoned worktrees.
    let store = Arc::new(LeaderToken::with_lock(state_dir, || {
        if use_sqlite {
            StateStore::open_sqlite(state_dir)
        } else {
            StateStore::open(state_dir)
        }
    })?);

    // 3.1. OCI startup recovery is deliberately before stale-claim
    // handling and before the dispatcher can accept a new claim. The
    // identity is loaded first, then the same adapter teardown path is
    // used to converge labeled containers and durable run rows.
    // First iteration only (see `tick_inner` doc): on later iterations
    // the retained JoinSet may still be supervising runs whose rows
    // read non-terminal, and reconcile would stop their containers.
    if first_iteration
        && cfg.executor_mode == crate::executor::ExecutorKind::Oci
        && cfg.sandbox.is_some()
    {
        // (spec NB1) An in-process engine needs no sandbox section
        // under default oci executor (52b4866); reconcile then has
        // no engine config to run with and no containers could
        // have been created by this config — skip, never panic.
        let daemon_id = oci_daemon_id
            .as_deref()
            .expect("OCI initialization must load installation UUID");
        let oci_state = Arc::new(crate::state::oci_run::OciRunDao::new(
            crate::state::store::open_in(state_dir)?,
        ));
        crate::executor::oci_lifecycle::reconcile_installation(
            cfg,
            oci_state,
            daemon_id,
            cancellation.clone(),
        )
        .await?;
    } else if first_iteration && cfg.executor_mode == crate::executor::ExecutorKind::Oci {
        tracing::warn!(
            event = "oci_reconcile_skipped_no_sandbox",
            "executor_mode is oci but no sandbox section is configured (in-process engine); skipping startup OCI reconciliation"
        );
    }
    Ok(LoadOutcome::Ready(Box::new(LoadedState {
        meta,
        gate,
        now,
        use_sqlite,
        store,
    })))
}
