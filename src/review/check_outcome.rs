//! G-4 outcome derivation (Phase 4 PR-A1c): pure mapping from a
//! persisted review blob to the A1a [`CheckOutcome`] the lane
//! completes with. Tick-stable by construction — the same blob
//! always derives the same outcome, title inputs, and `has_fail`,
//! so scan retries re-derive byte-identical completions.
//!
//! Precedence (top-down, first match wins; spec §Check lifecycle
//! as amended by the A1c design §6):
//! ExecutionError > Fail > Degraded > Skipped > Partial >
//! PassWarnings > PassClean. `has_fail` is always recomputed from
//! severities — the stored verdict word is never trusted for it.

use super::{
    CheckOutcome, ExecutionStatus, FindingV3, Review, ReviewV3, RunMetaV3, Severity, Verdict,
};

/// Daemon-generated summary segment marking a partial verdict
/// scope. Exact literal from `engine::synth::summary_coverage`;
/// if the synth wording ever changes, this constant changes in
/// the same commit (the derivation pins tie to generator output).
pub(crate) const PARTIAL_SEGMENT: &str = "**Verdict scope:** partial (";

/// Daemon-generated summary segment for a zero-size reviewable
/// set (exact literal from `engine::synth::summary_coverage`:
/// `0 of 0` with the plural count word). Checked before Partial
/// because scope-zero rows typically also carry a partial segment.
pub(crate) const SCOPE_ZERO_SEGMENT: &str = "**Coverage:** 0 of 0 files examined";

fn verdict_word(verdict: Verdict) -> String {
    match verdict {
        Verdict::Pass => "pass".to_string(),
        Verdict::Fail => "fail".to_string(),
    }
}

/// Severity counts over one finding set: `(blocking, warning,
/// suggestion)`. G-4a (adopted): the warning count is every
/// persisted non-blocking finding (Warning + Suggestion), so a
/// `PassClean` title of "0 findings" is always truthful.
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
    review: Option<&ReviewV3>,
    meta: &RunMetaV3,
) -> (CheckOutcome, bool) {
    let Some(review) = review else {
        return (CheckOutcome::ExecutionError, false);
    };
    let (blocking, warning, suggestion) =
        severity_counts(review.findings.iter().map(|f| f.severity));
    let warning_count = warning + suggestion;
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
    //    USD-coverage-note-only subcase (G-4c adopted: sticky
    //    already surfaces every degraded_reason as Incomplete).
    if meta.degraded_reason.is_some() {
        return (
            CheckOutcome::Degraded {
                verdict_word: verdict_word(review.verdict),
            },
            false,
        );
    }
    // 4. Skipped — scope-zero segment (before Partial: scope-zero
    //    rows typically also carry a partial segment).
    if review.summary.contains(SCOPE_ZERO_SEGMENT) {
        return (CheckOutcome::Skipped, false);
    }
    // 5. Partial — CAD-94 partial segment, folded with the
    //    provisional derivation (G-4b adopted: a provisional row
    //    at finalize is a finished run whose verifier never ran;
    //    Partial is its honest terminal label, never in_progress).
    if review.summary.contains(PARTIAL_SEGMENT) || super::is_provisional(meta, &review.findings) {
        return (
            CheckOutcome::Partial {
                verdict_word: verdict_word(review.verdict),
                findings: warning_count,
            },
            false,
        );
    }
    // 6. PassWarnings.
    if warning_count > 0 {
        return (
            CheckOutcome::PassWarnings {
                findings: warning_count,
            },
            false,
        );
    }
    // 7. PassClean.
    (CheckOutcome::PassClean { findings: 0 }, false)
}

/// Derive the check outcome for a migrated/v1-arm execution:
/// severities only (no meta, no daemon coverage segments), so
/// Fail / PassWarnings / PassClean are the reachable outcomes.
pub fn derive_check_outcome_v1(review: &Review) -> (CheckOutcome, bool) {
    let (blocking, warning, suggestion) =
        severity_counts(review.findings.iter().map(|f| f.severity));
    let warning_count = warning + suggestion;
    if blocking > 0 {
        return (CheckOutcome::Fail { blocking }, true);
    }
    if warning_count > 0 {
        return (
            CheckOutcome::PassWarnings {
                findings: warning_count,
            },
            false,
        );
    }
    (CheckOutcome::PassClean { findings: 0 }, false)
}

/// Severity-ordered finding slices for summary rendering
/// (blocking, then warning, then suggestion; stable within a
/// severity — mirrors the sticky renderer's ordering rule).
pub fn findings_in_severity_order_v3(findings: &[FindingV3]) -> Vec<&FindingV3> {
    let mut ordered: Vec<&FindingV3> = findings.iter().collect();
    ordered.sort_by_key(|finding| match finding.severity {
        Severity::Blocking => 0u8,
        Severity::Warning => 1,
        Severity::Suggestion => 2,
    });
    ordered
}
