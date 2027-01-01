//! Outcome derivation: pure mapping from a
//! persisted review blob to the [`CheckOutcome`] the lane
//! completes with. Tick-stable by construction — the same blob
//! always derives the same outcome, title inputs, and `has_fail`,
//! so scan retries re-derive byte-identical completions.
//!
//! Precedence (top-down, first match wins):
//! ExecutionError > Fail > Degraded > Skipped > Partial >
//! PassWarnings > PassSuggestions > PassClean. `has_fail` is
//! always recomputed from severities — the stored verdict word is
//! never trusted for it.

use super::{CheckOutcome, ExecutionStatus, Finding, Review, RunMeta, Severity, Verdict};

/// Daemon-generated summary segment marking a partial verdict
/// scope. Exact literal from `engine::synth::summary_coverage`;
/// if the synth wording ever changes, this constant changes in
/// the same commit (the derivation pins tie to generator output).
pub(crate) const PARTIAL_SEGMENT: &str = "**Verdict scope:** partial (";

/// Daemon-generated summary segment for a zero-size reviewable
/// set (legacy literal from historical `summary_coverage`).
/// Checked before Partial because scope-zero rows typically also
/// carry a partial segment.
pub(crate) const SCOPE_ZERO_SEGMENT: &str = "**Coverage:** 0 of 0 files examined";

/// Current scope-zero literal from `engine::synth::summary_coverage`.
/// Historical rows keep [`SCOPE_ZERO_SEGMENT`]; both stay tick-stable.
pub(crate) const SCOPE_ZERO_DIFFS_SEGMENT: &str = "**Coverage:** 0 of 0 diffs reviewed";

fn verdict_word(verdict: Verdict) -> String {
    match verdict {
        Verdict::Pass => "pass".to_string(),
        Verdict::Fail => "fail".to_string(),
    }
}

/// Severity counts over one finding set: `(blocking, warning,
/// suggestion)`.
fn severity_counts(severities: impl Iterator<Item = Severity>) -> (usize, usize, usize) {
    let (mut blocking, mut warning, mut suggestion) = (0usize, 0usize, 0usize);
    for severity in severities {
        match severity {
            Severity::Blocking => blocking += 1,
            Severity::Warning => warning += 1,
            Severity::Suggestion => suggestion += 1,
        }
    }
    (blocking, warning, suggestion)
}

/// Derive the check outcome for a v3 execution. `has_fail` is
/// `blocking > 0`, recomputed regardless of the stored verdict.
pub fn derive_check_outcome(
    status: ExecutionStatus,
    review: Option<&Review>,
    meta: &RunMeta,
) -> (CheckOutcome, bool) {
    let Some(review) = review else {
        return (CheckOutcome::ExecutionError, false);
    };
    let (blocking, warning, suggestion) =
        severity_counts(review.findings.iter().map(|f| f.severity));
    let non_blocking = warning + suggestion;
    let has_fail = blocking > 0;

    // 1. ExecutionError — a failed execution never completes as a
    //    verdict, even if a review payload somehow persisted.
    if status == ExecutionStatus::Failure {
        return (CheckOutcome::ExecutionError, has_fail);
    }
    // 2. Fail — beats Degraded/Partial/Provisional (hard rule).
    if has_fail {
        return (CheckOutcome::Fail { blocking }, true);
    }
    // 3. Degraded — any persisted degraded reason, including the
    //    USD-coverage-note-only subcase (sticky already surfaces
    //    every degraded_reason as Incomplete).
    if meta.degraded_reason.is_some() {
        return (
            CheckOutcome::Degraded {
                verdict_word: verdict_word(review.verdict),
                findings: non_blocking,
            },
            false,
        );
    }
    // 4. Skipped — structured coverage when present, else the
    //    scope-zero literals (legacy and current). Before Partial:
    //    scope-zero rows typically also carry a partial segment.
    if scope_zero(review, meta) {
        return (CheckOutcome::Skipped, false);
    }
    // 5. Partial — structured partial_reason when present, else
    //    the partial segment, folded with the provisional
    //    derivation (a provisional row at finalize is a finished
    //    run whose verifier never ran; Partial is its honest
    //    terminal label, never in_progress).
    if is_partial_scope(review, meta) {
        return (
            CheckOutcome::Partial {
                verdict_word: verdict_word(review.verdict),
                findings: non_blocking,
            },
            false,
        );
    }
    if warning > 0 {
        return (
            CheckOutcome::PassWarnings {
                findings: non_blocking,
            },
            false,
        );
    }
    if suggestion > 0 {
        return (
            CheckOutcome::PassSuggestions {
                suggestions: suggestion,
            },
            false,
        );
    }
    (CheckOutcome::PassClean { findings: 0 }, false)
}

/// Scope-zero: structured `reviewable == 0` when coverage is
/// stamped, else the historical and current Coverage literals.
pub(crate) fn scope_zero(review: &Review, meta: &RunMeta) -> bool {
    if let Some(coverage) = &meta.coverage {
        return coverage.reviewable == 0;
    }
    review.summary.contains(SCOPE_ZERO_SEGMENT) || review.summary.contains(SCOPE_ZERO_DIFFS_SEGMENT)
}

/// Genuine partial coverage from structured `partial_reason` or
/// the legacy summary segment. Provisional-only rows stay out so
/// the sticky heading can keep the provisional suffix.
pub(crate) fn genuine_partial_scope(review: &Review, meta: &RunMeta) -> bool {
    if scope_zero(review, meta) {
        return false;
    }
    if let Some(coverage) = &meta.coverage {
        return coverage.partial_reason.is_some();
    }
    review.summary.contains(PARTIAL_SEGMENT)
}

fn is_partial_scope(review: &Review, meta: &RunMeta) -> bool {
    if super::is_provisional(meta, &review.findings) {
        return true;
    }
    genuine_partial_scope(review, meta)
}

/// Severity-ordered finding slices for summary rendering
/// (blocking, then warning, then suggestion; stable within a
/// severity — mirrors the sticky renderer's ordering rule).
pub fn findings_in_severity_order(findings: &[Finding]) -> Vec<&Finding> {
    let mut ordered: Vec<&Finding> = findings.iter().collect();
    ordered.sort_by_key(|finding| match finding.severity {
        Severity::Blocking => 0u8,
        Severity::Warning => 1,
        Severity::Suggestion => 2,
    });
    ordered
}
