//! The single tick iteration (`tick_inner`): one whole tick
//! over a caller-owned dispatch JoinSet.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::sync::Mutex;

use tokio_util::sync::CancellationToken;

use tracing::info;
use ulid::Ulid;

use crate::daemon::orchestration::{classify_error, ActiveRunGuard, ReviewRunGuard, Services};
use crate::daemon::tick::pr_surface::PrListCache;
use crate::github::poll::discover_watched_repos;
use crate::github::Client;
use crate::infra::config::Config;
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::scheduler::circuit::{AdmissionResult, CircuitConfig, CircuitStore};
use crate::scheduler::{LeaderToken, Pool};
use crate::state::meta::{CadenceDecision, CadenceGate, MetaStore, TickOutcome};
use crate::state::queue::{DaemonLock, StateStore};
use crate::worktree::GitRunner;

use tokio::task::JoinSet;

use super::awaiting_review::*;
use super::llm_circuit;
use super::per_claim::*;
use super::per_review::*;
use super::review_discovery;
use super::review_finalize_step;
use super::review_rerun;
use super::run::fold_joined;

/// One tick iteration over a caller-owned dispatch JoinSet. With
/// `drain_all`, remaining in-flight tasks are awaited to empty
/// (one-shot semantics). Without it, only already-finished tasks
/// are folded in (`try_join_next`) and still-running tasks carry
/// over to the next iteration, so admissions and dispatches keep
/// flowing while earlier reviews run — bounded by the same pool
/// permits and per-repo cap. `first_iteration` is set only on
/// the first iteration of a long-lived process: the disk sampler
/// spawns and OCI startup recovery (step 3.1) runs only then.
/// Reconciling on later iterations would tear down containers
/// belonging to runs the retained JoinSet is still supervising
/// (their rows read non-terminal until the cohort settles), so
/// startup recovery is strictly once per process.
#[allow(clippy::too_many_arguments)]
pub async fn tick_inner(
    mut cfg: Config,
    services: Services,
    pool: Arc<Pool>,
    cancellation: CancellationToken,
    set: &mut JoinSet<(CaduceusResult<TickOutcome>, Option<u16>)>,
    drain_all: bool,
    first_iteration: bool,
) -> CaduceusResult<TickOutcome> {
    let state_dir = cfg.state_dir.clone();

    // Gateway USD pricing refresh (automatic rates sourcing):
    // at loop start (the first iteration reaches here) and
    // lazily refetched on the first tick that finds the cache
    // older than 24h, then applied to this tick's in-memory
    // cfg (the loop reuses one startup-loaded Config, so the
    // apply leg is what makes a refetch bind without a
    // restart). Best-effort and internally gated — a no-op
    // unless a USD ceiling is set; never fails the tick.
    crate::llm::pricing::maybe_refresh_pricing_cache(&mut cfg).await;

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
        crate::worktree::gc::prune_legacy_registrations(&cfg).await;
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

    // 1. Check scheduler leadership. If another tick holds the
    //    scheduler lock, skip (concurrent). Unlike the old
    //    whole-tick DaemonLock, the scheduler lock is held only
    //    during short state-mutation transactions, not the
    //    entire tick.
    let _leader_guard = match LeaderToken::try_acquire(&state_dir)? {
        Some(token) => token,
        None => {
            info!("concurrent tick holds scheduler lock; skipping");
            return Ok(TickOutcome::SkippedConcurrent);
        }
    };
    // Drop the leader token immediately — we only checked for
    // contention. State-mutation sections below acquire the
    // lock again via `LeaderToken::with_lock`.
    drop(_leader_guard);

    // 2. Open the metadata + state stores and enforce the
    //    rate-limit and cadence gates.
    let use_sqlite = cfg.state_backend == "sqlite";
    let (meta, oci_daemon_id) = LeaderToken::with_lock(&state_dir, || {
        let meta = if use_sqlite {
            MetaStore::open_sqlite(&state_dir)?
        } else {
            MetaStore::open(&state_dir)?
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
        CadenceGate::open_with_store(MetaStore::open_sqlite(&state_dir)?)
    } else {
        LeaderToken::with_lock(&state_dir, || CadenceGate::open(&state_dir))?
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
        return Ok(gate_outcome);
    }

    // 3. Reap stale claims / abandoned worktrees.
    let store = Arc::new(LeaderToken::with_lock(&state_dir, || {
        if use_sqlite {
            StateStore::open_sqlite(&state_dir)
        } else {
            StateStore::open(&state_dir)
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
            crate::state::store::open_in(&state_dir)?,
        ));
        crate::executor::oci_lifecycle::reconcile_installation(
            &cfg,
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

    let _ = crate::state::queue::reap_stale_claims(
        &state_dir,
        services.clock.now(),
        cfg.stale_run_hours,
    )
    .await;

    // 3.2b. Reap orphan REVIEW claims: sibling pass over
    // `review-claims/` with the same liveness rule as the issue
    // reaper. The issue pass above never touches the review dir and
    // this pass never touches `claims/` (sibling-queue invariant).
    let _ = crate::state::queue::reap_stale_review_claims(
        &state_dir,
        services.clock.now(),
        cfg.stale_run_hours,
    )
    .await;

    // 3.4. Recover orphaned atomic-write temporaries in the
    //      state root (`<target>.tmp.<16hex>` left behind by
    //      interrupted writes). Runs under the DaemonLock so a
    //      concurrent tick that loses the lock (and returns
    //      SkippedConcurrent) can never unlink a temp file the
    //      lock holder is mid-rename on. Contention is a silent
    //      skip — the holder recovers on its own tick.
    //      Best-effort like the 3.5 sweeps: a failure logs and
    //      never aborts the tick.
    match DaemonLock::try_acquire(&state_dir) {
        Ok(Some(_recover_lock)) => {
            match crate::infra::install::recover_temp_artifacts(&state_dir) {
                Ok(0) => {}
                Ok(removed) => info!(removed, "orphaned temp artifacts recovered"),
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "temp artifact recovery failed; continuing tick"
                    )
                }
            }
        }
        Ok(None) => {}
        Err(err) => {
            tracing::warn!(
                error = %err,
                "temp artifact recovery lock failed; continuing tick"
            )
        }
    }

    // 3.5. Reclaim stale, unclaimed worktrees (best-effort).
    if !cfg.worktree_gc_disabled {
        match DaemonLock::try_acquire(&state_dir) {
            Ok(Some(_gc_lock)) => {
                match crate::worktree::gc::gc(&cfg, cfg.worktree_gc_older_than_days, false).await {
                    Ok(removed) => info!(removed, "auto worktree gc completed"),
                    Err(err) => {
                        tracing::warn!(error = %err, "auto worktree gc failed; continuing tick")
                    }
                }
                // Review worktree sweep: same lock, same
                // best-effort log-and-continue contract.
                let review_runner = GitRunner::new(&cfg);
                match crate::repo::review_worktree::gc_review_worktrees(
                    &cfg,
                    &review_runner,
                    cfg.worktree_gc_older_than_days,
                    false,
                )
                .await
                {
                    Ok(removed) => info!(removed, "review worktree gc completed"),
                    Err(err) => {
                        tracing::warn!(error = %err, "review worktree gc failed; continuing tick")
                    }
                }
            }
            Ok(None) => info!("auto worktree gc skipped; daemon lock is contended"),
            Err(err) => {
                tracing::warn!(error = %err, "auto worktree gc lock failed; continuing tick")
            }
        }
    }

    // 3.5a. Prune archived worktrees older than the retention cap,
    //      then enforce the attic byte ceiling oldest-first.
    match crate::worktree::attic::sweep(&cfg).await {
        Ok(outcome) if outcome.is_blank() => {}
        Ok(outcome) => {
            info!(
                pruned = outcome.pruned_files,
                pruned_bytes = outcome.pruned_bytes,
                "auto attic sweep completed"
            );
            if outcome.ceiling_unmet_bytes > 0 {
                tracing::warn!(
                    ceiling_unmet_bytes = outcome.ceiling_unmet_bytes,
                    "attic byte ceiling cannot be met; freshness floor retains overage"
                );
            }
        }
        Err(err) => tracing::warn!(error = %err, "auto attic sweep failed; continuing tick"),
    }

    // 3.5b. Prune state-dir backup/corruption archives older than
    //      `run_retention_days`. Best-effort like its
    //      siblings: a failure logs and never aborts the tick. The
    //      sweep only ever matches the daemon's own timestamped
    //      archive classes; untimed corrupt markers and active state
    //      files are never eligible.
    match crate::state::retention::prune_backups(&state_dir, cfg.run_retention_days) {
        Ok(outcome) if outcome.is_blank() => {}
        Ok(outcome) => info!(
            pruned = outcome.pruned_files,
            pruned_bytes = outcome.pruned_bytes,
            "state backup retention sweep completed"
        ),
        Err(err) => {
            tracing::warn!(error = %err, "state backup retention sweep failed; continuing tick")
        }
    }

    // 3.5c. Prune finished-run artifacts in `<state_dir>/runs/`
    //      older than `run_retention_days`: worker
    //      transcripts, archived results, dry-run previews, and
    //      stale heartbeats. Best-effort like its siblings: a
    //      failure logs and never aborts the tick. The
    //      heartbeat-freshness guard inside the sweep mirrors the
    //      worktree-GC liveness rule, so an in-flight run's files
    //      are never touched.
    match crate::state::retention::prune_run_artifacts_with_ceilings(
        &state_dir,
        cfg.run_retention_days,
        cfg.run_artifact_bytes_ceiling,
        cfg.capture_bytes_ceiling,
    ) {
        Ok(outcome) if outcome.is_blank() => {}
        Ok(outcome) => {
            info!(
                pruned = outcome.pruned_files,
                pruned_bytes = outcome.pruned_bytes,
                "run artifact retention sweep completed"
            );
            if outcome.ceiling_unmet_bytes > 0 {
                tracing::warn!(
                    ceiling_unmet_bytes = outcome.ceiling_unmet_bytes,
                    "run artifact/capture byte ceiling cannot be met; freshness floor retains overage"
                );
            }
        }
        Err(err) => {
            tracing::warn!(error = %err, "run artifact retention sweep failed; continuing tick")
        }
    }

    // 3.5d. Prune terminal OCI run dirs in `<state_dir>/oci-runs/`
    //      older than `run_retention_days`. Best-effort like its
    //      siblings: a failure (including a store-open failure)
    //      logs and never aborts the tick. The freshness floor
    //      and non-terminal-row guard inside the sweep keep
    //      in-flight runs untouched.
    match crate::state::store::open_in(&state_dir) {
        Ok(conn) => {
            let oci_runs = crate::state::oci_run::OciRunDao::new(conn);
            match crate::state::retention::prune_oci_run_dirs_with_ceiling(
                &state_dir,
                cfg.run_retention_days,
                &oci_runs,
                cfg.oci_run_bytes_ceiling,
            ) {
                Ok(outcome) if outcome.is_blank() => {}
                Ok(outcome) => {
                    info!(
                        pruned = outcome.pruned_files,
                        pruned_bytes = outcome.pruned_bytes,
                        "oci run dir retention sweep completed"
                    );
                    if outcome.ceiling_unmet_bytes > 0 {
                        tracing::warn!(
                            ceiling_unmet_bytes = outcome.ceiling_unmet_bytes,
                            "oci run dir byte ceiling cannot be met; freshness/live rows retain overage"
                        );
                    }
                }
                Err(err) => tracing::warn!(
                    error = %err,
                    "oci run dir retention sweep failed; continuing tick"
                ),
            }
        }
        Err(err) => tracing::warn!(
            error = %err,
            "oci run dir retention sweep skipped; state store unavailable"
        ),
    }

    // 3.5e. Garbage-collect lease rows past the retention
    //      grace bound `now - (max(worker_lease_ttl_seconds,
    //      worker_timeout_seconds) + teardown_allowance)`:
    //      per-target lease keys otherwise mint one permanent
    //      row per review revision (#580). Best-effort like
    //      its siblings: a failure logs and never aborts the
    //      tick. The grace must cover the worker timeout plus
    //      supervisor teardown (stop grace + capture/kill/rm/absent
    //      bounds + slack), not TTL alone, so no live
    //      `LeaseGuard` from a superseded incarnation can drop
    //      after fencing-token recycling (see
    //      `LeaseStore::gc_expired`).
    match crate::state::store::open_in(&state_dir) {
        Ok(conn) => {
            let mut leases = crate::scheduler::LeaseStore::new(conn);
            // `cfg.sandbox()` panics when the section is absent
            // (guarded access is the tick convention); with no
            // section there is no OCI teardown path, and the
            // defaults keep the allowance conservative anyway.
            let (stop_timeout_seconds, kill_timeout_seconds) = match cfg.sandbox.as_ref() {
                Some(sandbox) => (sandbox.stop_timeout_seconds, sandbox.kill_timeout_seconds),
                None => (
                    crate::config::DEFAULT_SANDBOX_STOP_TIMEOUT_SECONDS,
                    crate::config::DEFAULT_SANDBOX_KILL_TIMEOUT_SECONDS,
                ),
            };
            let teardown_allowance = stop_timeout_seconds
                .saturating_add(kill_timeout_seconds.saturating_mul(4))
                .saturating_add(60);
            let grace = std::time::Duration::from_secs(
                cfg.worker_lease_ttl_seconds
                    .max(cfg.worker_timeout_seconds)
                    .saturating_add(teardown_allowance),
            );
            match leases.gc_expired(services.clock.now().timestamp(), grace) {
                Ok(0) => {}
                Ok(pruned) => info!(pruned, "lease retention sweep completed"),
                Err(err) => tracing::warn!(
                    error = %err,
                    "lease retention sweep failed; continuing tick"
                ),
            }
        }
        Err(err) => tracing::warn!(
            error = %err,
            "lease retention sweep skipped; state store unavailable"
        ),
    }

    // 3.5f. Checkpoint the WAL (TRUNCATE): fold frames into the
    //      main database file and reset the -wal so it cannot
    //      grow without bound between process starts. Readers
    //      holding the WAL make the checkpoint a no-op; the
    //      next tick retries. Best-effort like its siblings.
    if let Err(err) = crate::state::store::checkpoint_wal(&state_dir) {
        tracing::warn!(error = %err, "wal checkpoint failed; continuing tick");
    }

    // 3.5g. Prune fork-quarantine forensic removal markers
    //      older than `run_retention_days`. Best-effort like
    //      its siblings. Markers are write-once breadcrumbs
    //      left by quarantine teardown; the clones they record
    //      are already gone, so ageing markers out loses no
    //      live state.
    match crate::state::retention::prune_quarantine_markers(&state_dir, cfg.run_retention_days) {
        Ok(outcome) if outcome.is_blank() => {}
        Ok(outcome) => info!(
            pruned = outcome.pruned_files,
            pruned_bytes = outcome.pruned_bytes,
            "quarantine marker retention sweep completed"
        ),
        Err(err) => tracing::warn!(
            error = %err,
            "quarantine marker retention sweep failed; continuing tick"
        ),
    }

    // 3.5h. Prune expired review-history rows older than
    //      `review_history_retention_days` (the newest row per
    //      (repo, pr, head) is always kept — publication
    //      finalize depends on it). Best-effort like its
    //      siblings; the log line carries rows + result_json
    //      bytes so operators see exactly what aged out.
    match crate::state::review::prune_expired_review_history(
        &state_dir,
        cfg.review_history_retention_days,
        use_sqlite,
    ) {
        Ok((0, _)) => {}
        Ok((pruned, result_json_bytes)) => info!(
            pruned,
            result_json_bytes, "review history retention sweep completed"
        ),
        Err(err) => tracing::warn!(
            error = %err,
            "review history retention sweep failed; continuing tick"
        ),
    }

    // 3.5i. Return freed pages to the OS on INCREMENTAL stores
    //      (retention deletions above and in earlier ticks leave
    //      them on the freelist) and refresh planner statistics.
    //      Runs under a freshly acquired DaemonLock like 3.4/3.5:
    //      vacuuming while another process holds the lock is
    //      skipped, never contended. On stores without
    //      auto_vacuum=INCREMENTAL the pragma is a no-op.
    //      Best-effort like its siblings.
    if use_sqlite {
        match DaemonLock::try_acquire(&state_dir) {
            Ok(Some(_vacuum_lock)) => match crate::state::store::incremental_vacuum(&state_dir) {
                Ok(0) => {}
                Ok(freed) => info!(freed, "incremental vacuum completed"),
                Err(err) => tracing::warn!(
                    error = %err,
                    "incremental vacuum failed; continuing tick"
                ),
            },
            Ok(None) => {}
            Err(err) => tracing::warn!(
                error = %err,
                "incremental vacuum lock failed; continuing tick"
            ),
        }
    }

    // 3.6. Open the SQLite state store for circuit breaker access.
    // Wrapped in a Mutex so the PR-surface helpers (Send-bound across
    // `.await`) and the later dispatch probes share one connection
    // without holding the lock across HTTP (#455). The `Arc` shares
    // the store with spawned review claim tasks (LLM circuit
    // recording binding, #615 slice 1).
    let sqlite_conn = crate::state::store::open_in(&state_dir)?;
    let circuit_store = Arc::new(Mutex::new(CircuitStore::new(
        sqlite_conn,
        CircuitConfig::from_config(&cfg),
    )));

    // 3.7. Poll awaiting-review entries for PR merge status.
    let poll_client: Arc<Client> = Arc::clone(services.github.inner());
    if let Err(err) = poll_awaiting_review_entries(store.as_ref(), poll_client.as_ref(), &cfg).await
    {
        tracing::warn!(error = %err, "awaiting-review poll failed (best-effort)");
    }

    // 4. Build the GitHub client and discover watched repos.
    let client: Arc<Client> = Arc::clone(services.github.inner());
    let repos = match discover_watched_repos(client.as_ref(), &cfg).await {
        Ok(repos) => repos,
        Err(err) => {
            let class = classify_error(&err);
            // Rate-limit and other non-fatal infrastructure
            // errors must return `Ok` with the matching
            // `TickOutcome` so the cron contract's exit-0
            // mapping applies. The observation is already
            // persisted by `finish_tick_failure`.
            if let Some(outcome) = class.non_fatal_outcome() {
                finish_tick_failure(&gate, now, &cfg, &meta, class, Some(&err))?;
                return Ok(outcome);
            }
            finish_tick_failure(&gate, now, &cfg, &meta, class, Some(&err))?;
            return Err(err);
        }
    };
    if repos.is_empty() {
        finish_tick_outcome(
            &gate,
            &meta,
            now,
            TickOutcome::IdleEmpty,
            None,
            cfg.poll_interval_seconds,
            None,
        )?;
        return Ok(TickOutcome::IdleEmpty);
    }

    // 5. Poll for the two trigger labels and enqueue summaries.
    let mut any_304 = false;
    let mut any_200 = false;
    let mut last_error: Option<CaduceusError> = None;
    for repo in &repos {
        match poll_repo(repo, &client, &cfg, store.as_ref()).await {
            Ok(Outcome304(true)) => {
                any_304 = true;
            }
            Ok(Outcome304(false)) => {
                any_200 = true;
            }
            Err(err) => {
                last_error = Some(err);
                break;
            }
        }
    }
    if let Some(err) = last_error {
        let class = classify_error(&err);
        // Same cron-contract rule: rate-limit and other
        // non-fatal errors return `Ok` with the matching
        // outcome so the CLI's exit-0 mapping applies.
        if let Some(outcome) = class.non_fatal_outcome() {
            finish_tick_failure(&gate, now, &cfg, &meta, class, Some(&err))?;
            return Ok(outcome);
        }
        finish_tick_failure(&gate, now, &cfg, &meta, class, Some(&err))?;
        return Err(err);
    }

    // 5.5. Auto Review PR discovery + admission.
    //      Runs only when `auto_review.enabled` (and not in dry run).
    //      Per-repo failures log-and-continue; a step-level error is
    //      classified, logged, and folded into the tick's final
    //      `last_error` / `http_status` — the drain below ALWAYS runs
    //      (AC2/AC3). Never returns early.
    let mut pr_step_error: Option<CaduceusError> = None;
    let ar_enabled = cfg.auto_review().map(|ar| ar.enabled).unwrap_or(false);
    let mut review_store_open: Option<Result<crate::state::review::ReviewStore, CaduceusError>> =
        None;
    if ar_enabled && !cfg.dry_run {
        let review_store = if use_sqlite {
            crate::state::review::ReviewStore::open_sqlite(&state_dir)
        } else {
            crate::state::review::ReviewStore::open(&state_dir)
        };
        match review_store {
            Ok(review_store) => {
                let runner = GitRunner::new(&cfg);
                let resolve = |owner: &str, repo: &str| {
                    crate::worktree::git_https_remote(&cfg.api_base, owner, repo)
                };
                // Resolver seam: maps the fork's `owner/repo` to
                // the fork's git URL for the quarantine fetch via the
                // GitHub REST `repos/{owner}/{repo}` lookup
                // (clone_url). `None` (404/5xx/parse) skips the row
                // with the unavailable-SHA event; the next poll
                // retries. Only ever called for rows the policy
                // already admitted as `AdmitFork`.
                let resolve_fork_remote = {
                    let client = Arc::clone(&client);
                    move |_repository: &crate::review::RepositoryId, head_repo: &str| {
                        let client = Arc::clone(&client);
                        let head_repo = head_repo.to_string();
                        let fut: Pin<Box<dyn Future<Output = Option<String>> + Send + 'static>> =
                            Box::pin(async move {
                                let path = format!("/repos/{head_repo}");
                                let response =
                                    match client.get(&path, crate::github::ACCEPT_VALUE).await {
                                        Ok(response) => response,
                                        Err(_) => return None,
                                    };
                                let repo: serde_json::Value =
                                    match serde_json::from_slice(&response.body) {
                                        Ok(repo) => repo,
                                        Err(_) => return None,
                                    };
                                repo.get("clone_url")
                                    .and_then(|url| url.as_str())
                                    .map(str::to_string)
                            });
                        fut
                    }
                };
                // Shared PR-list outcome cache: discovery and the
                // rerun listener each see the same per-repo result so
                // a slug is listed at most once per tick (#455).
                let mut pr_list_cache = PrListCache::new();
                match review_discovery::poll_review_step(
                    &repos,
                    &client,
                    &cfg,
                    &review_store,
                    &runner,
                    &resolve,
                    &resolve_fork_remote,
                    Some(&*circuit_store),
                    services.clock.as_ref(),
                    &mut pr_list_cache,
                )
                .await
                {
                    Ok(stats) => info!(?stats, "review discovery complete"),
                    Err(err) => {
                        let class = classify_error(&err);
                        tracing::warn!(
                            error = %err, ?class,
                            "review discovery failed; continuing to drain"
                        );
                        pr_step_error = Some(err);
                    }
                }
                // 5.55. Trusted-comment re-review listener:
                // a `/caduceus review` comment from an
                //      allowlisted author enqueues an explicit
                //      re-review of the current head SHA. Runs only
                //      when discovery itself succeeded — a
                //      rate-limited or store-broken discovery makes
                //      the listener's extra HTTP pointless (it would
                //      fail identically). Per-repo/PR failures
                //      log-and-continue; a step-level error folds into
                //      the tick's final `last_error` without aborting
                //      the drain below.
                if pr_step_error.is_none() {
                    match review_rerun::poll_rerun_step(
                        &repos,
                        &client,
                        &cfg,
                        &review_store,
                        &runner,
                        &resolve,
                        Some(&*circuit_store),
                        services.clock.as_ref(),
                        &mut pr_list_cache,
                    )
                    .await
                    {
                        Ok(stats) => info!(?stats, "review rerun listener complete"),
                        Err(err) => {
                            let class = classify_error(&err);
                            tracing::warn!(
                                error = %err, ?class,
                                "review rerun listener failed; continuing to drain"
                            );
                            pr_step_error = Some(err);
                        }
                    }
                }
                // Keep the open store for the 5.6 publication poll.
                review_store_open = Some(Ok(review_store));
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "review store open failed; skipping PR discovery"
                );
                review_store_open = Some(Err(err));
                pr_step_error = review_store_open
                    .as_mut()
                    .and_then(|slot| slot.as_mut().err())
                    .map(|e| {
                        // Classify from the display form; the original
                        // moves into the 5.6 match arm below.
                        CaduceusError::Other(e.to_string())
                    });
            }
        }
    }

    // 5.6. Review publication finalization poll:
    // resume-safe FSM for the sticky PR comment. Runs only
    //      when `auto_review.enabled` (and not in dry run), after PR
    //      discovery. Per-entry failures are logged + counted inside
    //      the poll (isolation mirrors); the tick NEVER returns
    //      early — the drain below always runs.
    if ar_enabled && !cfg.dry_run {
        match review_store_open {
            Some(Ok(ref review_store)) => {
                match review_finalize_step::poll_publication_step(
                    &client,
                    &cfg,
                    review_store,
                    cancellation.clone(),
                )
                .await
                {
                    Ok(stats) => info!(?stats, "review publication finalize complete"),
                    Err(err) => {
                        let class = classify_error(&err);
                        tracing::warn!(
                            error = %err, ?class,
                            "review publication poll failed; continuing to drain"
                        );
                        if pr_step_error.is_none() {
                            pr_step_error = Some(err);
                        }
                    }
                }
            }
            Some(Err(ref err)) => {
                tracing::warn!(
                    error = %err,
                    "review store open failed; skipping publication finalize"
                );
            }
            None => {}
        }
    }

    // The review store (when 5.5 opened one) feeds the review-claim
    // drain below; a failed open just disables the review arm — 5.5
    // already logged it and folded the error into the tick's
    // `last_error` slots (AC3: the drain never starves).
    let review_store: Option<Arc<crate::state::review::ReviewStore>> = match review_store_open {
        Some(Ok(store)) => Some(Arc::new(store)),
        _ => None,
    };

    // 6. Drain the queue into a bounded `JoinSet` dispatch loop.
    //
    // Each iteration: (a) `acquire_next` under `LeaderToken::with_lock`
    // (existing API, no change); (b) the circuit-breaker probe inlined
    // from the synchronous version (preserves NeedsAttention routing);
    // (c) `pool.admit(&repo_key)` — a lazy, per-iteration acquire that
    // keeps `in_flight <= worker_parallelism`; (d) `run_claim` is
    // spawned into a `JoinSet` that owns its own `_admit: Admission`
    // (RAII on drop), preserving the per-task admission lifetime
    // contract /; (e) when the JoinSet reaches
    // `worker_parallelism`, `join_next` is awaited and the result is
    // folded into the outer `http_status` / `last_error`. The loop
    // drains until `acquire_next` returns `None`; a final drain loop
    // ensures no spawned task is orphaned.
    //
    // `services` and `meta` are wrapped in `Arc` so the spawned
    // closures can hold their own `'static` references; `store` and
    // `client` were already `Arc`-backed. Each spawned task gets its
    // own `Option<u16>` http-status slot, returned alongside the
    // `CaduceusResult<TickOutcome>` so the dispatch loop can fold
    // any non-`None` value into the outer `http_status`.
    let services = Arc::new(services);
    let meta = Arc::new(meta);
    let client: Arc<Client> = Arc::clone(services.github.inner());
    // The PR step's error (if any) seeds the drain's error slots so a
    // step-level failure is persisted by the tick-finish paths (D14)
    // while the drain itself still runs (AC3).
    let mut http_status: Option<u16> = pr_step_error.as_ref().and_then(extract_http_status);
    let mut last_error: Option<CaduceusError> = pr_step_error;
    let worker_parallelism = cfg.worker_parallelism.max(1) as usize;
    // Per-tick claim cap: bounds how many queue entries
    // one tick will claim before returning. 0 == unbounded (the
    // earlier drain-the-queue behavior). The cap only stops claiming
    // new entries; the JoinSet drain below still runs to completion.
    let max_issues_per_tick = cfg.max_issues_per_tick;
    let mut processed: u32 = 0;

    'dispatch: loop {
        // Per-tick claim cap: check before acquiring the next entry
        // so exactly `max_issues_per_tick` claims happen per tick.
        if max_issues_per_tick != 0 && processed >= max_issues_per_tick {
            break 'dispatch;
        }
        // 6.1. Acquire the next eligible entry under the
        //      scheduler lock. Existing API, preserved exactly.
        let run_id_candidate = Ulid::generate().to_string();
        let store_clone = Arc::clone(&store);
        let clock_now = services.clock.now();
        let claimed = match LeaderToken::with_lock(&state_dir, || {
            store_clone.acquire_next(&run_id_candidate, std::process::id(), clock_now)
        })? {
            Some(c) => c,
            None => break 'dispatch,
        };
        // Count the claim immediately: circuit-blocked and
        // pool-saturated entries are requeued via `continue 'dispatch`
        // below, but they still consume quota so a flood of blocked
        // entries cannot starve real work.
        processed += 1;

        // 6.2. Circuit-breaker probe (inlined from the prior
        //      synchronous path). On a circuit-blocked repo or
        //      provider, requeue the entry and continue the
        //      drain; the spec's "partial cancellation releases
        //      guards" scenario demands the tick continue past
        //      a single blocked entry.
        let repo_key = format!("{}/{}", claimed.entry.key.owner, claimed.entry.key.repo);
        let (repo_admit, provider_admit) = {
            let store = circuit_store.lock().map_err(|_| {
                CaduceusError::Other("circuit mutex poisoned during issue admit".into())
            })?;
            (
                store.try_admit("repository", &repo_key, services.clock.as_ref())?,
                store.try_admit("provider", "github", services.clock.as_ref())?,
            )
        };

        let circuit_blocked = matches!(
            (&repo_admit, &provider_admit),
            (
                AdmissionResult::CircuitOpen { .. } | AdmissionResult::MaxDegradedAgeExceeded,
                _
            ) | (
                _,
                AdmissionResult::CircuitOpen { .. } | AdmissionResult::MaxDegradedAgeExceeded
            )
        );

        if circuit_blocked {
            let log_path = state_dir.join("processor.log");
            let mut guard = ActiveRunGuard::new(
                claimed.claim.clone(),
                Arc::clone(&store),
                log_path,
                claimed.entry.key.clone(),
            );
            let err = CaduceusError::CircuitOpen {
                scope: "repository",
                scope_id: repo_key.clone(),
                retry_after: 1800,
                probe_in_flight: false,
            };
            let class = classify_error(&err);
            let outcome = handle_infra_or_retry(cfg.clone(), &mut guard, &err, class).await?;
            let _ = outcome;
            if last_error.is_none() {
                last_error = Some(err);
            }
            continue 'dispatch;
        }

        // 6.3. Admit the entry to the worker pool. The pool's
        //      lazy, per-iteration acquire ensures
        //      `in_flight <= worker_parallelism` whenever the
        //      dispatch loop pulls a new claim. The lease key is
        //      per target (this issue), so distinct issues of one
        //      repo may overlap up to `per_repo_parallelism`; the
        //      lease store wired into the pool at construction
        //      promotes per-target exclusion from process-local to
        //      host-wide (/ SCHED-001).
        let lease_key = format!("repo:{}", claimed.entry.key.display_key());
        let admit = match pool.admit(&lease_key, &repo_key).await {
            Ok(a) => a,
            Err(err) => {
                // PoolSaturated / DrainTimeout is an
                // infrastructure failure: requeue with backoff
                // via the existing path and continue the drain.
                let log_path = state_dir.join("processor.log");
                let mut guard = ActiveRunGuard::new(
                    claimed.claim.clone(),
                    Arc::clone(&store),
                    log_path,
                    claimed.entry.key.clone(),
                );
                let class = classify_error(&err);
                let outcome = handle_infra_or_retry(cfg.clone(), &mut guard, &err, class).await?;
                let _ = outcome;
                if last_error.is_none() {
                    last_error = Some(err);
                }
                continue 'dispatch;
            }
        };

        // 6.4. Spawn `run_claim` into the JoinSet. The closure
        //      owns its own `Admission` (RAII on drop), an owned
        //      `ActiveRunGuard`, and an owned per-task
        //      `http_status` slot. The outer slot is folded on
        //      each `join_next` completion.
        let log_path = state_dir.join("processor.log");
        let guard = ActiveRunGuard::new(
            claimed.claim.clone(),
            Arc::clone(&store),
            log_path,
            claimed.entry.key.clone(),
        );
        let services_for_task = Arc::clone(&services);
        let pool_for_task = Arc::clone(&pool);
        let store_for_task = Arc::clone(&store);
        let meta_for_task = Arc::clone(&meta);
        let client_for_task = Arc::clone(&client);
        let cfg_for_task = cfg.clone();
        let cancellation_for_task = cancellation.clone();

        set.spawn(async move {
            let mut guard = guard;
            let mut task_http_status: Option<u16> = None;
            let outcome = run_claim(
                cfg_for_task,
                &services_for_task,
                pool_for_task,
                admit,
                store_for_task.as_ref(),
                &meta_for_task,
                client_for_task,
                claimed,
                &mut guard,
                cancellation_for_task,
                &mut task_http_status,
            )
            .await;
            (outcome, task_http_status)
        });

        // 6.5. When the JoinSet is at the cap, await one
        //      completion before pulling the next claim. This
        //      enforces `in_flight < worker_parallelism - 1`
        //      before each new acquire (Req 2 — lazy acquire
        //      maintains invariant).
        if set.len() >= worker_parallelism {
            if let Some(joined) = set.join_next().await {
                fold_joined(
                    joined,
                    &mut http_status,
                    &mut last_error,
                    "worker task join error",
                );
            }
        }
    }

    // 6.5a. Review-claim drain (D3 Option 1 — strict
    //      phase order): after the issue drain, claim eligible review
    //      entries through the SAME worker pool (`pool.admit` — never
    //      bypassed) and SAME JoinSet, counting against
    //      `max_reviews_per_tick` (NOT `max_issues_per_tick`). Runs
    //      only when `auto_review.enabled && !dry_run` (the review
    //      store exists only then; mirror of the 5.5 gate). Each
    //      iteration mirrors the issue arm: circuit probe → pool
    //      admit → spawn `run_review_claim`; the same JoinSet cap
    //      keeps `in_flight <= worker_parallelism`.
    if let Some(review_store) = review_store.as_ref() {
        let review_store: Arc<crate::state::review::ReviewStore> = Arc::clone(review_store);
        let max_reviews_per_tick = cfg.max_reviews_per_tick;
        let review_runner = services.git.runner().clone();
        // The review claim derives the git remote exactly like the
        // discovery step: from `cfg.api_base` (mirror of
        // the 5.5 resolver). Tests drive the seam directly with a
        // file:// resolver.
        let resolve_remote: RemoteResolver = {
            let api_base = cfg.api_base.clone();
            Arc::new(move |owner: &str, repo: &str| {
                crate::worktree::git_https_remote(&api_base, owner, repo)
            })
        };
        // LLM-provider circuit origin (#615 slice 1): normalised
        // once per tick with the identical derivation capability
        // seeding uses in-claim. `None` (unset or unnormalisable
        // `base_url`) skips the gate — the client build inside
        // the claim faults Terminal on the same inputs, so
        // skipping never admits a claim the client would reject
        // differently (see `llm_circuit` module doc).
        let llm_origin: Option<String> = cfg
            .llm
            .base_url
            .as_deref()
            .and_then(crate::llm::capabilities::normalise_origin);
        let mut processed_review: u32 = 0;

        'review_dispatch: loop {
            // Per-tick review claim cap: bounds how
            // many review entries one tick will claim. 0 ==
            // unbounded, mirroring `max_issues_per_tick`.
            if max_reviews_per_tick != 0 && processed_review >= max_reviews_per_tick {
                break 'review_dispatch;
            }
            // 6.5a.1. Acquire the next eligible review entry under
            //         the scheduler lock.
            let run_id_candidate = Ulid::generate().to_string();
            let store_clone = Arc::clone(&review_store);
            let clock_now = services.clock.now();
            let claimed = match LeaderToken::with_lock(&state_dir, || {
                store_clone.acquire_next_review(&run_id_candidate, std::process::id(), clock_now)
            })? {
                Some(c) => c,
                None => break 'review_dispatch,
            };
            // Count the claim immediately (same discipline as the
            // issue arm): circuit-blocked and pool-saturated entries
            // still consume quota so a flood cannot starve real work.
            processed_review += 1;

            // 6.5a.2. Circuit-breaker probe (same shape as the issue
            //         arm, keyed on the repository full name).
            let repo_key = claimed.entry.target.repository.full_name();
            let (repo_admit, provider_admit, llm_admission) = {
                let store = circuit_store.lock().map_err(|_| {
                    CaduceusError::Other("circuit mutex poisoned during review admit".into())
                })?;
                let llm_admission = match &llm_origin {
                    Some(origin) => {
                        Some(llm_circuit::admit(&store, services.clock.as_ref(), origin)?)
                    }
                    None => None,
                };
                (
                    store.try_admit("repository", &repo_key, services.clock.as_ref())?,
                    store.try_admit("provider", "github", services.clock.as_ref())?,
                    llm_admission,
                )
            };

            let circuit_blocked = matches!(
                (&repo_admit, &provider_admit),
                (
                    AdmissionResult::CircuitOpen { .. } | AdmissionResult::MaxDegradedAgeExceeded,
                    _
                ) | (
                    _,
                    AdmissionResult::CircuitOpen { .. } | AdmissionResult::MaxDegradedAgeExceeded
                )
            );

            if circuit_blocked {
                let log_path = state_dir.join("processor.log");
                let mut guard = ReviewRunGuard::new(
                    claimed.claim.clone(),
                    Arc::clone(&review_store),
                    log_path,
                    claimed.entry.target.clone(),
                    review_runner.clone(),
                );
                let err = CaduceusError::CircuitOpen {
                    scope: "repository",
                    scope_id: repo_key.clone(),
                    retry_after: 1800,
                    probe_in_flight: false,
                };
                let class = classify_error(&err);
                let outcome =
                    handle_review_infra_or_retry(cfg.clone(), &mut guard, &err, class).await?;
                let _ = outcome;
                if last_error.is_none() {
                    last_error = Some(err);
                }
                continue 'review_dispatch;
            }

            // 6.5a.2b. LLM-provider circuit (#615): same requeue
            // contract as the legacy scopes, but the synthesized
            // error carries the actual admission detail (origin
            // scope_id, retry_after, probe_in_flight) instead of
            // hardcoded constants. After K consecutive failed
            // probes the claim sweeps to NeedsAttention instead
            // of requeueing (slice 3, hybrid D4).
            let llm_probing = match &llm_admission {
                None => false,
                Some(llm_circuit::LlmAdmission::Go { probing }) => *probing,
                Some(llm_circuit::LlmAdmission::Exhausted {
                    retry_after,
                    consecutive_failures,
                    last_failure_at,
                    opened_at,
                }) => {
                    let origin = llm_origin
                        .as_deref()
                        .expect("LLM Exhausted implies an origin was checked");
                    let log_path = state_dir.join("processor.log");
                    let mut guard = ReviewRunGuard::new(
                        claimed.claim.clone(),
                        Arc::clone(&review_store),
                        log_path,
                        claimed.entry.target.clone(),
                        review_runner.clone(),
                    );
                    let err = CaduceusError::CircuitOpen {
                        scope: llm_circuit::LLM_PROVIDER_SCOPE,
                        scope_id: origin.to_string(),
                        retry_after: *retry_after,
                        probe_in_flight: false,
                    };
                    let error_text = err.to_string();
                    crate::runtime::audit::emit_needs_attention(
                        llm_circuit::LLM_PROVIDER_SCOPE,
                        origin,
                        "llm_circuit_exhausted",
                        &crate::scheduler::circuit::ExhaustedEntry {
                            scope: llm_circuit::LLM_PROVIDER_SCOPE.to_string(),
                            scope_id: origin.to_string(),
                            consecutive_failures: *consecutive_failures,
                            last_failure_at: *last_failure_at,
                            opened_at: *opened_at,
                        },
                    );
                    guard
                        .finish_needs_attention(
                            &error_text,
                            "llm_circuit_exhausted",
                            "LLM provider unreachable after repeated failed probes; \
                             fix the endpoint or config, then requeue the entry",
                        )
                        .await?;
                    if last_error.is_none() {
                        last_error = Some(err);
                    }
                    continue 'review_dispatch;
                }
                Some(llm_circuit::LlmAdmission::Skip {
                    retry_after,
                    probe_in_flight,
                }) => {
                    let origin = llm_origin
                        .as_deref()
                        .expect("LLM Skip implies an origin was checked");
                    let log_path = state_dir.join("processor.log");
                    let mut guard = ReviewRunGuard::new(
                        claimed.claim.clone(),
                        Arc::clone(&review_store),
                        log_path,
                        claimed.entry.target.clone(),
                        review_runner.clone(),
                    );
                    let err = CaduceusError::CircuitOpen {
                        scope: llm_circuit::LLM_PROVIDER_SCOPE,
                        scope_id: origin.to_string(),
                        retry_after: *retry_after,
                        probe_in_flight: *probe_in_flight,
                    };
                    let class = classify_error(&err);
                    let outcome =
                        handle_review_infra_or_retry(cfg.clone(), &mut guard, &err, class).await?;
                    let _ = outcome;
                    if last_error.is_none() {
                        last_error = Some(err);
                    }
                    continue 'review_dispatch;
                }
            };

            // 6.5a.3. Admit the entry to the worker pool. Review
            //         claims MUST NOT bypass `pool.admit` — the
            //         shared pool enforces `in_flight <=
            //         worker_parallelism`, at most
            //         `per_repo_parallelism` concurrent targets per
            //         repo, and host-wide per-revision exclusion
            //         via the lease keyed by this exact
            //         `(repo, PR, head_sha)` (#578 / SCHED-001).
            //         Distinct PRs/revisions of one repo therefore
            //         overlap up to the per-repo cap; the identical
            //         revision is refused (requeued), never run
            //         twice concurrently.
            let lease_key = format!(
                "repo:{}",
                crate::state::review::review_queue_key(&claimed.entry.target)
            );
            let admit = match pool.admit(&lease_key, &repo_key).await {
                Ok(a) => a,
                Err(err) => {
                    // PoolSaturated / DrainTimeout is an
                    // infrastructure failure: requeue with backoff
                    // and continue the drain (mirror of the issue
                    // arm).
                    let log_path = state_dir.join("processor.log");
                    let mut guard = ReviewRunGuard::new(
                        claimed.claim.clone(),
                        Arc::clone(&review_store),
                        log_path,
                        claimed.entry.target.clone(),
                        review_runner.clone(),
                    );
                    let class = classify_error(&err);
                    let outcome =
                        handle_review_infra_or_retry(cfg.clone(), &mut guard, &err, class).await?;
                    let _ = outcome;
                    if last_error.is_none() {
                        last_error = Some(err);
                    }
                    continue 'review_dispatch;
                }
            };

            // 6.5a.4. Spawn `run_review_claim` into the SAME JoinSet.
            let log_path = state_dir.join("processor.log");
            let guard = ReviewRunGuard::new(
                claimed.claim.clone(),
                Arc::clone(&review_store),
                log_path,
                claimed.entry.target.clone(),
                review_runner.clone(),
            );
            let services_for_task = Arc::clone(&services);
            let store_for_task = Arc::clone(&review_store);
            let client_for_task = Arc::clone(&client);
            let cfg_for_task = cfg.clone();
            let cancellation_for_task = cancellation.clone();
            let resolve_remote_for_task = Arc::clone(&resolve_remote);
            let llm_binding_for_task =
                llm_origin
                    .as_ref()
                    .map(|origin| llm_circuit::LlmProbeBinding {
                        store: Arc::clone(&circuit_store),
                        origin: origin.clone(),
                        probing: llm_probing,
                    });

            set.spawn(async move {
                let mut guard = guard;
                let mut task_http_status: Option<u16> = None;
                let outcome = run_review_claim(
                    cfg_for_task,
                    &services_for_task,
                    client_for_task,
                    store_for_task.as_ref(),
                    claimed,
                    &mut guard,
                    cancellation_for_task,
                    &mut task_http_status,
                    // The Admission RAII guard rides into the task so
                    // the pool permit is held for the worker's full
                    // lifetime (per-task admission contract).
                    admit,
                    resolve_remote_for_task,
                    llm_binding_for_task,
                )
                .await;
                (outcome, task_http_status)
            });

            // 6.5a.5. Same JoinSet cap as the issue arm.
            if set.len() >= worker_parallelism {
                if let Some(joined) = set.join_next().await {
                    fold_joined(
                        joined,
                        &mut http_status,
                        &mut last_error,
                        "review worker task join error",
                    );
                }
            }
        }

        // 6.5b. Quarantine orphan sweep: the
        //      crash-recovery backstop for per-PR fork-quarantine
        //      clones. A clone whose review queue key
        //      (`owner/repo#pr@head_sha`) is not in any queued or
        //      in-progress review entry is removed with a forensic
        //      `.removed` marker — the guard normally removes clones
        //      at terminal status; this sweep catches clones whose
        //      daemon crashed before the guard ran. Best-effort:
        //      log-and-continue, never aborts the tick.
        let active_keys: Vec<String> = match review_store.review_queue_snapshot() {
            Ok(snapshot) => snapshot
                .entries
                .values()
                .filter(|entry| entry.phase.is_active())
                .map(|entry| crate::state::review::review_queue_key(&entry.target))
                .collect(),
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "review quarantine sweep: queue snapshot failed; skipping sweep"
                );
                Vec::new()
            }
        };
        let sweep_runner = services.git.runner().clone();
        match crate::repo::fork_quarantine::ForkQuarantine::sweep(
            &state_dir,
            &sweep_runner,
            &active_keys,
        )
        .await
        {
            Ok(removed) => {
                if removed > 0 {
                    info!(removed, "fork quarantine sweep removed orphan clones");
                }
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "fork quarantine sweep failed; continuing tick"
                );
            }
        }
    }

    // 6.6. Fold any finished in-flight tasks. In drain-all mode
    //      (one-shot tick) this awaits the JoinSet to empty; in
    //      loop mode only already-finished tasks are folded and
    //      the rest carry over to the next iteration. Every
    //      per-task http_status gets folded into the outer slot,
    //      every per-task error is captured in `last_error`.
    if drain_all {
        while let Some(joined) = set.join_next().await {
            fold_joined(
                joined,
                &mut http_status,
                &mut last_error,
                "worker task join error",
            );
        }
    } else {
        while let Some(joined) = set.try_join_next() {
            fold_joined(
                joined,
                &mut http_status,
                &mut last_error,
                "worker task join error",
            );
        }
    }

    // 7. Persist the final tick outcome. With the queue
    //    drained, the tick reports `Idle304` if every polled
    //    repo returned a cached 304, otherwise `IdleEmpty`.
    let outcome = if any_304 && !any_200 {
        TickOutcome::Idle304
    } else {
        TickOutcome::IdleEmpty
    };
    finish_tick_outcome(
        &gate,
        meta.as_ref(),
        now,
        outcome,
        http_status,
        cfg.poll_interval_seconds,
        last_error.as_ref(),
    )?;
    Ok(outcome)
}
