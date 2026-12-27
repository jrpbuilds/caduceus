//! In-tick review publication finalizer poll.
//!
//! After PR discovery: scan the review store for due finalizations
//! ([`crate::state::review::ReviewStore::due_finalizations`]) and run
//! the publication FSM ([`crate::review::finalize_review`]) for each.
//! After the sticky loop, run the check-lane scan
//! ([`crate::review::check_lane::run_due_check_lane_pass`]) for rows
//! whose lane a crash window left mid-flight; lane failures never
//! fold into `errors` (that counter keeps sticky meaning).
//!
//! Isolation mirrors discovery step: per-entry failures are
//! logged + counted + skipped (one bad entry never aborts the poll);
//! the step itself never returns `Err` for a per-entry condition and
//! never aborts the tick. Dispatch routing / completion-driven wakeups
//! remain — this module only polls.

use std::sync::atomic::{AtomicBool, Ordering};

use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

use crate::infra::error::CaduceusResult;
use crate::review::check_lane::{
    resolve_lane_context, run_due_check_lane_pass, run_startup_check_sweep, LaneContext,
};
use crate::review::{finalize_review, reconcile_interrupted_publications, FinalizeOutcome};
use crate::state::review::ReviewStore;
use crate::state::PublishLock;

/// Tick-wide finalizer counters (logged at step end).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PublicationStats {
    /// Entries the poll attempted to finalize.
    pub attempted: u32,
    /// Publications (created, updated, or idempotently confirmed).
    pub published: u32,
    /// Stale-generation suppressions.
    pub suppressed: u32,
    /// Quiet skips (PR-404, closed-unmerged, merged, non-success results) and
    /// pre-state guard passes (already-final, retry-not-due,
    /// concurrent-CAS loss, no state).
    pub skipped: u32,
    /// Retryable failures with persisted backoff.
    pub failed_retryable: u32,
    /// Interrupted attempts reconciled at poll head.
    pub reconciled_interrupted: u32,
    /// Passed verdicts unpublished past the stale threshold.
    pub stale_pending_warned: u32,
    /// Per-entry errors (store/parse failures) — logged + counted.
    pub errors: u32,
    /// Check runs bound (created or adopted) by lane passes.
    pub check_created: u32,
    /// Check runs completed by lane passes.
    pub check_completed: u32,
    /// Lane operations persisted for cross-tick retry.
    pub check_retried: u32,
    /// Lane runs abandoned (sticky unaffected).
    pub check_abandoned: u32,
    /// Runs supersede-completed or locally superseded.
    pub check_superseded: u32,
}

fn fold_outcome(stats: &mut PublicationStats, outcome: FinalizeOutcome) {
    match outcome {
        FinalizeOutcome::Published
        | FinalizeOutcome::PublishedUnchanged
        | FinalizeOutcome::PublishedRecreated => stats.published += 1,
        FinalizeOutcome::SuppressedStaleGeneration => stats.suppressed += 1,
        FinalizeOutcome::FailedRetryable { .. } => stats.failed_retryable += 1,
        FinalizeOutcome::NoState
        | FinalizeOutcome::AlreadyFinal
        | FinalizeOutcome::SkipRetryNotDue
        | FinalizeOutcome::SkipConcurrent
        | FinalizeOutcome::PrGone
        | FinalizeOutcome::SkippedClosedUnmerged
        | FinalizeOutcome::SkippedMerged => stats.skipped += 1,
    }
}

/// Startup orphan sweep runs once per process (first poll wins).
static STARTUP_SWEEP_DONE: AtomicBool = AtomicBool::new(false);

async fn poll_publication_with_ctx(
    client: &crate::github::Client,
    cfg: &crate::infra::config::Config,
    review_store: &ReviewStore,
    ctx: &LaneContext,
    seam: bool,
) -> CaduceusResult<PublicationStats> {
    let _publish_lock = match PublishLock::try_acquire(&review_store.state_dir())? {
        Some(lock) => lock,
        None => {
            info!(
                target: "caduceus",
                event = "review_publish_poll_skipped_concurrent",
                "publication lock contended; peer process is draining due publications"
            );
            return Ok(PublicationStats::default());
        }
    };
    if !STARTUP_SWEEP_DONE.swap(true, Ordering::SeqCst) {
        let sweep = run_startup_check_sweep(client, cfg, review_store, ctx).await;
        info!(
            target: "caduceus",
            ?sweep,
            "check startup sweep complete"
        );
    }
    let now = chrono::Utc::now();
    let reconciled = reconcile_interrupted_publications(review_store, now)?;
    let due = review_store.due_finalizations()?;
    let mut stats = PublicationStats {
        reconciled_interrupted: reconciled.interrupted,
        stale_pending_warned: reconciled.stale_pending_warned,
        ..PublicationStats::default()
    };
    for entry in &due {
        if seam {
            stats.attempted += 1;
        }
        match finalize_review(client, cfg, review_store, entry, now, ctx).await {
            Ok(outcome) => {
                if !seam {
                    stats.attempted += 1;
                }
                fold_outcome(&mut stats, outcome);
            }
            Err(err) => {
                warn!(
                    target: "caduceus",
                    error = %err,
                    repo = entry.repository.full_name(),
                    pr = entry.pull_request,
                    head_sha = entry.head_sha,
                    "review finalization failed; continuing"
                );
                stats.errors += 1;
            }
        }
    }
    let _lane_attempted = run_due_check_lane_pass(client, cfg, review_store, now, ctx).await;
    let snapshot = ctx.counters();
    stats.check_created = snapshot.check_created;
    stats.check_completed = snapshot.check_completed;
    stats.check_retried = snapshot.check_retried;
    stats.check_abandoned = snapshot.check_abandoned;
    stats.check_superseded = snapshot.check_superseded;
    Ok(stats)
}

/// Finalize due review publications. Per-entry isolation —
/// one bad entry is logged + counted; the poll continues. Lane
/// gates resolve once per pass and thread into every finalizer
/// and scan call.
pub(crate) async fn poll_publication_step(
    client: &crate::github::Client,
    cfg: &crate::infra::config::Config,
    review_store: &ReviewStore,
    cancellation: CancellationToken,
) -> CaduceusResult<PublicationStats> {
    let ctx = resolve_lane_context(cfg, cancellation);
    poll_publication_with_ctx(client, cfg, review_store, &ctx, false).await
}

/// Test seam: same loop as [`poll_publication_step`] against an
/// explicit config (mirrors `poll_review_step` seam). Errors are
/// counted, never propagated, so one bad entry cannot fail a test's
/// surrounding assertions. Threads a gates-on test lane context
/// (fork posture still polled per row).
#[cfg(feature = "test-seams")]
pub async fn poll_publication_step_for_tests(
    client: &crate::github::Client,
    cfg: &crate::infra::config::Config,
    review_store: &ReviewStore,
) -> CaduceusResult<PublicationStats> {
    let ctx = LaneContext::enabled_for_tests();
    poll_publication_with_ctx(client, cfg, review_store, &ctx, true).await
}
