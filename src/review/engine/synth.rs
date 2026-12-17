//! Template synthesis (Phase 1 §1.4/§1.5): the run summary and
//! [`RunMeta`] are daemon-assembled from counted facts. No model
//! call runs here — synthesis never fails and never invents tone.
//! The provisional (gate-off) label is mandatory until the
//! Phase 2 verifier gate lands (B7).

use super::prep::PrepBundle;
use crate::infra::error::CaduceusError;
use crate::review::packs::RUBRIC_VERSION;
use crate::review::{
    FindingV3, LaneFailureRecord, RunMetaV3, Severity, TokenUsage, MAX_DEGRADED_REASON_BYTES,
    MAX_LANE_FAILURES, MAX_LANE_FAILURE_CLASS_BYTES, MAX_LANE_FAILURE_LANE_BYTES,
    MAX_LANE_FAILURE_MESSAGE_BYTES, MAX_REVIEW_SUMMARY_BYTES,
};

/// Engine version stamped into every native v3 row's meta.
/// Provenance only — never a calibration-stratum input (R-8a).
pub const ENGINE_VERSION: &str = "caduceus-engine-3";

/// Per-field usage denominators (WA-1): one `complete()`
/// response is the unit. `calls_total` counts every response
/// element (including blind ones carrying no usage); each
/// `*_n` counts the subset whose response carried that field.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct UsageCounts {
    pub calls_total: u32,
    pub prompt_n: u32,
    pub completion_n: u32,
    pub total_n: u32,
}

/// Aggregate provider usage per M11: per-field sums over the
/// calls that reported the field; `None` iff no reporting call
/// reported any field (never fabricate zeroes into `Some`).
pub fn aggregate_usage(responses: &[Option<TokenUsage>]) -> Option<TokenUsage> {
    aggregate_usage_and_counts(responses).0
}

/// Single-pass aggregation (WA-1): the per-field sums and the
/// four denominator counts are computed in the same loop over
/// the response vec — counts are never re-derived from
/// aggregates. Invariant: `usage == None` implies all three
/// `*_n` are 0 (total may still be >0 on a blind gateway).
pub fn aggregate_usage_and_counts(
    responses: &[Option<TokenUsage>],
) -> (Option<TokenUsage>, UsageCounts) {
    let mut prompt: Option<u64> = None;
    let mut completion: Option<u64> = None;
    let mut total: Option<u64> = None;
    let mut counts = UsageCounts {
        calls_total: u32::try_from(responses.len()).unwrap_or(u32::MAX),
        ..UsageCounts::default()
    };
    for usage in responses.iter().flatten() {
        if let Some(v) = usage.prompt_tokens {
            prompt = Some(prompt.unwrap_or(0).saturating_add(v));
            counts.prompt_n = counts.prompt_n.saturating_add(1);
        }
        if let Some(v) = usage.completion_tokens {
            completion = Some(completion.unwrap_or(0).saturating_add(v));
            counts.completion_n = counts.completion_n.saturating_add(1);
        }
        if let Some(v) = usage.total_tokens {
            total = Some(total.unwrap_or(0).saturating_add(v));
            counts.total_n = counts.total_n.saturating_add(1);
        }
    }
    let usage = if prompt.is_none() && completion.is_none() && total.is_none() {
        None
    } else {
        Some(TokenUsage {
            prompt_tokens: prompt,
            completion_tokens: completion,
            total_tokens: total,
        })
    };
    (usage, counts)
}

/// Scrub composition for blob text fields (WA-5/D7-27):
/// name-scrub + registered secret value + the extended
/// credential-pattern/PEM-body/token redactor, then
/// char-boundary truncation. Prose-only name-scrub is
/// explicitly insufficient for persisted blob fields.
pub fn scrub_blob_field(text: &str, secret: Option<&str>) -> String {
    scrub_blob_field_capped(text, secret, MAX_DEGRADED_REASON_BYTES)
}

/// Same shared composition with a caller-chosen cap (the
/// verifier's R-G1 bounds); redaction always precedes
/// truncation so a credential straddling the cap cannot leak
/// a below-floor residue. One implementation serves every
/// blob field — no verifier-local copy.
pub fn scrub_blob_field_capped(text: &str, secret: Option<&str>, max: usize) -> String {
    let named = crate::infra::error::scrub(text);
    let valued = crate::llm::client::redact_secret_value(&named, secret);
    let patterned = super::static_analysis::redact_all_credential_patterns(&valued);
    truncate_bytes(&patterned, max)
}

/// Char-boundary-safe truncation to at most `max` bytes.
pub fn truncate_bytes(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

fn severity_counts(findings: &[FindingV3]) -> (usize, usize, usize) {
    let mut counts = (0usize, 0usize, 0usize);
    for f in findings {
        match f.severity {
            Severity::Blocking => counts.0 += 1,
            Severity::Warning => counts.1 += 1,
            Severity::Suggestion => counts.2 += 1,
        }
    }
    counts
}

/// Template summary for one engine run. `degraded` carries the
/// loop-exhaustion note (Phase 1.5) and renders the
/// "incomplete review" wording; `drops` is the drop-reason
/// histogram (reason → count) from candidate resolution.
pub fn build_summary(
    prep: &PrepBundle,
    findings: &[FindingV3],
    drops: &[(String, u64)],
    degraded: Option<&str>,
    provisional: bool,
    truncated_clusters: u32,
) -> String {
    let (blocking, warning, suggestion) = severity_counts(findings);
    let mut out = String::new();
    if let Some(note) = degraded {
        out.push_str(&format!("Incomplete review: {note}\n\n"));
    }
    if provisional {
        out.push_str(
            "Provisional: no verifier yet — findings are unverified (verifier gate off).\n\n",
        );
    }
    out.push_str(&format!(
        "{} blocking, {} warning(s), {} suggestion(s) across {} reviewed file(s); {} skipped.\n",
        blocking,
        warning,
        suggestion,
        prep.changed_files.len(),
        prep.skipped_files.len(),
    ));
    if !prep.skipped_files.is_empty() {
        out.push_str("\nSkipped files:\n");
        let manifest = prep.skip_manifest();
        let shown = truncate_bytes(&manifest, 2048);
        out.push_str(&shown);
        if shown.len() < manifest.len() {
            out.push_str("\n… (skip list truncated)");
        }
        out.push('\n');
    }
    if !drops.is_empty() {
        out.push_str("\nDropped candidates:\n");
        for (reason, count) in drops {
            out.push_str(&format!("- {reason}: {count}\n"));
        }
    }
    if truncated_clusters > 0 {
        out.push_str(&format!(
            "\n{truncated_clusters} deduped cluster(s) truncated at the dedupe cap.\n"
        ));
    }
    truncate_bytes(&out, MAX_REVIEW_SUMMARY_BYTES)
}

/// The wire class for one lane failure (O-5 trio): terminal
/// operator faults, infrastructure transport/provider faults,
/// and worker faults (everything else — decode failures,
/// `Other`, and any failure shape the trio does not name).
/// `Cancelled` is never mapped in production (reap Rule 1
/// exits before population); it falls into the worker arm
/// here so the match stays total. This is the single class
/// classification site: the wire `class` and the O-6
/// aggregate's `<class>` both render from
/// [`lane_failure_records`].
fn lane_failure_class(error: &CaduceusError) -> &'static str {
    match error {
        CaduceusError::Config(_) => "terminal",
        CaduceusError::Http(_) => "infrastructure",
        CaduceusError::LlmApi { status, .. } => {
            if *status == 0 || *status == 401 {
                "terminal"
            } else if *status == 429 || (500..600).contains(status) {
                "infrastructure"
            } else {
                "worker"
            }
        }
        _ => "worker",
    }
}

/// Map internal lane failures to wire records (the single
/// mapping fn): lane-ordered input, failures only, capped at
/// `MAX_LANE_FAILURES`. The message is scrubbed BEFORE the
/// 512B boundary-safe truncation (`truncate_bytes`): a
/// credential straddling the cap must not leave a below-floor
/// residue. Caps are the imported validator consts from
/// `review/mod.rs`, restated nowhere. Panic payloads are
/// never rebuilt into the message — it derives only from
/// `error.to_string()` through the scrub.
pub fn lane_failure_records(
    failures: &[(&str, &CaduceusError)],
    secret: Option<&str>,
) -> Vec<LaneFailureRecord> {
    failures
        .iter()
        .take(MAX_LANE_FAILURES)
        .map(|(lane, error)| LaneFailureRecord {
            lane: truncate_bytes(lane, MAX_LANE_FAILURE_LANE_BYTES),
            class: truncate_bytes(lane_failure_class(error), MAX_LANE_FAILURE_CLASS_BYTES),
            message: truncate_bytes(
                &scrub_blob_field(&error.to_string(), secret),
                MAX_LANE_FAILURE_MESSAGE_BYTES,
            ),
        })
        .collect()
}

/// Assemble native-run meta. `finder_model` is the model actually
/// called (response-reported when available, else requested);
/// `verifier_model` is the last completed verifier response's
/// reported model (DV-6 stage-entry stamps derive here:
/// `rubric_version` is stamped iff `gate_entered`, so the
/// stamp-without-flag shape is unrepresentable through this
/// seam). `lane_failures` is the already-mapped wire vec from
/// [`lane_failure_records`] (present even when empty).
/// `degraded_reason` must already be blob-scrubbed by the
/// caller (see [`scrub_blob_field`]).
#[allow(clippy::too_many_arguments)]
pub fn build_meta(
    finder_model: Option<String>,
    verifier_model: Option<String>,
    gate_entered: bool,
    usage: Option<TokenUsage>,
    counts: UsageCounts,
    degraded_reason: Option<String>,
    tool_calls: u32,
    started_at: Option<chrono::DateTime<chrono::Utc>>,
    finished_at: Option<chrono::DateTime<chrono::Utc>>,
    lane_failures: Vec<LaneFailureRecord>,
) -> RunMetaV3 {
    RunMetaV3 {
        engine_version: ENGINE_VERSION.to_string(),
        finder_model,
        verifier_model,
        synth_model: None,
        usage,
        tool_calls,
        started_at,
        finished_at,
        migrated_from_schema_version: None,
        rubric_version: gate_entered.then_some(RUBRIC_VERSION),
        gate_ran: gate_entered,
        lane_failures,
        degraded_reason,
        usage_calls_total: counts.calls_total,
        usage_prompt_n: counts.prompt_n,
        usage_completion_n: counts.completion_n,
        usage_total_n: counts.total_n,
    }
}
