//! Template synthesis (Phase 1 §1.4/§1.5): the run summary and
//! [`RunMeta`] are daemon-assembled from counted facts. No model
//! call runs here — synthesis never fails and never invents tone.
//! The provisional (gate-off) label is mandatory until the
//! Phase 2 verifier gate lands (B7).

use super::prep::PrepBundle;
use crate::review::{FindingV2, RunMeta, Severity, TokenUsage, MAX_REVIEW_SUMMARY_BYTES};

/// Engine version stamped into every native v2 row's meta.
pub const ENGINE_VERSION: &str = "caduceus-engine-1";

/// Aggregate provider usage per M11: per-field sums over the
/// calls that reported the field; `None` iff no reporting call
/// reported any field (never fabricate zeroes into `Some`).
pub fn aggregate_usage(responses: &[Option<TokenUsage>]) -> Option<TokenUsage> {
    let mut prompt: Option<u64> = None;
    let mut completion: Option<u64> = None;
    let mut total: Option<u64> = None;
    for usage in responses.iter().flatten() {
        if let Some(v) = usage.prompt_tokens {
            prompt = Some(prompt.unwrap_or(0).saturating_add(v));
        }
        if let Some(v) = usage.completion_tokens {
            completion = Some(completion.unwrap_or(0).saturating_add(v));
        }
        if let Some(v) = usage.total_tokens {
            total = Some(total.unwrap_or(0).saturating_add(v));
        }
    }
    if prompt.is_none() && completion.is_none() && total.is_none() {
        None
    } else {
        Some(TokenUsage {
            prompt_tokens: prompt,
            completion_tokens: completion,
            total_tokens: total,
        })
    }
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

fn severity_counts(findings: &[FindingV2]) -> (usize, usize, usize) {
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
    findings: &[FindingV2],
    drops: &[(String, u64)],
    degraded: Option<&str>,
) -> String {
    let (blocking, warning, suggestion) = severity_counts(findings);
    let mut out = String::new();
    if let Some(note) = degraded {
        out.push_str(&format!("Incomplete review: {note}\n\n"));
    }
    out.push_str("Provisional: no verifier yet — findings are unverified (verifier gate off).\n\n");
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
    truncate_bytes(&out, MAX_REVIEW_SUMMARY_BYTES)
}

/// Assemble native-run meta. `finder_model` is the model actually
/// called (response-reported when available, else requested).
#[allow(clippy::too_many_arguments)]
pub fn build_meta(
    finder_model: Option<String>,
    usage: Option<TokenUsage>,
    tool_calls: u32,
    started_at: Option<chrono::DateTime<chrono::Utc>>,
    finished_at: Option<chrono::DateTime<chrono::Utc>>,
) -> RunMeta {
    RunMeta {
        engine_version: ENGINE_VERSION.to_string(),
        finder_model,
        verifier_model: None,
        synth_model: None,
        usage,
        tool_calls,
        started_at,
        finished_at,
        migrated_from_schema_version: None,
    }
}
