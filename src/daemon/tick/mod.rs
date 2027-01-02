//! The single canonical tick.
//!
//! [`run`], [`run_with_config`], and [`tick`] together implement
//! the per-tick controller. The
//! controller is the only entry point the daemon's CLI exposes:
//! the explicit `caduceus run` and the cron tick both funnel
//! through [`run`].
//!
//! The order of operations is the contractually-documented
//! one:
//!
//! 1. Load + validate config, initialise structured logging.
//! 2. Take `scheduler.lock` (`LeaderToken`, held for the whole
//!    tick so vacuum/migration cannot rename `state.db` under a
//!    live tick). On contention return
//!    [`TickOutcome::SkippedConcurrent`] / exit 0.
//! 3. Open [`MetaStore`], [`CadenceGate`], and enforce the rate-limit
//!    and cadence gates; persist `last_tick_started` and the gated
//!    outcome. On the first iteration, reconcile OCI containers while
//!    skipping any run whose per-run `lifecycle.lock` is held by a
//!    live peer.
//! 4. Under `daemon.lock` (`DaemonLock`), reap stale claims /
//!    abandoned worktrees; recover orphaned atomic-write temporaries;
//!    prune state-dir backup/corruption archives, finished-run
//!    artifacts (transcripts, results, previews, stale heartbeats),
//!    terminal OCI run directories past `run_retention_days`, and
//!    lease rows past the lease-retention grace bound.
//! 5. Build the typed GitHub [`Client`] and discover watched
//!    repos. Then, when a `review:` block and not in
//!    dry run, poll watched repos' pull requests and admit
//!    genuinely new head revisions into the review queue:
//!    eligibility filtering, SHA-anchored mirror fetch +
//!    merge-base capture at admission, bounded by
//!    `max_reviews_per_tick`. Per-repo failures
//!    log-and-continue; the step never aborts the tick.
//!    Between discovery and the publication poll (serialized across
//!    processes by `publish.lock` + atomic publication CAS), scan open
//!    PRs' comments for the configured `rerun_command` and
//!    enqueue an explicit same-SHA re-review when an
//!    allowlisted author asked. The tick never opens the
//!    issue queue store; any legacy issue entries in state
//!    are ignored entirely.
//! 6. Claim eligible review entries via `acquire_next_review`
//!    through the worker pool and JoinSet, bounded by
//!    `max_reviews_per_tick`; fold finished tasks. Spawn the
//!    worker through the canonical supervisor and classify
//!    every error into a [`FailureClass`]; teardown always runs.
//! 7. Persist `last_tick_finished` and the final outcome: the
//!    folded worker outcome (`Processed`/`Failed`/`Cancelled`/
//!    `RateLimited` by precedence), else
//!    [`TickOutcome::IdleEmpty`] when nothing was processed.

// Submodule declarations and re-exports.

pub mod awaiting_review;
pub mod inner;
pub mod llm_circuit;
pub mod merge_watch;
pub mod per_review;
pub mod pr_surface;
pub mod review_discovery;
pub mod review_finalize_step;
pub mod review_rerun;
pub mod run;

pub use self::inner::tick_inner;
pub use self::review_discovery::*;
pub use self::review_rerun::*;
pub use self::run::{
    build_worker_pool, race_tick_with_listener, run, run_blocking, run_with_config,
    run_with_config_and_clock, tick, tick_error_exits, MAX_CONSECUTIVE_ERROR_WINDOW_SECS,
};

pub use self::awaiting_review::exit_code_for;
#[cfg(feature = "test-seams")]
pub use self::awaiting_review::{
    exit_code_for_tests, extract_http_status_for_tests, outcome_for_class_for_tests,
    outcome_for_fold_for_tests,
};
#[cfg(feature = "test-seams")]
pub use self::run::{fold_joined_for_tests, run_with_config_and_clock_paced};

/// Recovery hint persisted for the terminal/unknown
/// NeedsAttention fallbacks (issue router, review router,
/// and the zero-Ok partial finish): single source so the
/// three operator surfaces cannot diverge, and distinct
/// from the error text by design — status renders both.
pub const TERMINAL_UNKNOWN_RECOVERY_HINT: &str =
    "fix the cause (see the run log/capture), then requeue the entry";
