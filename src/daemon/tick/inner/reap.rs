//! Tick phase: stale review-claim reaping, retention/GC sweeps,
//! and circuit-store open. Every sweep is best-effort
//! log-and-continue: a failure logs and never aborts the tick.

use std::path::Path;
use std::sync::{Arc, Mutex};

use tracing::info;

use crate::daemon::orchestration::Services;
use crate::infra::config::Config;
use crate::infra::error::CaduceusResult;
use crate::scheduler::circuit::{CircuitConfig, CircuitStore};
use crate::state::DaemonLock;
use crate::worktree::GitRunner;

pub(super) async fn reap(cfg: &Config, services: &Services, state_dir: &Path, use_sqlite: bool) {
    // Reap orphan review claims in `review-claims/` (separate from
    // any legacy issue `claims/` files).
    match crate::state::review::reap_stale_review_claims(
        state_dir,
        services.clock.now(),
        cfg.stale_run_hours,
        use_sqlite,
    )
    .await
    {
        Ok(report) if !report.errors.is_empty() => {
            tracing::warn!(
                count = report.count,
                stale_reaped = report.stale_reaped,
                quarantined = report.quarantined,
                errors = ?report.errors,
                "stale review claim reap completed with errors; continuing tick"
            );
        }
        Ok(report) if report.count > 0 => {
            info!(
                count = report.count,
                stale_reaped = report.stale_reaped,
                quarantined = report.quarantined,
                "stale review claims reaped"
            );
        }
        Ok(_) => {}
        Err(err) => {
            tracing::warn!(
                error = %err,
                "stale review claim reap failed; continuing tick"
            );
        }
    }

    // Recover orphaned atomic-write temporaries in the
    // state root (`<target>.tmp.<16hex>` left behind by
    // interrupted writes). Runs under the DaemonLock so a
    // concurrent tick that loses the lock (and returns
    // SkippedConcurrent) can never unlink a temp file the
    // lock holder is mid-rename on. Contention is a silent
    // skip — the holder recovers on its own tick.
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

    // Reclaim stale review worktrees on the tick; the legacy
    // state-dir sweep stays manual-only via `caduceus worktree-gc`
    // so foreign developer checkouts never trigger tick log spam.
    if !cfg.worktree_gc_disabled {
        match DaemonLock::try_acquire(state_dir) {
            Ok(Some(_gc_lock)) => {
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

    // Prune state-dir backup/corruption archives older than
    // `run_retention_days`. The sweep only ever matches the
    // daemon's own timestamped archive classes; untimed corrupt
    // markers and active state files are never eligible.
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

    // Prune finished-run artifacts in `<state_dir>/runs/`
    // older than `run_retention_days`: worker
    // transcripts, archived results, dry-run previews, and
    // stale heartbeats. The heartbeat-freshness guard inside
    // the sweep mirrors the worktree-GC liveness rule, so an
    // in-flight run's files are never touched.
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

    // Prune terminal OCI run dirs in `<state_dir>/oci-runs/`
    // older than `run_retention_days`. The freshness floor
    // and non-terminal-row guard inside the sweep keep
    // in-flight runs untouched.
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

    // Garbage-collect lease rows past the retention grace
    // bound `now - (max(worker_lease_ttl_seconds,
    // run_timeout_seconds) + teardown_allowance)`:
    // per-target lease keys otherwise mint one permanent
    // row per review revision. The grace must cover the
    // worker timeout plus supervisor teardown (stop grace +
    // capture/kill/rm/absent bounds + slack), not TTL
    // alone, so no live `LeaseGuard` from a superseded
    // incarnation can drop after fencing-token recycling
    // (see `LeaseStore::gc_expired`).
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
                    .max(cfg.run_timeout_seconds)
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

    // Checkpoint the WAL (TRUNCATE): fold frames into the
    // main database file and reset the -wal so it cannot
    // grow without bound between process starts. Readers
    // holding the WAL make the checkpoint a no-op; the
    // next tick retries.
    if let Err(err) = crate::state::store::checkpoint_wal(state_dir) {
        tracing::warn!(error = %err, "wal checkpoint failed; continuing tick");
    }

    // Prune fork-quarantine forensic removal markers older
    // than `run_retention_days`. Markers are write-once
    // breadcrumbs left by quarantine teardown; the clones
    // they record are already gone, so ageing markers out
    // loses no live state.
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

    // Prune expired review-history rows older than
    // `review_history_retention_days` (the newest row per
    // (repo, pr, head) is always kept — publication
    // finalize depends on it). The log line carries rows +
    // result_json bytes so operators see exactly what aged
    // out.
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

    match crate::state::review::prune_expired_ci_rejections(
        state_dir,
        services.clock.now(),
        cfg.run_retention_days,
        use_sqlite,
    ) {
        Ok(0) => {}
        Ok(pruned) => info!(pruned, "ci rejection retention sweep completed"),
        Err(err) => tracing::warn!(
            error = %err,
            "ci rejection retention sweep failed; continuing tick"
        ),
    }

    // Return freed pages to the OS on INCREMENTAL stores
    // (retention deletions above and in earlier ticks leave
    // them on the freelist) and refresh planner statistics.
    // Runs under a freshly acquired DaemonLock like the
    // recovery and GC sweeps above: vacuuming while another
    // process holds the lock is skipped, never contended. On
    // stores without auto_vacuum=INCREMENTAL the pragma is a
    // no-op.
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

pub(super) async fn open_circuit_store(
    cfg: &Config,
    state_dir: &Path,
) -> CaduceusResult<Arc<Mutex<CircuitStore>>> {
    // Open the SQLite state store for circuit breaker access.
    // Wrapped in a Mutex so the PR-surface helpers (Send-bound across
    // `.await`) and the later dispatch probes share one connection
    // without holding the lock across HTTP. The `Arc` shares
    // the store with spawned review claim tasks (LLM circuit
    // recording binding).
    let sqlite_conn = crate::state::store::open_in(state_dir)?;
    let circuit_store = Arc::new(Mutex::new(CircuitStore::new(
        sqlite_conn,
        CircuitConfig::from_config(cfg),
    )));

    Ok(circuit_store)
}
