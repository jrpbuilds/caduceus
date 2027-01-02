//! Tick entry points: cron/long-lived runners and the
//! one-shot [`tick`] wrapper around `tick_inner`.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use crate::daemon::orchestration::{classify_error, FailureClass, Services, SystemClock};
use crate::daemon::tick::awaiting_review::{exit_code_for, finish_tick_outcome};
use crate::github::Client;
use crate::infra::config::Config;
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::logging;
use crate::scheduler::{DrainConfig, LeaderToken, Pool};
use crate::signals;
use crate::state::meta::{CadenceGate, MetaStore, TickOutcome};
use crate::worktree::GitRunner;

use tokio::task::JoinSet;

use super::inner::tick_inner;

// Public surface

/// Cron entry point. Loads config from the
/// canonical resolver chain, initialises the structured log
/// stream, and runs a single tick under a fresh
/// [`CancellationToken`]. The exit code follows the
/// contract: 0 for processed / idle / concurrent / cadence /
/// rate-limited / cancelled outcomes; 1 for configuration,
/// corruption, invariant, or unrecovered pipeline failures.
pub fn run() -> CaduceusResult<u8> {
    // Block SIGINT/SIGTERM before any config / logging work so a
    // signal delivered during startup pends instead of hitting the
    // default disposition and killing the process.
    // Idempotent; `run_blocking` blocks again and installs the
    // handlers / restores the mask.
    signals::block_idle_signals()
        .map_err(|err| CaduceusError::Other(format!("block idle signals: {err}")))?;
    let cfg = Config::load()?;
    let log_path = cfg.log_path.clone();
    let _log_guard = logging::init_with_rotation(&log_path, cfg.log_max_bytes, cfg.log_keep_files)?;
    let outcome = run_blocking(cfg, false)?;
    Ok(exit_code_for(&outcome))
}

/// Build the worker pool for a tick from `cfg`: global permits
/// from `worker_parallelism`, the per-repo cap from
/// `per_repo_parallelism`, and the host-wide lease store rooted
/// at `state_dir` (opened lazily on first admission). Extracted
/// from [`run_blocking`] so the config-to-pool wiring is pinned
/// by a test rather than duplicated in test code.
pub fn build_worker_pool(cfg: &Config) -> Arc<Pool> {
    // The lease TTL must cover a full run even if renewal stalls,
    // so the effective TTL floors at the run timeout; live
    // admissions renew at third-TTL intervals on top of that.
    let lease_ttl = std::time::Duration::from_secs(
        cfg.worker_lease_ttl_seconds
            .max(cfg.run_timeout_seconds.saturating_add(60)),
    );
    Arc::new(
        Pool::new(
            cfg.worker_parallelism,
            DrainConfig::from_seconds_and_ms(cfg.drain_timeout_seconds, cfg.backpressure_budget_ms),
        )
        .with_per_repo_parallelism(cfg.per_repo_parallelism)
        .with_lease_store_dir(cfg.state_dir.clone(), lease_ttl),
    )
}

/// Run a single tick on a fresh `current_thread` runtime.
/// Exposed so `status` and the CLI's other subcommands can
/// drive a tick-style `async` driver without owning a runtime.
/// The signal listener runs concurrently with the tick and
/// shares the `CancellationToken` so a SIGINT or SIGTERM
/// cancels the in-flight work and the orchestrator returns
/// `TickOutcome::Cancelled` / exit 0.
pub fn run_blocking(cfg: Config, long_lived: bool) -> CaduceusResult<TickOutcome> {
    // Block SIGINT/SIGTERM before the runtime spawns its worker
    // threads. Every worker thread inherits the blocked
    // mask and restores its own mask via the `on_thread_start` hook
    // below once `install_idle_handlers` has installed the tokio
    // handlers; the orchestrator thread restores its mask right after
    // the eager registration inside `block_on`. This closes the
    // pre-registration default-disposition window (a blocked signal
    // pends and is delivered to the installed handler on unblock,
    // never to the default disposition) and guarantees handler
    // installation precedes the tick arm. Idempotent with the block in
    // [`run`] / `main`.
    signals::block_idle_signals()
        .map_err(|err| CaduceusError::Other(format!("block idle signals: {err}")))?;
    // A multi-threaded runtime is required so the sync finalize
    // helpers (commit / push / status) can drive their async git
    // operations via `tokio::task::block_in_place` + `Handle::block_on`.
    // `block_in_place` is only valid on a multi-threaded runtime; a
    // `current_thread` runtime would panic there. The tick itself is a
    // single sequential async flow, so the worker pool only matters to
    // `block_in_place`, not to per-tick concurrency.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .on_thread_start(|| {
            // Workers inherit the blocked SIGINT/SIGTERM mask from the
            // orchestrator thread. Wait for the tokio handlers, then
            // restore this worker's mask so worker subprocesses never
            // inherit a blocked SIGTERM (supervisor TERM-to-KILL
            // contract).
            crate::daemon::signals::unblock_worker_after_handlers_installed();
        })
        .build()
        .map_err(|err| CaduceusError::Other(format!("build tokio runtime: {err}")))?;
    let cancellation = CancellationToken::new();
    // Open the host-wide lease store once per process. The pool
    // consults this before granting a permit so overlapping cron
    // ticks cannot execute the same target twice or exceed the
    // configured `worker_parallelism` (the bounded
    // single-host concurrency contract). The
    // per-repo cap (`per_repo_parallelism`, default 1) bounds
    // same-repo overlap independently: effective same-repo
    // concurrency is `min(global permits available, per-repo
    // cap)`. `LeaseStore::open` returns `CaduceusError::State(...)`
    // on I/O failure, which surfaces as a non-zero exit per the
    // CLI contract.
    // Lease store is opened lazily on first pool.admit() — idle ticks
    // never create state.db on disk.
    let pool = build_worker_pool(&cfg);
    let state_dir = cfg.state_dir.clone();
    let outcome = rt.block_on(async move {
        // Wake the runtime workers even if registration fails or the
        // closure panics, so `Runtime::drop` never deadlocks on them.
        let _wake_workers = signals::WakeWorkersGuard;
        // Eagerly register both signal streams BEFORE the select! arms
        // are polled, so the tick arm is never polled with handlers
        // uninstalled. Registration is synchronous (tokio
        // `signal_enable` → `signal_hook_registry::register`), so once
        // this returns the OS-level handlers exist.
        let (int_stream, term_stream) = signals::install_idle_handlers()
            .map_err(|err| CaduceusError::Other(format!("install idle signal handlers: {err}")))?;
        // Restore this thread's mask immediately after registration —
        // a signal that was pending during the blocked window is now
        // delivered to the installed handler (graceful cancel), and
        // the second-signal escalation path stays fully unblocked.
        signals::unblock_idle_signals()
            .map_err(|err| CaduceusError::Other(format!("unblock idle signals: {err}")))?;
        let mut run_fut = std::pin::pin!(run_with_config(
            cfg,
            Arc::clone(&pool),
            cancellation.clone(),
            long_lived,
        ));
        race_tick_with_listener(
            run_fut.as_mut(),
            signals::listen_on(pool, cancellation.clone(), int_stream, term_stream),
            long_lived,
        )
        .await
    });
    // Shutdown WAL checkpoint: fold frames back into the main
    // database file and truncate the -wal so the next start
    // does not depend on WAL recovery. Best-effort — a failure
    // (e.g. another reader holding the WAL) leaves the frames
    // for the next open to recover.
    let _ = crate::state::store::checkpoint_wal(&state_dir);
    outcome
}

/// Race the tick against the signal listener.
///
/// The listener drains the pool and cancels the shared token before
/// returning. Awaiting (rather than dropping) the tick future then
/// lets it observe the cancellation and finish finalization —
/// bounded final drain, fold + persistence, cache flush — instead
/// of being dropped at the cancel instant. Second-signal escalation
/// stays owned by the watcher `listen_on` spawns, so this await
/// cannot lose the kill path. The one-shot arm discards the tick
/// outcome and reports `Cancelled` (exit 0); the long-lived arm
/// propagates the tick's own outcome.
pub async fn race_tick_with_listener<TickFut, ListenFut>(
    mut tick_fut: Pin<&mut TickFut>,
    listener: ListenFut,
    long_lived: bool,
) -> CaduceusResult<TickOutcome>
where
    TickFut: Future<Output = CaduceusResult<TickOutcome>>,
    ListenFut: Future<Output = std::io::Result<()>>,
{
    tokio::select! {
        outcome = tick_fut.as_mut() => outcome,
        res = listener => match res {
            Ok(()) if long_lived => tick_fut.await,
            // One-shot keeps its exit-0-on-cancel contract;
            // awaiting only adds the finalization window.
            Ok(()) => {
                let _ = tick_fut.await;
                Ok(TickOutcome::Cancelled)
            }
            Err(err) => Err(CaduceusError::Other(format!(
                "signal listener: {err}"
            ))),
        },
    }
}

/// Wall-clock window the long-lived loop tolerates a
/// continuous streak of non-terminal tick errors before
/// exiting non-zero, so persistent failures surface as a
/// process exit instead of looping forever. Sized
/// generously — 60 minutes — so a long transient outage
/// (e.g. a GitHub secondary rate limit cooling down) does
/// not trip it at any poll interval; deterministic local
/// failures bypass the bound via `tick_error_exits`. The
/// streak starts at the first error's clock reading and
/// any non-error tick outcome resets it. (A tick-count
/// budget was replaced here: at poll=1 a 30-tick budget
/// expired inside a single secondary-limit cooldown.)
pub const MAX_CONSECUTIVE_ERROR_WINDOW_SECS: u64 = 60 * 60;

/// Whether a tick error escaping `tick_inner` exits the
/// long-lived process immediately instead of
/// warn-and-continue: Terminal class (refuse-to-operate)
/// and deterministic local failures (`StateCorrupt`,
/// `StoreVersionUnsupported`, `Config`,
/// `ConfigMissingSection`, and `GitHubApi` 401 — an
/// unrecoverable credential retry cannot fix) — so
/// surface them. A `GitHubApi` 404 is deliberately absent:
/// per-repo poll 404s are diagnosed per-repo
/// inside the poll and never escape the tick, and any
/// other escaping 404 is a warn-and-continue remote
/// failure under the wall-clock window below, not a
/// proven daemon-level dead resource. Everything else
/// (transient Infrastructure — Worker,
/// RateLimit (typed secondary limits included),
/// Cancellation, other remote errors)
/// keeps the loop alive up to
/// `MAX_CONSECUTIVE_ERROR_WINDOW_SECS` of continuous
/// erroring; `tick_inner`
/// already persisted the failure and the cadence gate
/// paces retries.
pub fn tick_error_exits(err: &CaduceusError) -> bool {
    matches!(classify_error(err), FailureClass::Terminal)
        || matches!(
            err,
            CaduceusError::StateCorrupt { .. }
                | CaduceusError::StoreVersionUnsupported { .. }
                | CaduceusError::Config(_)
                | CaduceusError::ConfigMissingSection { .. }
                | CaduceusError::GitHubApi { status: 401, .. }
        )
}

/// Like [`run`] but accepts a pre-loaded [`Config`] and a
/// [`CancellationToken`]. Tests use this signature so they
/// can drive a tick with a custom config and cancel the
/// tick before it returns. Production code paths go through
/// [`run`]. With `long_lived`, ticks iterate in-process over a
/// retained dispatch JoinSet until cancellation; otherwise a
/// single draining tick runs (the cron contract).
pub async fn run_with_config(
    cfg: Config,
    pool: Arc<Pool>,
    cancellation: CancellationToken,
    long_lived: bool,
) -> CaduceusResult<TickOutcome> {
    run_with_config_and_clock(cfg, pool, cancellation, long_lived, Arc::new(SystemClock)).await
}

/// [`run_with_config`] with an injectable clock. The
/// long-lived loop reads `services.clock` for its
/// continuous-error streak bound
/// ([`MAX_CONSECUTIVE_ERROR_WINDOW_SECS`]), so tests can
/// advance wall-clock time between iterations without
/// real sleeps; production passes [`SystemClock`] via
/// [`run_with_config`]. Pace sleeps stay real
/// (`tokio::time::sleep`), so iteration cadence is
/// unaffected; the cadence gate also reads
/// `services.clock`, so gate-aware poll timing follows
/// the injected clock.
pub async fn run_with_config_and_clock(
    cfg: Config,
    pool: Arc<Pool>,
    cancellation: CancellationToken,
    long_lived: bool,
    clock: Arc<dyn crate::daemon::orchestration::Clock>,
) -> CaduceusResult<TickOutcome> {
    run_with_config_inner(cfg, pool, cancellation, long_lived, clock, None).await
}

#[cfg(feature = "test-seams")]
#[doc(hidden)]
pub async fn run_with_config_and_clock_paced(
    cfg: Config,
    pool: Arc<Pool>,
    cancellation: CancellationToken,
    long_lived: bool,
    clock: Arc<dyn crate::daemon::orchestration::Clock>,
    pace: std::time::Duration,
) -> CaduceusResult<TickOutcome> {
    run_with_config_inner(cfg, pool, cancellation, long_lived, clock, Some(pace)).await
}

async fn run_with_config_inner(
    cfg: Config,
    pool: Arc<Pool>,
    cancellation: CancellationToken,
    long_lived: bool,
    clock: Arc<dyn crate::daemon::orchestration::Clock>,
    pace_override: Option<std::time::Duration>,
) -> CaduceusResult<TickOutcome> {
    let client = Arc::new(Client::with_config(&cfg)?);
    let git = GitRunner::with_client(&cfg, &client);
    let disk = Arc::new(crate::infra::disk::DiskPressureGuard::from_config(&cfg));
    let services = Services::production(
        &cfg,
        clock,
        Arc::clone(&client),
        git,
        Arc::clone(&pool),
        disk,
    );
    if !long_lived {
        let outcome = tick(cfg, services, pool, cancellation).await;
        flush_http_cache(&client);
        return outcome;
    }
    // Long-lived loop: iterate ticks in-process, retaining the
    // dispatch JoinSet across iterations so admissions and
    // dispatches keep flowing while earlier reviews are still
    // running (bounded by the same pool permits and per-repo cap).
    // One-shot callers/tests use `tick`, which drains fully.
    // Shared `loop.lock` held until this process returns: between
    // iterations the tick-scoped scheduler lock drops while
    // in-flight workers and the pool's cached lease-store
    // connection keep `state.db` open, and vacuum/migration
    // refuse while any loop holds it shared. Overlapping loops
    // (rolling restarts) coexist under the shared flock; the
    // blocking acquire waits out a running vacuum instead of
    // entering unlocked, and I/O failure aborts startup.
    let _loop_lock = crate::state::LoopLock::acquire_shared(&cfg.state_dir)?;
    let mut set: JoinSet<(CaduceusResult<TickOutcome>, Option<u16>)> = JoinSet::new();
    let mut first = true;
    let mut last_cache_flush = services.clock.now();
    let mut error_streak_start: Option<chrono::DateTime<chrono::Utc>> = None;
    let result: CaduceusResult<TickOutcome> = loop {
        let outcome = tick_inner(
            cfg.clone(),
            services.clone(),
            Arc::clone(&pool),
            cancellation.clone(),
            &mut set,
            false,
            first,
        )
        .await;
        first = false;
        let now = services.clock.now();
        if now - last_cache_flush >= chrono::Duration::minutes(5) {
            flush_http_cache(&client);
            last_cache_flush = now;
        }
        match outcome {
            Ok(TickOutcome::Cancelled) => break Ok(TickOutcome::Cancelled),
            Ok(_) if cancellation.is_cancelled() => break Ok(TickOutcome::Cancelled),
            // A `Failed` outcome is a failed tick that returned
            // `Ok`, so it must feed the same wall-clock streak
            // bound as an `Err` instead of resetting it.
            Ok(TickOutcome::Failed) => {
                if cancellation.is_cancelled() {
                    break Ok(TickOutcome::Cancelled);
                }
                let streak_start = *error_streak_start.get_or_insert(now);
                let streak_secs = now.signed_duration_since(streak_start).num_seconds();
                if streak_secs >= MAX_CONSECUTIVE_ERROR_WINDOW_SECS as i64 {
                    break Err(CaduceusError::Other(
                        "tick reported Failed outcome continuously; exiting long-lived loop"
                            .to_string(),
                    ));
                }
                tracing::warn!(
                    streak_secs,
                    "tick reported Failed outcome; continuing long-lived loop"
                );
            }
            Ok(_) => {
                error_streak_start = None;
            }
            Err(err) => {
                if cancellation.is_cancelled() {
                    break Ok(TickOutcome::Cancelled);
                }
                // Terminal and deterministic local tick
                // errors exit immediately so the
                // operator/supervisor sees them. Transient
                // classes warn and iterate — tick_inner
                // already persisted the failure
                // (finish_tick_failure), the cadence gate
                // paces retries, and conditions like GitHub
                // secondary rate limits clear on their own —
                // but only inside a continuous
                // MAX_CONSECUTIVE_ERROR_WINDOW_SECS streak,
                // so a persistent remote failure surfaces as
                // a process exit instead of looping forever.
                if tick_error_exits(&err) {
                    break Err(err);
                }
                let streak_start = *error_streak_start.get_or_insert(now);
                let streak_secs = now.signed_duration_since(streak_start).num_seconds();
                if streak_secs >= MAX_CONSECUTIVE_ERROR_WINDOW_SECS as i64 {
                    break Err(err);
                }
                tracing::warn!(
                    error = %err,
                    streak_secs,
                    "tick failed; continuing long-lived loop"
                );
            }
        }
        // Pace from iteration completion, not start: the cadence
        // gate keys off `last_tick_finished`, so a start-relative
        // sleep would land the next precheck inside the window and
        // skip every other iteration. Cancellation-aware so
        // shutdown is not delayed by a full poll interval.
        let pace = pace_override
            .unwrap_or_else(|| std::time::Duration::from_secs(cfg.poll_interval_seconds.max(1)));
        tokio::select! {
            _ = tokio::time::sleep(pace) => {}
            _ = cancellation.cancelled() => break Ok(TickOutcome::Cancelled),
        }
    };
    // Final drain on shutdown: bounded wait for in-flight tasks.
    // The signal listener has already drained pool permits; tasks
    // still running at the deadline are abandoned on runtime drop
    // and their claims reaped by a later tick.
    let drain_timeout = std::time::Duration::from_secs(cfg.drain_timeout_seconds.max(1));
    let mut http_status: Option<u16> = None;
    let mut last_error: Option<CaduceusError> = None;
    let mut folded_outcome = TickOutcome::IdleEmpty;
    let drained = tokio::time::timeout(drain_timeout, async {
        while let Some(joined) = set.join_next().await {
            fold_joined(
                joined,
                &mut http_status,
                &mut last_error,
                &mut folded_outcome,
                "worker task join error",
            );
        }
    })
    .await;
    let abandoned = if drained.is_err() { set.len() } else { 0 };
    if abandoned > 0 {
        tracing::warn!(
            remaining = abandoned,
            "final drain timed out; abandoning in-flight tasks"
        );
    }
    if http_status.is_some() || last_error.is_some() {
        // Persist shutdown-folded slots like a tick finish would, so
        // failures folded during the final drain stay visible in
        // `caduceus status` instead of only in the log.
        let persisted: CaduceusResult<()> = (|| {
            let state_dir = cfg.state_dir.clone();
            let use_sqlite = cfg.state_backend == "sqlite";
            let meta = LeaderToken::with_lock(&state_dir, || {
                if use_sqlite {
                    MetaStore::open_sqlite(&state_dir)
                } else {
                    MetaStore::open(&state_dir)
                }
            })?;
            let gate = if use_sqlite {
                CadenceGate::open_with_store(MetaStore::open_sqlite(&state_dir)?)
            } else {
                LeaderToken::with_lock(&state_dir, || CadenceGate::open(&state_dir))?
            };
            let outcome = match folded_outcome {
                TickOutcome::RateLimited | TickOutcome::Failed | TickOutcome::Cancelled => {
                    folded_outcome
                }
                _ => result.as_ref().map(|o| *o).unwrap_or(TickOutcome::Failed),
            };
            finish_tick_outcome(
                &gate,
                &meta,
                services.clock.now(),
                outcome,
                http_status,
                cfg.poll_interval_seconds,
                last_error.as_ref(),
                services.github.last_rate_limit().as_ref(),
            )
        })();
        if let Err(err) = persisted {
            tracing::warn!(error = %err, "final drain outcome persistence failed");
        }
    }
    if let Some(err) = &last_error {
        tracing::warn!(error = %err, "final drain folded a task error");
    }
    flush_http_cache(&client);
    if abandoned > 0 && result.is_ok() {
        return Err(CaduceusError::Other(format!(
            "final drain timed out; {abandoned} task(s) abandoned (claims reaped on a later tick)"
        )));
    }
    result
}

fn flush_http_cache(client: &Client) {
    if let Err(err) = client.cache().flush() {
        tracing::warn!(error = %err, "http cache flush failed");
    }
}

// Precedence between folded worker outcomes: a later success
// never downgrades an earlier failure, and rate-limiting keeps
// the top slot so the cadence gate still arms.
fn fold_rank(outcome: TickOutcome) -> u8 {
    match outcome {
        TickOutcome::IdleEmpty => 0,
        TickOutcome::Processed => 1,
        TickOutcome::Cancelled => 2,
        TickOutcome::Failed => 3,
        TickOutcome::RateLimited => 4,
        // Skip outcomes are tick-level, never worker results.
        TickOutcome::SkippedConcurrent | TickOutcome::SkippedCadence => 0,
    }
}

fn fold_worker_outcome(folded: &mut TickOutcome, incoming: TickOutcome) {
    if fold_rank(incoming) > fold_rank(*folded) {
        *folded = incoming;
    }
}

/// Fold one finished dispatch task's result into the tick's
/// `http_status` / `last_error` slots (first-writer-wins) and its
/// outcome into `folded_outcome` by [`fold_rank`] precedence. A
/// worker `Err` folds by failure class, a panicked task as
/// `Failed`, so a failed-only tick no longer persists `IdleEmpty`.
pub(super) fn fold_joined(
    joined: Result<(CaduceusResult<TickOutcome>, Option<u16>), tokio::task::JoinError>,
    http_status: &mut Option<u16>,
    last_error: &mut Option<CaduceusError>,
    folded_outcome: &mut TickOutcome,
    join_error_prefix: &str,
) {
    match joined {
        Ok((Ok(outcome), status_opt)) => {
            if http_status.is_none() {
                *http_status = status_opt;
            }
            fold_worker_outcome(folded_outcome, outcome);
        }
        Ok((Err(err), status_opt)) => {
            if let Some(s) = status_opt {
                if http_status.is_none() {
                    *http_status = Some(s);
                }
            }
            fold_worker_outcome(
                folded_outcome,
                match classify_error(&err) {
                    FailureClass::RateLimit { .. } => TickOutcome::RateLimited,
                    FailureClass::Cancellation => TickOutcome::Cancelled,
                    _ => TickOutcome::Failed,
                },
            );
            if last_error.is_none() {
                *last_error = Some(err);
            }
        }
        Err(join_err) => {
            fold_worker_outcome(folded_outcome, TickOutcome::Failed);
            if last_error.is_none() {
                *last_error = Some(CaduceusError::Other(format!(
                    "{join_error_prefix}: {join_err}"
                )));
            }
        }
    }
}

#[cfg(feature = "test-seams")]
pub fn fold_joined_for_tests(
    joined: Result<(CaduceusResult<TickOutcome>, Option<u16>), tokio::task::JoinError>,
    http_status: &mut Option<u16>,
    last_error: &mut Option<CaduceusError>,
    folded_outcome: &mut TickOutcome,
    join_error_prefix: &str,
) {
    fold_joined(
        joined,
        http_status,
        last_error,
        folded_outcome,
        join_error_prefix,
    )
}

/// The canonical per-tick controller. Takes ownership of the
/// [`Config`] and a [`Services`] bundle so the tests can swap
/// fakes. The function follows the contractually-documented
/// order exactly and never panics on external input. It drains
/// its dispatch JoinSet to empty before returning (one-shot
/// semantics). The long-lived loop in `run_with_config` drives
/// `tick_inner` with a shared JoinSet instead.
pub async fn tick(
    cfg: Config,
    services: Services,
    pool: Arc<Pool>,
    cancellation: CancellationToken,
) -> CaduceusResult<TickOutcome> {
    let mut set: JoinSet<(CaduceusResult<TickOutcome>, Option<u16>)> = JoinSet::new();
    tick_inner(cfg, services, pool, cancellation, &mut set, true, true).await
}
