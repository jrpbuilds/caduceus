use std::path::Path;

use chrono::{DateTime, Utc};
use tracing::{info, warn};

use crate::daemon::orchestration::{ActiveRunGuard, FailureClass};
use crate::github::RateLimitInfo;
use crate::infra::config::Config;
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::state::meta::{CadenceGate, MetaStore, TickOutcome};
use crate::state::queue::{Phase, StateStore};

/// Terminal disposition for in-flight issue entries (Phase 6 P6-2,
/// #956). The ticket path is deleted, so every non-terminal queue
/// entry (queued, claimed by a dead incarnation, dry-run previewed,
/// or parked awaiting review) is skipped with an operator-visible
/// reason recorded as `last_error`. AwaitingReview entries' PRs are
/// left untouched on GitHub — the daemon no longer polls them, so an
/// operator merges or closes them manually. SQLite checkpoint rows
/// for transitioned runs are pruned best-effort (the awaiting-review
/// poller pruned them on its Done arm the same way). Idempotent:
/// terminal phases are untouched, so the sweep is a no-op once the
/// queue has drained.
pub(crate) fn dispose_inflight_issue_entries(store: &StateStore, state_dir: &Path) {
    let snap = match store.snapshot() {
        Ok(snap) => snap,
        Err(err) => {
            warn!(error = %err, "issue entry disposition sweep skipped; snapshot failed");
            return;
        }
    };
    let mut disposed: u32 = 0;
    for entry in snap.entries.values() {
        if matches!(
            entry.phase,
            Phase::Done | Phase::Failed | Phase::Skipped | Phase::NeedsAttention
        ) {
            continue;
        }
        let mut reason = "ticket work removed in 3.0 (Phase 6 P6-2): entry terminally skipped; no worker will run for this issue".to_string();
        if entry.phase == Phase::AwaitingReview {
            match entry.finalization.as_ref().and_then(|f| f.pr_number) {
                Some(pr_number) => reason.push_str(&format!(
                    "; its PR #{pr_number} was left untouched on GitHub for operator merge/close (daemon no longer polls it)"
                )),
                None => reason.push_str("; it was awaiting review of an untracked PR"),
            }
        }
        match store.skip_issue_entry_terminal(&entry.key, &reason) {
            Ok(true) => {
                disposed += 1;
                info!(
                    issue = %entry.key.display_key(),
                    phase = ?entry.phase,
                    "dispositioned in-flight issue entry to Skipped (P6-2)"
                );
                if let Some(fin) = entry.finalization.as_ref() {
                    match crate::state::checkpoints::delete_checkpoints_for_run_in(
                        state_dir,
                        &fin.run_id,
                    ) {
                        Ok(0) => {}
                        Ok(pruned) => info!(
                            pruned,
                            run_id = %fin.run_id,
                            "pruned terminal run checkpoints"
                        ),
                        Err(err) => warn!(
                            error = %err,
                            run_id = %fin.run_id,
                            "failed to prune terminal run checkpoints; continuing"
                        ),
                    }
                }
            }
            Ok(false) => {}
            Err(err) => warn!(
                error = %err,
                issue = %entry.key.display_key(),
                "failed to disposition in-flight issue entry; continuing"
            ),
        }
    }
    if disposed > 0 {
        info!(disposed, "in-flight issue entry disposition sweep complete");
    }
}

/// Extract a stable source tag and the embedded recovery command from
/// a terminal-class error. Returns `None` when the error cannot be
/// recognised as one of the three reserved refuse-to-operate tags.
fn terminal_error_details(err: &CaduceusError) -> Option<(&'static str, &str)> {
    match err {
        CaduceusError::Worktree {
            context: "discover-dirty-main",
            stderr,
        } => Some(("worktree/dirty_main", stderr.as_str())),
        CaduceusError::Worktree {
            context: "create-path-collision",
            stderr,
        } => Some(("worktree/path_collision", stderr.as_str())),
        CaduceusError::Queue {
            context: "claim-terminal-mismatch",
            stderr,
        } => Some(("queue/claim_mismatch", stderr.as_str())),
        _ => None,
    }
}

/// Which quiet-skip route a review error takes (
/// fourth route). These conditions are NOT NeedsAttention and do NOT
/// burn the retry budget: they are self-resolving (the successor SHA
/// is admitted by the next poll) or permanently moot (the PR is
/// gone). The match lives in ONE place — both the issue router and
/// the review router consult it before the three-route fan-out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum QuietSkipKind {
    /// Head SHA unavailable at mirror fetch (force-push + GC) —
    /// `review_skipped_head_sha_unavailable`.
    HeadShaUnavailable,
    /// PR 404 / closed-unmerged / merged between admission and
    /// claim — builder-chosen `review_skipped_pr_gone` event (does
    /// not name it; the reason distinguishes the cases).
    PrGone { reason: String },
}

/// Classify an error into the fourth route, or `None` when
/// the error is not a quiet-skip condition. Typed-variant match only
/// — never message text.
pub(crate) fn quiet_skip_kind(err: &CaduceusError) -> Option<QuietSkipKind> {
    match err {
        CaduceusError::NoPublish { source, .. } => quiet_skip_kind(source),
        CaduceusError::HeadShaUnavailable { .. } => Some(QuietSkipKind::HeadShaUnavailable),
        CaduceusError::ReviewGone { reason } => Some(QuietSkipKind::PrGone {
            reason: reason.clone(),
        }),
        _ => None,
    }
}

pub(crate) async fn handle_infra_or_retry(
    cfg: Config,
    guard: &mut ActiveRunGuard,
    err: &CaduceusError,
    class: FailureClass,
) -> CaduceusResult<TickOutcome> {
    // Fourth route: quiet skip BEFORE the three-route
    // fan-out. `HeadShaUnavailable` (force-push + GC) and `ReviewGone`
    // (PR 404 / closed-unmerged / merged) are self-resolving or moot
    // review conditions — the successor SHA is admitted by the next
    // poll. Not NeedsAttention; not retry-budget-consuming.
    if quiet_skip_kind(err).is_some() {
        let _ = guard.finish_skip(&err.to_string()).await;
        return Ok(TickOutcome::Processed);
    }
    if class.is_terminal() {
        let error_text = err.to_string();
        match terminal_error_details(err) {
            Some((source, recovery_hint)) => {
                guard
                    .finish_needs_attention(&error_text, source, recovery_hint)
                    .await?;
            }
            None => {
                guard
                    .finish_needs_attention(
                        &error_text,
                        "terminal/unknown",
                        crate::daemon::tick::TERMINAL_UNKNOWN_RECOVERY_HINT,
                    )
                    .await?;
            }
        }
        return Ok(TickOutcome::Failed);
    }
    if class.counts_against_retry_budget() {
        let new_phase = guard
            .finish_retry(&err.to_string(), cfg.max_retries_per_issue)
            .await?;
        return Ok(map_phase_to_outcome(new_phase));
    }
    let now = Utc::now();
    let not_before = now + chrono::Duration::seconds(cfg.retry_backoff_seconds as i64);
    let _ = guard
        .finish_infrastructure(&err.to_string(), not_before)
        .await;
    Ok(outcome_for_class(class))
}

/// Test seam for [`handle_infra_or_retry`]. The public surface stays
/// the orchestrator; this wrapper exists only to let integration tests
/// prove the Terminal/Infrastructure/Retry dispatch boundaries.
pub async fn handle_infra_or_retry_for_tests(
    cfg: Config,
    guard: &mut ActiveRunGuard,
    err: &CaduceusError,
    class: FailureClass,
) -> CaduceusResult<TickOutcome> {
    handle_infra_or_retry(cfg, guard, err, class).await
}

/// Test seam for [`dispose_inflight_issue_entries`]. Mirrors the
/// private function exactly so integration tests can drive the
/// disposition sweep directly without a full tick.
pub fn dispose_inflight_issue_entries_for_tests(store: &StateStore, state_dir: &Path) {
    dispose_inflight_issue_entries(store, state_dir)
}

pub(crate) fn outcome_for_class(class: FailureClass) -> TickOutcome {
    match class {
        FailureClass::RateLimit { .. } => TickOutcome::RateLimited,
        FailureClass::Cancellation => TickOutcome::Cancelled,
        _ => TickOutcome::Failed,
    }
}

pub(crate) fn map_phase_to_outcome(phase: Phase) -> TickOutcome {
    match phase {
        Phase::Queued
        | Phase::InProgress
        | Phase::Previewed
        | Phase::AwaitingReview
        | Phase::Done
        | Phase::Skipped => TickOutcome::Processed,
        Phase::Failed => TickOutcome::Failed,
        Phase::NeedsAttention => TickOutcome::Failed,
    }
}

pub(crate) fn extract_http_status(err: &CaduceusError) -> Option<u16> {
    match err {
        CaduceusError::GitHubApi { status, .. } => Some(*status),
        _ => None,
    }
}

pub(crate) fn finish_tick_outcome(
    gate: &CadenceGate,
    _meta: &MetaStore,
    now: DateTime<Utc>,
    outcome: TickOutcome,
    http_status: Option<u16>,
    poll_interval_seconds: u64,
    last_error: Option<&CaduceusError>,
) -> CaduceusResult<()> {
    let _ = _meta;
    // The rate-limit observation is the input to the next tick's
    // `CadenceGate::precheck` and must be persisted *before* the tick
    // returns (D14). The PR step folds its step-level rate
    // limit into exactly this `last_error` slot, so extract the
    // observation here exactly as `finish_tick_failure` does — the
    // behavior change is strictly "observation now persisted instead
    // of dropped".
    let rate_limit_info: Option<RateLimitInfo> = match last_error.map(CaduceusError::source_error) {
        Some(CaduceusError::RateLimited {
            reset_at,
            remaining,
            limit,
        }) => Some(RateLimitInfo {
            remaining: *remaining,
            limit: *limit,
            observed_at: now,
            reset_at_unix: now.timestamp().saturating_add(*reset_at as i64),
        }),
        _ => None,
    };
    gate.record_tick_finished(
        now,
        outcome,
        http_status,
        poll_interval_seconds,
        rate_limit_info.as_ref(),
        last_error.map(|e| format!("{e}")),
    )
}

/// Test seam (D14): mirrors `finish_tick_outcome` exactly so
/// integration tests can assert the rate-limit observation is
/// persisted from `last_error`.
pub fn finish_tick_outcome_for_tests(
    gate: &CadenceGate,
    meta: &MetaStore,
    now: DateTime<Utc>,
    outcome: TickOutcome,
    http_status: Option<u16>,
    poll_interval_seconds: u64,
    last_error: Option<&CaduceusError>,
) -> CaduceusResult<()> {
    finish_tick_outcome(
        gate,
        meta,
        now,
        outcome,
        http_status,
        poll_interval_seconds,
        last_error,
    )
}

pub(crate) fn finish_tick_failure(
    gate: &CadenceGate,
    now: DateTime<Utc>,
    cfg: &Config,
    meta: &MetaStore,
    class: FailureClass,
    last_error: Option<&CaduceusError>,
) -> CaduceusResult<()> {
    let _ = meta;
    let outcome = match class {
        FailureClass::RateLimit { .. } => TickOutcome::RateLimited,
        FailureClass::Cancellation => TickOutcome::Cancelled,
        _ => TickOutcome::Failed,
    };
    let _ = cfg;
    // The rate-limit observation is the input to the
    // next tick's `CadenceGate::precheck` and must be
    // persisted *before* the tick returns. The
    // orchestrator's `tick` body itself does not always
    // pass the rate-limit info to `record_tick_finished`;
    // we extract the observation from the last error here
    // when the failure class is `RateLimit` so the gate
    // can record it via `record_tick_finished`.
    let rate_limit_info: Option<RateLimitInfo> =
        match (class, last_error.map(CaduceusError::source_error)) {
            (
                FailureClass::RateLimit { .. },
                Some(CaduceusError::RateLimited {
                    reset_at,
                    remaining,
                    limit,
                }),
            ) => Some(RateLimitInfo {
                remaining: *remaining,
                limit: *limit,
                observed_at: now,
                reset_at_unix: now.timestamp().saturating_add(*reset_at as i64),
            }),
            _ => None,
        };
    gate.record_tick_finished(
        now,
        outcome,
        None,
        cfg.poll_interval_seconds,
        rate_limit_info.as_ref(),
        last_error.map(|e| format!("{e}")),
    )
}

pub(crate) fn dummy_rate_limit_info(
    obs: &crate::state::meta::RateLimitObservation,
) -> RateLimitInfo {
    RateLimitInfo {
        remaining: obs.remaining,
        limit: obs.limit,
        observed_at: obs.observed_at,
        reset_at_unix: obs.reset_at.timestamp(),
    }
}

pub(crate) fn exit_code_for(outcome: &TickOutcome) -> u8 {
    match outcome {
        TickOutcome::Processed => 0,
        TickOutcome::Idle304 | TickOutcome::IdleEmpty => 0,
        TickOutcome::SkippedConcurrent => 0,
        TickOutcome::SkippedCadence => 0,
        TickOutcome::RateLimited => 0,
        TickOutcome::Cancelled => 0,
        TickOutcome::Failed => 1,
    }
}

/// Test seam: re-export the exit-code mapping so integration
/// tests can assert the cron-tick contract without owning a
/// runtime. Identical to the private [`exit_code_for`].
pub fn exit_code_for_tests(outcome: &TickOutcome) -> u8 {
    exit_code_for(outcome)
}

/// Test seam: re-export the failure-class→outcome mapping so
/// integration tests can assert the mapping without owning a
/// runtime. Identical to the private [`outcome_for_class`].
pub fn outcome_for_class_for_tests(class: FailureClass) -> TickOutcome {
    outcome_for_class(class)
}

/// Test seam: re-export the phase→outcome mapping so integration
/// tests can assert the mapping without owning a runtime.
/// Identical to the private [`map_phase_to_outcome`].
pub fn map_phase_to_outcome_for_tests(phase: Phase) -> TickOutcome {
    map_phase_to_outcome(phase)
}

/// Test seam: re-export the HTTP-status extraction so integration
/// tests can assert the mapping without owning a runtime.
/// Identical to the private [`extract_http_status`].
pub fn extract_http_status_for_tests(err: &CaduceusError) -> Option<u16> {
    extract_http_status(err)
}
