use chrono::{DateTime, Utc};

use crate::daemon::orchestration::FailureClass;
use crate::github::RateLimitInfo;
use crate::infra::config::Config;
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::state::meta::{CadenceGate, MetaStore, TickOutcome};

/// Which quiet-skip route a review error takes (
/// fourth route). These conditions are NOT NeedsAttention and do NOT
/// burn the retry budget: they are self-resolving (the successor SHA
/// is admitted by the next poll) or permanently moot (the PR is
/// gone). The match lives in ONE place — the review router consults it before the three-route fan-out.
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

/// Decide the persisted tick outcome from the folded worker outcome
/// and any step-level error. `RateLimited` keeps its cadence-gate
/// meaning; a folded `Failed`/`Cancelled`/`Processed` survives so a
/// one-shot tick whose only review failed records `Failed` (exit 1)
/// instead of `IdleEmpty` (exit 0). A non-rate-limit `last_error`
/// alone (PR-step or admission requeue) does not fabricate a
/// `Failed` outcome — worker failures reach here folded already.
pub(crate) fn outcome_for_fold(
    folded: TickOutcome,
    last_error: Option<&CaduceusError>,
) -> TickOutcome {
    if folded == TickOutcome::RateLimited
        || last_error
            .is_some_and(|err| matches!(err.source_error(), CaduceusError::RateLimited { .. }))
    {
        return TickOutcome::RateLimited;
    }
    match folded {
        TickOutcome::Failed | TickOutcome::Cancelled | TickOutcome::Processed => folded,
        _ => TickOutcome::IdleEmpty,
    }
}

pub(crate) fn outcome_for_class(class: FailureClass) -> TickOutcome {
    match class {
        FailureClass::RateLimit { .. } => TickOutcome::RateLimited,
        FailureClass::Cancellation => TickOutcome::Cancelled,
        _ => TickOutcome::Failed,
    }
}

pub(crate) fn extract_http_status(err: &CaduceusError) -> Option<u16> {
    match err {
        CaduceusError::GitHubApi { status, .. } => Some(*status),
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)] // tick finish + success-path rate-limit observation
pub(crate) fn finish_tick_outcome(
    gate: &CadenceGate,
    _meta: &MetaStore,
    now: DateTime<Utc>,
    outcome: TickOutcome,
    http_status: Option<u16>,
    poll_interval_seconds: u64,
    last_error: Option<&CaduceusError>,
    success_observation: Option<&RateLimitInfo>,
) -> CaduceusResult<()> {
    let _ = _meta;
    // The rate-limit observation is the input to the next tick's
    // `CadenceGate::precheck` and must be persisted *before* the tick
    // returns. The PR step folds its step-level rate limit into
    // exactly this `last_error` slot, so extract the observation here
    // exactly as `finish_tick_failure` does — the behavior change is
    // strictly "observation now persisted instead of dropped".
    // Successful 200s that report remaining:0 also feed the gate.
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
        _ => success_observation
            .filter(|info| info.remaining == 0)
            .cloned(),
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

/// Test seam: mirrors `finish_tick_outcome` exactly so
/// integration tests can assert the rate-limit observation is
/// persisted from `last_error`.
#[cfg(feature = "test-seams")]
pub fn finish_tick_outcome_for_tests(
    gate: &CadenceGate,
    meta: &MetaStore,
    now: DateTime<Utc>,
    outcome: TickOutcome,
    http_status: Option<u16>,
    poll_interval_seconds: u64,
    last_error: Option<&CaduceusError>,
) -> CaduceusResult<()> {
    finish_tick_outcome_with_observation_for_tests(
        gate,
        meta,
        now,
        outcome,
        http_status,
        poll_interval_seconds,
        last_error,
        None,
    )
}

/// Test seam that also feeds a success-path rate-limit observation
/// into [`finish_tick_outcome`].
#[cfg(feature = "test-seams")]
#[allow(clippy::too_many_arguments)]
pub fn finish_tick_outcome_with_observation_for_tests(
    gate: &CadenceGate,
    meta: &MetaStore,
    now: DateTime<Utc>,
    outcome: TickOutcome,
    http_status: Option<u16>,
    poll_interval_seconds: u64,
    last_error: Option<&CaduceusError>,
    success_observation: Option<&RateLimitInfo>,
) -> CaduceusResult<()> {
    finish_tick_outcome(
        gate,
        meta,
        now,
        outcome,
        http_status,
        poll_interval_seconds,
        last_error,
        success_observation,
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

pub fn exit_code_for(outcome: &TickOutcome) -> u8 {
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
/// runtime. Identical to [`exit_code_for`].
#[cfg(feature = "test-seams")]
pub fn exit_code_for_tests(outcome: &TickOutcome) -> u8 {
    exit_code_for(outcome)
}

/// Test seam: re-export the failure-class→outcome mapping so
/// integration tests can assert the mapping without owning a
/// runtime. Identical to the private [`outcome_for_class`].
#[cfg(feature = "test-seams")]
pub fn outcome_for_class_for_tests(class: FailureClass) -> TickOutcome {
    outcome_for_class(class)
}

#[cfg(feature = "test-seams")]
pub fn outcome_for_fold_for_tests(
    folded: TickOutcome,
    last_error: Option<&CaduceusError>,
) -> TickOutcome {
    outcome_for_fold(folded, last_error)
}

/// Test seam: re-export the HTTP-status extraction so integration
/// tests can assert the mapping without owning a runtime.
/// Identical to the private [`extract_http_status`].
#[cfg(feature = "test-seams")]
pub fn extract_http_status_for_tests(err: &CaduceusError) -> Option<u16> {
    extract_http_status(err)
}
