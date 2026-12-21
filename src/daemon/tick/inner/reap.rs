//! Tick phase: stale-claim reaping and retention/GC sweeps
//! (steps 3.2b-3.5i), then circuit-store open and the
//! awaiting-review poll (steps 3.6-3.7). Extracted mechanically
//! from `tick_inner`; every sweep remains best-effort
//! log-and-continue exactly as before.

use std::path::Path;
use std::sync::{Arc, Mutex};

use tracing::info;

use crate::daemon::orchestration::Services;
use crate::daemon::tick::awaiting_review::poll_awaiting_review_entries;
use crate::github::Client;
use crate::infra::config::Config;
use crate::infra::error::CaduceusResult;
use crate::scheduler::circuit::{CircuitConfig, CircuitStore};
use crate::state::queue::{DaemonLock, StateStore};
use crate::worktree::GitRunner;

pub(super) async fn reap(cfg: &Config, services: &Services, state_dir: &Path, use_sqlite: bool) {
    let _ = crate::state::queue::reap_stale_claims(
        state_dir,
        services.clock.now(),
        cfg.stale_run_hours,
    )
    .await;

    // 3.2b. Reap orphan REVIEW claims: sibling pass over
    // `review-claims/` with the same liveness rule as the issue
    // reaper. The issue pass above never touches the review dir and
    // this pass never touches `claims/` (sibling-queue invariant).
    let _ = crate::state::queue::reap_stale_review_claims(
        state_dir,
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
    match DaemonLock::try_acquire(state_dir) {
        Ok(Some(_recover_lock)) => match crate::infra::install::recover_temp_artifacts(state_dir) {
            Ok(0) => {}
            Ok(removed) => info!(removed, "orphaned temp artifacts recovered"),
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "temp artifact recovery failed; continuing tick"
                )
            }
        },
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
        match DaemonLock::try_acquire(state_dir) {
            Ok(Some(_gc_lock)) => {
                match crate::worktree::gc::gc(cfg, cfg.worktree_gc_older_than_days, false).await {
                    Ok(removed) => info!(removed, "auto worktree gc completed"),
                    Err(err) => {
                        tracing::warn!(error = %err, "auto worktree gc failed; continuing tick")
                    }
                }
                // Review worktree sweep: same lock, same
                // best-effort log-and-continue contract.
                let review_runner = GitRunner::new(cfg);
                match crate::repo::review_worktree::gc_review_worktrees(
                    cfg,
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
    match crate::worktree::attic::sweep(cfg).await {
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
    match crate::state::retention::prune_backups(state_dir, cfg.run_retention_days) {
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
        state_dir,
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
    match crate::state::store::open_in(state_dir) {
        Ok(conn) => {
            let oci_runs = crate::state::oci_run::OciRunDao::new(conn);
            match crate::state::retention::prune_oci_run_dirs_with_ceiling(
                state_dir,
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
    match crate::state::store::open_in(state_dir) {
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
    if let Err(err) = crate::state::store::checkpoint_wal(state_dir) {
        tracing::warn!(error = %err, "wal checkpoint failed; continuing tick");
    }

    // 3.5g. Prune fork-quarantine forensic removal markers
    //      older than `run_retention_days`. Best-effort like
    //      its siblings. Markers are write-once breadcrumbs
    //      left by quarantine teardown; the clones they record
    //      are already gone, so ageing markers out loses no
    //      live state.
    match crate::state::retention::prune_quarantine_markers(state_dir, cfg.run_retention_days) {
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
        state_dir,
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
        match DaemonLock::try_acquire(state_dir) {
            Ok(Some(_vacuum_lock)) => match crate::state::store::incremental_vacuum(state_dir) {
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
}

pub(super) async fn open_circuit_and_poll_awaiting(
    cfg: &Config,
    services: &Services,
    state_dir: &Path,
    store: &Arc<StateStore>,
) -> CaduceusResult<Arc<Mutex<CircuitStore>>> {
    // 3.6. Open the SQLite state store for circuit breaker access.
    // Wrapped in a Mutex so the PR-surface helpers (Send-bound across
    // `.await`) and the later dispatch probes share one connection
    // without holding the lock across HTTP (#455). The `Arc` shares
    // the store with spawned review claim tasks (LLM circuit
    // recording binding, #615 slice 1).
    let sqlite_conn = crate::state::store::open_in(state_dir)?;
    let circuit_store = Arc::new(Mutex::new(CircuitStore::new(
        sqlite_conn,
        CircuitConfig::from_config(cfg),
    )));

    // 3.7. Poll awaiting-review entries for PR merge status.
    let poll_client: Arc<Client> = Arc::clone(services.github.inner());
    if let Err(err) = poll_awaiting_review_entries(store.as_ref(), poll_client.as_ref(), cfg).await
    {
        tracing::warn!(error = %err, "awaiting-review poll failed (best-effort)");
    }
    Ok(circuit_store)
}
