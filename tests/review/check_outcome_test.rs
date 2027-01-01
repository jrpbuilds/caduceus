//! Check-outcome derivation pins:
//! pure-function mapping from persisted blobs to check outcomes.
//! Summary fixture literals mirror the daemon-generated segments
//! in `engine::synth::summary_coverage` verbatim (verified at
//! build base): the partial segment and the scope-zero coverage
//! line. Warnings and suggestions derive distinct outcomes.

use caduceus::review::check_outcome::derive_check_outcome;
use caduceus::review::{
    Category, CoverageMeta, Evidence, ExecutionStatus, Finding, Review, RunMeta, Severity,
    TokenUsage, Verdict, REVIEW_SCHEMA_VERSION_V1,
};

const CLEAN_SUMMARY: &str = "looks fine\n\n**Coverage:** 3 of 3 files examined (3 paths read) · **Lane stops:** none · **Verdict scope:** clean over the examined set";
const PARTIAL_SUMMARY: &str = "mostly fine\n\n**Coverage:** 2 of 3 files examined (2 paths read) · **Lane stops:** none · **Verdict scope:** partial (unexamined files remain)";
const SCOPE_ZERO_SUMMARY: &str = "nothing to review\n\n**Coverage:** 0 of 0 files examined (0 paths read) · **Lane stops:** finder no finder lane ran · **Verdict scope:** partial (no finder lane ran)";

fn meta() -> RunMeta {
    RunMeta {
        engine_version: "caduceus-engine-1".to_string(),
        finder_model: Some("test-model".to_string()),
        verifier_model: None,
        synth_model: None,
        usage: Some(TokenUsage {
            prompt_tokens: Some(100),
            completion_tokens: Some(50),
            total_tokens: Some(150),
            input_uncached: None,
            cache_read: None,
            cache_write: None,
            output_visible: None,
            reasoning: None,
            reported_charged_micro_usd: None,
            upstream_micro_usd: None,
            is_byok: None,
            legs_complete: false,
            ..Default::default()
        }),
        tool_calls: 3,
        started_at: None,
        finished_at: None,
        migrated_from_schema_version: None,
        rubric_version: None,
        gate_ran: true,
        lane_failures: Vec::new(),
        degraded_reason: None,
        usage_calls_total: 0,
        usage_prompt_n: 0,
        usage_completion_n: 0,
        usage_total_n: 0,
        usd_ceiling_micro: 0,
        usd_pooled_micro: 0,
        usd_upstream_micro: 0,
        usd_computed_micro: 0,
        usd_estimated_micro: 0,
        usd_unavailable_n: 0,
        billed_equiv_tokens: None,
        billed_equiv_incomplete_n: 0,
        counted_face_tokens: None,
        weighted_charged_tokens: None,
        cached_read_tokens: 0,
        cached_read_incomplete_n: 0,
        leg_weight_stage: String::new(),
        finder_usage: None,
        verifier_usage: None,
        synth_usage: None,
        finder_usd_micro: None,
        verifier_usd_micro: None,
        synth_usd_micro: None,
        finder_tool_calls: None,
        verifier_tool_calls: None,
        synth_tool_calls: None,
        gate_mode: None,
        coverage: None,
    }
}

fn finding(severity: Severity) -> Finding {
    Finding {
        id: "f_0123456789abcdef0123456789abcdef".to_string(),
        severity,
        category: Category::Security,
        confidence: 90,
        title: "a finding".to_string(),
        body: "body text".to_string(),
        path: Some("src/main.rs".to_string()),
        line: Some(12),
        line_end: Some(12),
        symbol: None,
        evidence: vec![Evidence {
            path: "src/main.rs".to_string(),
            line_start: 12,
            line_end: 12,
            snippet: "let x = 1;".to_string(),
        }],
        repro: None,
        remediation: Some("use env".to_string()),
        source_finder: "core".to_string(),
        verifier: None,
        legacy: false,
        finder_confidence: Some(90),
        proposed_severity: None,
        gate: None,
    }
}

fn review(summary: &str, findings: Vec<Finding>) -> Review {
    Review {
        verdict: Verdict::Pass,
        summary: summary.to_string(),
        findings,
    }
}

use caduceus::review::CheckOutcome;

#[test]
fn w_c26_fail_beats_degraded_partial_and_provisional() {
    let mut m = meta();
    m.gate_ran = false; // provisional
    m.degraded_reason = Some("lane x failed".to_string());
    let r = review(PARTIAL_SUMMARY, vec![finding(Severity::Blocking)]);
    let (outcome, has_fail) = derive_check_outcome(ExecutionStatus::Success, Some(&r), &m);
    assert_eq!(outcome, CheckOutcome::Fail { blocking: 1 });
    assert!(has_fail);
}

#[test]
fn w_c27_pass_clean_zero_findings() {
    let r = review(CLEAN_SUMMARY, vec![]);
    let (outcome, has_fail) = derive_check_outcome(ExecutionStatus::Success, Some(&r), &meta());
    assert_eq!(outcome, CheckOutcome::PassClean { findings: 0 });
    assert!(!has_fail);
}

#[test]
fn w_c28_suggestions_only_are_pass_suggestions() {
    let r = review(
        CLEAN_SUMMARY,
        vec![finding(Severity::Suggestion), finding(Severity::Suggestion)],
    );
    let (outcome, has_fail) = derive_check_outcome(ExecutionStatus::Success, Some(&r), &meta());
    assert_eq!(outcome, CheckOutcome::PassSuggestions { suggestions: 2 });
    assert!(!has_fail);

    let single = review(CLEAN_SUMMARY, vec![finding(Severity::Suggestion)]);
    let (outcome, has_fail) =
        derive_check_outcome(ExecutionStatus::Success, Some(&single), &meta());
    assert_eq!(outcome, CheckOutcome::PassSuggestions { suggestions: 1 });
    assert!(!has_fail);
}

#[test]
fn w_c29_mixed_warning_and_suggestions_are_pass_warnings() {
    let r = review(
        CLEAN_SUMMARY,
        vec![
            finding(Severity::Warning),
            finding(Severity::Suggestion),
            finding(Severity::Suggestion),
        ],
    );
    let (outcome, has_fail) = derive_check_outcome(ExecutionStatus::Success, Some(&r), &meta());
    assert_eq!(outcome, CheckOutcome::PassWarnings { findings: 3 });
    assert!(!has_fail);

    let warnings_only = review(
        CLEAN_SUMMARY,
        vec![finding(Severity::Warning), finding(Severity::Warning)],
    );
    let (outcome, has_fail) =
        derive_check_outcome(ExecutionStatus::Success, Some(&warnings_only), &meta());
    assert_eq!(outcome, CheckOutcome::PassWarnings { findings: 2 });
    assert!(!has_fail);
}

#[test]
fn w_c30_degraded_pass() {
    let mut m = meta();
    m.degraded_reason = Some("lane x failed".to_string());
    let r = review(CLEAN_SUMMARY, vec![]);
    let (outcome, has_fail) = derive_check_outcome(ExecutionStatus::Success, Some(&r), &m);
    assert_eq!(
        outcome,
        CheckOutcome::Degraded {
            verdict_word: "pass".to_string(),
            findings: 0,
        }
    );
    assert!(!has_fail);
}

#[test]
fn w_c30b_degraded_usd_coverage_note_only_counts() {
    // USD-note-only degraded_reason is Degraded
    // (sticky-consistent; no string matching at finalize).
    let mut m = meta();
    m.degraded_reason =
        Some("usd coverage incomplete: 1 response(s) without usage; spend is unknown".to_string());
    let r = review(CLEAN_SUMMARY, vec![]);
    let (outcome, _) = derive_check_outcome(ExecutionStatus::Success, Some(&r), &m);
    assert_eq!(
        outcome,
        CheckOutcome::Degraded {
            verdict_word: "pass".to_string(),
            findings: 0,
        }
    );
}

#[test]
fn w_c31_partial_segment_is_partial() {
    let r = review(PARTIAL_SUMMARY, vec![]);
    let (outcome, has_fail) = derive_check_outcome(ExecutionStatus::Success, Some(&r), &meta());
    assert_eq!(
        outcome,
        CheckOutcome::Partial {
            verdict_word: "pass".to_string(),
            findings: 0
        }
    );
    assert!(!has_fail);
}

#[test]
fn w_c32_provisional_only_folds_to_partial() {
    // Gate never ran, clean segment, scope > 0,
    // no degraded -> Partial (never a Provisional/in_progress
    // outcome at finalize).
    let mut m = meta();
    m.gate_ran = false;
    let r = review(CLEAN_SUMMARY, vec![]);
    let (outcome, _) = derive_check_outcome(ExecutionStatus::Success, Some(&r), &m);
    assert_eq!(
        outcome,
        CheckOutcome::Partial {
            verdict_word: "pass".to_string(),
            findings: 0
        }
    );
}

#[test]
fn w_c33_skipped_beats_partial_but_not_degraded() {
    let r = review(SCOPE_ZERO_SUMMARY, vec![]);
    let (outcome, _) = derive_check_outcome(ExecutionStatus::Success, Some(&r), &meta());
    assert_eq!(outcome, CheckOutcome::Skipped);

    let mut m = meta();
    m.degraded_reason = Some("lane x failed".to_string());
    let (outcome, _) = derive_check_outcome(ExecutionStatus::Success, Some(&r), &m);
    assert_eq!(
        outcome,
        CheckOutcome::Degraded {
            verdict_word: "pass".to_string(),
            findings: 0,
        },
        "degraded + scope-zero -> Degraded (precedence step 3)"
    );
}

#[test]
fn w_c34_execution_error_both_shapes() {
    let m = meta();
    let (outcome, has_fail) = derive_check_outcome(ExecutionStatus::Success, None, &m);
    assert_eq!(outcome, CheckOutcome::ExecutionError);
    assert!(!has_fail);

    let r = review(CLEAN_SUMMARY, vec![]);
    let (outcome, _) = derive_check_outcome(ExecutionStatus::Failure, Some(&r), &m);
    assert_eq!(outcome, CheckOutcome::ExecutionError);
}

#[test]
fn w_c35_migrated_v1_row_never_guesses_partial_or_skipped() {
    let mut m = meta();
    m.migrated_from_schema_version = Some(REVIEW_SCHEMA_VERSION_V1);
    m.gate_ran = false; // provisional-exempt for migrated rows
    let r = Review {
        verdict: Verdict::Pass,
        summary: "legacy summary without daemon segments".to_string(),
        findings: vec![],
    };
    let (outcome, _) = derive_check_outcome(ExecutionStatus::Success, Some(&r), &m);
    assert_eq!(outcome, CheckOutcome::PassClean { findings: 0 });
}

#[test]
fn w_c36_stored_verdict_is_distrusted() {
    // Stored verdict says Pass; one blocking finding (fn-level
    // bypass of the blob validator) must still derive Fail.
    let r = review(CLEAN_SUMMARY, vec![finding(Severity::Blocking)]);
    assert_eq!(r.verdict, Verdict::Pass);
    let (outcome, has_fail) = derive_check_outcome(ExecutionStatus::Success, Some(&r), &meta());
    assert_eq!(outcome, CheckOutcome::Fail { blocking: 1 });
    assert!(has_fail);
}

#[test]
fn w_c37_zero_findings_degraded_is_degraded_not_pass_clean() {
    let mut m = meta();
    m.degraded_reason = Some("zero-ok fallthrough".to_string());
    let r = review(CLEAN_SUMMARY, vec![]);
    let (outcome, _) = derive_check_outcome(ExecutionStatus::Success, Some(&r), &m);
    assert_eq!(
        outcome,
        CheckOutcome::Degraded {
            verdict_word: "pass".to_string(),
            findings: 0,
        }
    );
}

fn coverage_meta(reviewable: usize, partial_reason: Option<&str>) -> CoverageMeta {
    CoverageMeta {
        reviewable,
        diffs_seen: reviewable.saturating_sub(usize::from(partial_reason.is_some())),
        unseen: usize::from(partial_reason.is_some()),
        deep_read_reviewable: 0,
        examined_paths: 0,
        partial_reason: partial_reason.map(str::to_string),
        unseen_paths: Vec::new(),
    }
}

#[test]
fn structured_coverage_prefers_partial_reason_over_clean_summary() {
    let mut m = meta();
    m.coverage = Some(coverage_meta(3, Some("unexamined files remain")));
    let r = review(CLEAN_SUMMARY, vec![]);
    let (outcome, _) = derive_check_outcome(ExecutionStatus::Success, Some(&r), &m);
    assert_eq!(
        outcome,
        CheckOutcome::Partial {
            verdict_word: "pass".to_string(),
            findings: 0
        }
    );
}

#[test]
fn structured_coverage_clean_ignores_legacy_partial_literal() {
    let mut m = meta();
    m.coverage = Some(coverage_meta(3, None));
    let r = review(PARTIAL_SUMMARY, vec![]);
    let (outcome, _) = derive_check_outcome(ExecutionStatus::Success, Some(&r), &m);
    assert_eq!(outcome, CheckOutcome::PassClean { findings: 0 });
}

#[test]
fn structured_scope_zero_is_skipped() {
    let mut m = meta();
    m.coverage = Some(coverage_meta(0, Some("no finder lane ran")));
    let r = review(CLEAN_SUMMARY, vec![]);
    let (outcome, _) = derive_check_outcome(ExecutionStatus::Success, Some(&r), &m);
    assert_eq!(outcome, CheckOutcome::Skipped);
}

#[test]
fn new_scope_zero_literal_stays_skipped_without_structured_coverage() {
    let r = review(
        "nothing to review\n\n**Coverage:** 0 of 0 diffs reviewed (0 changed files read via tools, 0 paths read) · **Lane stops:** finder no finder lane ran · **Verdict scope:** partial (no finder lane ran)",
        vec![],
    );
    let (outcome, _) = derive_check_outcome(ExecutionStatus::Success, Some(&r), &meta());
    assert_eq!(outcome, CheckOutcome::Skipped);
}

#[test]
fn degraded_carries_non_blocking_finding_counts() {
    let mut m = meta();
    m.degraded_reason = Some("lane x failed".to_string());
    let one = review(CLEAN_SUMMARY, vec![finding(Severity::Warning)]);
    let (outcome, _) = derive_check_outcome(ExecutionStatus::Success, Some(&one), &m);
    assert_eq!(
        outcome,
        CheckOutcome::Degraded {
            verdict_word: "pass".to_string(),
            findings: 1,
        }
    );

    let two = review(
        CLEAN_SUMMARY,
        vec![finding(Severity::Warning), finding(Severity::Suggestion)],
    );
    let (outcome, _) = derive_check_outcome(ExecutionStatus::Success, Some(&two), &m);
    assert_eq!(
        outcome,
        CheckOutcome::Degraded {
            verdict_word: "pass".to_string(),
            findings: 2,
        }
    );
}

#[test]
fn new_scope_zero_skipped_wording_stays_skipped() {
    let r = review(
        "nothing to review\n\n**Coverage:** 0 of 0 diffs reviewed (0 changed files read via tools, 0 paths read) · **Lane stops:** finder no finder lane ran · **Verdict scope:** skipped (no reviewable files)",
        vec![],
    );
    let (outcome, _) = derive_check_outcome(ExecutionStatus::Success, Some(&r), &meta());
    assert_eq!(outcome, CheckOutcome::Skipped);
}

#[test]
fn historical_partial_and_truncated_summaries_stay_tick_stable() {
    let partial = review(PARTIAL_SUMMARY, vec![]);
    let (outcome, _) = derive_check_outcome(ExecutionStatus::Success, Some(&partial), &meta());
    assert_eq!(
        outcome,
        CheckOutcome::Partial {
            verdict_word: "pass".to_string(),
            findings: 0
        }
    );

    let truncated = review("mostly fine without the daemon footer", vec![]);
    let (outcome, _) = derive_check_outcome(ExecutionStatus::Success, Some(&truncated), &meta());
    assert_eq!(outcome, CheckOutcome::PassClean { findings: 0 });
}
