//! Synthesis (Phase 1 §1.4/§1.5, 2.3 slices 3–4): the run
//! summary is either the daemon template ([`build_summary`],
//! always available) or one tool-less model call over the
//! gated findings whose accepted text ships only after the
//! F8→F2→scrub(F9)→F3→F4→F7 acceptance order. The call lives
//! here; the F5/F6 pre-launch short-circuits live in `mod.rs`.
//! Synthesis never fails a review: every trigger except
//! `Cancelled` falls back to the template, and the daemon
//! footer (counts line in both modes; the ceiling provenance
//! line only on the fallback path) is assembled from counted
//! facts — never parsed from model text.

use std::time::Instant;

use super::finder;
use super::prep::PrepBundle;
use crate::infra::config::Config;
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::llm::client::ChatClient;
use crate::llm::types::{ChatMessage, ChatRequest, ReasoningEffort};
use crate::review::packs::RUBRIC_VERSION;
use crate::review::{
    category_wire_name, FindingV3, LaneFailureRecord, RunMetaV3, Severity, TokenUsage,
    Verification, MAX_DEGRADED_REASON_BYTES, MAX_LANE_FAILURES, MAX_LANE_FAILURE_CLASS_BYTES,
    MAX_LANE_FAILURE_LANE_BYTES, MAX_LANE_FAILURE_MESSAGE_BYTES, MAX_MODEL_NAME_BYTES,
    MAX_REVIEW_SUMMARY_BYTES,
};
use tokio_util::sync::CancellationToken;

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
            input_uncached: None,
            cache_read: None,
            cache_write: None,
            output_visible: None,
            reasoning: None,
            reported_charged_micro_usd: None,
            upstream_micro_usd: None,
            is_byok: None,
            legs_complete: false,
            ..TokenUsage::default()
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

/// Coverage provenance for one run (CAD-94, design §1.4):
/// exact counts over the reviewable set — files examined via
/// the lanes' read taps, prep-skipped by reason, each launched
/// lane's dominant stop, and the clean-vs-partial scope verdict.
/// Counts are exact and never capped: no path lists are
/// rendered, so no truncation can silently drop accounting
/// (the pre-existing skip manifest below still lists paths
/// under its own byte cap with an explicit omitted count).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoverageReport {
    /// Reviewable changed files (post-exclusion prep set).
    pub reviewable: usize,
    /// Distinct tap-read paths inside the reviewable set.
    pub examined_reviewable: usize,
    /// Distinct tap-read paths across all lanes (may include
    /// paths outside the changed set).
    pub examined_paths: usize,
    /// Reviewable files no lane read.
    pub not_examined: usize,
    /// Priority-set size under L2 sampling: the head of the
    /// priority-ordered reviewable set sampling engages on;
    /// equals `reviewable` when sampling is not engaged.
    pub priority_set: usize,
    /// Priority-set files no lane read.
    pub priority_unexamined: usize,
    /// Sampling engaged: the priority set is smaller than the
    /// reviewable set, so part of the set was never in scope.
    pub sampled: bool,
    /// Prep-skipped total (sums `skipped_by_reason`).
    pub skipped_total: usize,
    /// Nonzero prep-skip counts by reason, deterministic order.
    pub skipped_by_reason: Vec<(&'static str, usize)>,
    /// (lane id, dominant-stop label) per launched Ok lane,
    /// lane-definition order.
    pub lane_stops: Vec<(String, &'static str)>,
    /// `None` iff the verdict may claim clean scope: every
    /// reviewable file examined and every lane converged clean
    /// with no ceiling bound hit. Otherwise the dominant
    /// partial reason, ceiling first so the coverage verdict
    /// agrees with the #619 ceiling labelling.
    pub partial_reason: Option<&'static str>,
}

/// L2 engagement (limit-defaults §1.3, design Q2): the priority
/// set caps at ceil(0.4 x per-lane calls) reads; at or below the
/// cap the set is the whole reviewable set and sampling never
/// engages. A zero calls budget disables engagement.
pub fn priority_set_size(reviewable: usize, max_calls: usize) -> usize {
    if max_calls == 0 {
        return reviewable;
    }
    reviewable.min(max_calls.saturating_mul(2).div_ceil(5))
}

impl CoverageReport {
    /// Assemble from prep, the union of tap-read paths across
    /// Ok lanes, per-lane stop labels, and the run-level facts
    /// (ceiling bound at either launch point, lanes that ran,
    /// lanes lost to failure/skip, L2 priority-set size).
    /// Precedence: token ceiling, then no lane ran, then a
    /// budget-type lane stop, then a non-converged lane stop
    /// (decode / no-progress), then a lost lane, then sampled
    /// priority files unexamined, then unexamined files remain.
    pub fn new(
        prep: &PrepBundle,
        examined: &std::collections::HashSet<String>,
        lane_stops: &[(String, &'static str)],
        ceiling_bound: bool,
        lanes_ran: usize,
        lane_unavailable: bool,
        priority_set: usize,
    ) -> Self {
        let reviewable_paths: std::collections::HashSet<&str> =
            prep.changed_files.iter().map(|f| f.path.as_str()).collect();
        let examined_reviewable = examined
            .iter()
            .filter(|p| reviewable_paths.contains(p.as_str()))
            .count();
        let not_examined = prep.changed_files.len() - examined_reviewable;
        let priority_set = priority_set.min(prep.changed_files.len());
        let sampled = priority_set < prep.changed_files.len();
        let priority_unexamined = prep
            .changed_files
            .iter()
            .take(priority_set)
            .filter(|f| !examined.contains(&f.path))
            .count();
        let mut skipped_by_reason: Vec<(&'static str, usize)> = Vec::new();
        for reason in [
            super::prep::SkipReason::SecretFile,
            super::prep::SkipReason::Lockfile,
            super::prep::SkipReason::Vendor,
            super::prep::SkipReason::Generated,
            super::prep::SkipReason::Binary,
            super::prep::SkipReason::OversizedDiff,
            super::prep::SkipReason::TooManyFiles,
        ] {
            let n = prep
                .skipped_files
                .iter()
                .filter(|s| s.reason == reason)
                .count();
            if n > 0 {
                skipped_by_reason.push((reason.as_str(), n));
            }
        }
        let partial_reason = if ceiling_bound {
            Some("token ceiling")
        } else if lanes_ran == 0 {
            Some("no finder lane ran")
        } else if lane_stops.iter().any(|(_, label)| {
            matches!(
                *label,
                "rounds" | "calls" | "tool_bytes" | "tokens" | "deadline" | "pool"
            )
        }) {
            Some("lane budget stop")
        } else if lane_stops.iter().any(|(_, label)| *label != "clean") {
            Some("lane did not converge")
        } else if lane_unavailable {
            Some("lane unavailable")
        } else if sampled && priority_unexamined > 0 {
            Some("sampled files unexamined")
        } else if not_examined > 0 {
            Some("unexamined files remain")
        } else {
            None
        };
        Self {
            reviewable: prep.changed_files.len(),
            examined_reviewable,
            examined_paths: examined.len(),
            not_examined,
            priority_set,
            priority_unexamined,
            sampled,
            skipped_total: prep.skipped_files.len(),
            skipped_by_reason,
            lane_stops: lane_stops.to_vec(),
            partial_reason,
        }
    }
}

/// Coverage paragraph (CAD-94): bold labels, plain values,
/// one blank-line-separated paragraph in both compositions.
/// Clean lane stops collapse to `none`; non-clean stops list
/// only themselves. Leads with a blank line (paragraph
/// separation after the counts line/footer).
fn summary_coverage(report: &CoverageReport) -> String {
    let mut out = format!(
        "\n\n**Coverage:** {} of {} {} examined ({} {} read)",
        report.examined_reviewable,
        report.reviewable,
        count_word(report.reviewable, "file", "files"),
        report.examined_paths,
        count_word(report.examined_paths, "path", "paths"),
    );
    if report.not_examined > 0 {
        out.push_str(&format!(", {} not examined", report.not_examined));
    }
    if report.skipped_total > 0 {
        let parts: Vec<String> = report
            .skipped_by_reason
            .iter()
            .map(|(reason, n)| format!("{reason} {n}"))
            .collect();
        out.push_str(&format!(
            " · **Prep-skipped:** {} ({})",
            report.skipped_total,
            parts.join(", ")
        ));
    }
    if report.sampled {
        out.push_str(&format!(
            " · **Sampled (priority order):** {} of {} priority {} unexamined",
            report.priority_unexamined,
            report.priority_set,
            count_word(report.priority_set, "file", "files")
        ));
    }
    let stops: Vec<String> = report
        .lane_stops
        .iter()
        .filter(|(_, label)| *label != "clean")
        .map(|(lane, label)| format!("{lane} {label}"))
        .collect();
    out.push_str(&format!(
        " · **Lane stops:** {}",
        if stops.is_empty() {
            "none".to_string()
        } else {
            stops.join(", ")
        }
    ));
    match report.partial_reason {
        Some(reason) => out.push_str(&format!(" · **Verdict scope:** partial ({reason})")),
        None => out.push_str(" · **Verdict scope:** clean over the examined set"),
    }
    out
}

/// Singular/plural selector for template counts (real plurals —
/// no `(s)` reaches the published comment).
fn count_word(n: usize, singular: &'static str, plural: &'static str) -> &'static str {
    if n == 1 {
        singular
    } else {
        plural
    }
}

/// Shared counts clause for the template and accepted summaries:
/// the counts run is the bold lead, the remaining scope figures
/// stay plain. One builder for both modes so the surfaces can
/// never contradict each other.
fn counts_clause(prep: &PrepBundle, findings: &[FindingV3]) -> String {
    let (blocking, warning, suggestion) = severity_counts(findings);
    format!(
        "**{blocking} blocking · {warning} {} · {suggestion} {}** across {} changed {}; {} skipped.",
        count_word(warning, "warning", "warnings"),
        count_word(suggestion, "suggestion", "suggestions"),
        prep.changed_files.len(),
        count_word(prep.changed_files.len(), "file", "files"),
        prep.skipped_files.len(),
    )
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
    coverage: &CoverageReport,
) -> String {
    let mut out = summary_prefixes(degraded, provisional);
    out.push_str(&counts_clause(prep, findings));
    out.push_str(&summary_provenance(
        prep,
        drops,
        truncated_clusters,
        coverage,
    ));
    truncate_bytes(&out, MAX_REVIEW_SUMMARY_BYTES)
}

/// The degraded paragraph leading a summary: single source
/// for the producer here and the v3 sticky strip that
/// removes it beside the header alert, so the two stay in
/// lockstep (pinned end-to-end in `degraded_notes_test`).
pub(crate) fn degraded_paragraph(bare_note: &str) -> String {
    format!("**Incomplete review:** {bare_note}\n\n")
}

/// Incomplete/provisional prefix lines shared by the template
/// and accepted summaries (B2): provenance wording must not
/// depend on which synthesis path produced the summary.
fn summary_prefixes(degraded: Option<&str>, provisional: bool) -> String {
    let mut out = String::new();
    if let Some(note) = degraded {
        out.push_str(&degraded_paragraph(
            crate::review::sticky_comment::bare_degraded_note(note),
        ));
    }
    if provisional {
        out.push_str(
            "**Provisional:** no verifier yet — findings are unverified (verifier gate off).\n\n",
        );
    }
    out
}

/// Skipped-files / drop-histogram / truncated-clusters blocks
/// shared by the template and accepted summaries (B2). Each
/// block leads with a blank line, so paragraphs separate
/// uniformly in both compositions (counts line, coverage,
/// skipped list, dropped candidates, truncated clusters).
fn summary_provenance(
    prep: &PrepBundle,
    drops: &[(String, u64)],
    truncated_clusters: u32,
    coverage: &CoverageReport,
) -> String {
    let mut out = summary_coverage(coverage);
    if !prep.skipped_files.is_empty() {
        out.push_str("\n\n**Skipped files:**\n");
        let manifest = prep.skip_manifest();
        let shown = truncate_bytes(&manifest, 2048);
        out.push_str(&shown);
        if shown.len() < manifest.len() {
            out.push_str("\n… (skip list truncated)");
        }
    }
    let dropped = if drops.is_empty() {
        "none".to_string()
    } else {
        drops
            .iter()
            .map(|(reason, count)| format!("{reason} {count}"))
            .collect::<Vec<String>>()
            .join(" · ")
    };
    out.push_str(&format!("\n\n**Dropped candidates:** {dropped}"));
    if truncated_clusters > 0 {
        out.push_str(&format!(
            "\n\n{truncated_clusters} deduped {} truncated at the dedupe cap.",
            count_word(truncated_clusters as usize, "cluster", "clusters")
        ));
    }
    out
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
        CaduceusError::ConfigMissingSection { .. } => "terminal",
        CaduceusError::Http(_) => "infrastructure",
        // Mirrors the scheduler classification (classify_error)
        // for provider faults: deterministic request/auth
        // statuses are terminal, the rest (429, 5xx, odd 4xx)
        // ride infrastructure. The wire class must agree so
        // tick classification keyed on these records routes
        // and records identically (L4 S5 zero-Ok routing).
        // Agreement is scoped to lane-realistic variants
        // (LlmApi/Http/ModelRefusal/Other — the only errors a
        // lane failure can carry); pre-lane variants keep
        // their historical wire classes and are classified
        // by the tick Err arm directly.
        CaduceusError::LlmApi { status, .. } => {
            if *status == 0
                || *status == 200
                || (300..400).contains(status)
                || matches!(*status, 400 | 401 | 402 | 403 | 404 | 413 | 422)
            {
                "terminal"
            } else {
                "infrastructure"
            }
        }
        // Deterministic per prompt/model (classify_error:
        // Terminal) — the persisted wire class must agree.
        CaduceusError::ModelRefusal { .. } => "terminal",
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

/// Trusted synth instruction (2.3 slice 3): one tool-less
/// `Low`-effort attempt on the primary model. The gated
/// findings travel inside the single untrusted fence this
/// module builds via `finder::untrusted_block` — the diet
/// history is never synth input.
pub const SYNTH_INSTRUCTION: &str = "You are the synthesis stage of a code-review daemon. \
Write a concise summary of the gated findings listed in the untrusted block below. \
Use only those findings; do not invent counts or new findings (daemon counts are \
appended separately). Call no tools. Reply with plain summary text only.";

/// Synth input cap in bytes, counted on the rendered findings
/// body (whole-line tail-drop; see [`build_synth_input`]).
pub const MAX_SYNTH_INPUT_BYTES: usize = 32 * 1024;
/// Synth output cap in bytes: oversize replies fall back to
/// the template whole — never truncated-and-published.
pub const MAX_SYNTH_OUTPUT_BYTES: usize = 4096;

/// Closed synth outcome tag set (2.3 slice 6 record, landed
/// producer-side now): `accepted`, `fallback:f#` per numbered
/// trigger, or `fallback:refused` when the model refuses the
/// synth request. Unit variants only — no marker, snippet, or
/// error text can ride the tag. F5/F6 never launch a call.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SynthOutcome {
    Accepted,
    FallbackF1,
    FallbackF2,
    FallbackF3,
    FallbackF4,
    FallbackF5,
    FallbackF6,
    FallbackF7,
    FallbackF8,
    /// The model refused the synth request: deterministic
    /// fallback — refusal prose never ships as the summary.
    FallbackRefused,
}

impl SynthOutcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            SynthOutcome::Accepted => "accepted",
            SynthOutcome::FallbackF1 => "fallback:f1",
            SynthOutcome::FallbackF2 => "fallback:f2",
            SynthOutcome::FallbackF3 => "fallback:f3",
            SynthOutcome::FallbackF4 => "fallback:f4",
            SynthOutcome::FallbackF5 => "fallback:f5",
            SynthOutcome::FallbackF6 => "fallback:f6",
            SynthOutcome::FallbackF7 => "fallback:f7",
            SynthOutcome::FallbackF8 => "fallback:f8",
            SynthOutcome::FallbackRefused => "fallback:refused",
        }
    }
}

/// One synth stage result. `accepted_text` is `Some` only on
/// [`SynthOutcome::Accepted`] (scrubbed model text);
/// `attempts` is 0 for the F5/F6 no-call outcomes, 1 for a
/// launched call, and 2 when the one transient resend also
/// launched; `model` is the completed call's
/// reported model — stamped iff a call completed, never the
/// configured name (WA-5).
#[derive(Debug)]
pub struct SynthStageResult {
    pub accepted_text: Option<String>,
    pub outcome: SynthOutcome,
    pub attempts: u32,
    pub model: Option<String>,
    pub usage: Option<TokenUsage>,
}

impl SynthStageResult {
    /// F5/F6 no-call result: no attempt, no stamp.
    pub fn no_call(outcome: SynthOutcome) -> Self {
        Self {
            accepted_text: None,
            outcome,
            attempts: 0,
            model: None,
            usage: None,
        }
    }

    fn fallback(
        outcome: SynthOutcome,
        model: Option<String>,
        usage: Option<TokenUsage>,
        attempts: u32,
    ) -> Self {
        Self {
            accepted_text: None,
            outcome,
            attempts,
            model,
            usage,
        }
    }
}

/// One gated finding as a synth input line (2.3 Y6): severity,
/// category wire name, final confidence, location, verifier
/// verdict tag when present, and the title. Bodies, evidence
/// snippets, remediations, and rationales never enter.
fn synth_finding_line(finding: &FindingV3) -> String {
    let severity = match finding.severity {
        Severity::Blocking => "blocking",
        Severity::Warning => "warning",
        Severity::Suggestion => "suggestion",
    };
    let location = match (&finding.path, finding.line) {
        (Some(path), Some(line)) => format!("{path}:{line}"),
        (Some(path), None) => path.clone(),
        _ => "no location".to_string(),
    };
    let verifier = match &finding.verifier {
        Some(outcome) => {
            let tag = match outcome.verdict {
                Verification::Confirmed => "confirmed",
                Verification::Refuted => "refuted",
                Verification::Uncertain => "uncertain",
            };
            format!(" verifier={tag}")
        }
        None => String::new(),
    };
    format!(
        "- {severity} {} confidence={} at {location}{verifier} — {}",
        category_wire_name(finding.category),
        finding.confidence,
        finding.title
    )
}

/// Synth input (2.3 slice 3): gated findings only, suggestions
/// ordered last, inside one `finder::untrusted_block` fence.
/// The unit of the 32 KiB tail-drop is the rendered finding
/// line: whole lines drop from the tail (suggestions first)
/// and an exact omitted-count line records the drop — never a
/// mid-line or mid-scalar cut.
pub fn build_synth_input(findings: &[FindingV3], secret: Option<&str>) -> String {
    let mut ordered: Vec<String> = Vec::with_capacity(findings.len());
    for finding in findings
        .iter()
        .filter(|f| f.severity != Severity::Suggestion)
    {
        ordered.push(synth_finding_line(finding));
    }
    for finding in findings
        .iter()
        .filter(|f| f.severity == Severity::Suggestion)
    {
        ordered.push(synth_finding_line(finding));
    }
    let mut dropped = 0usize;
    let body = loop {
        let mut body = ordered.join("\n");
        if dropped > 0 {
            body.push_str(&format!(
                "\n… and {dropped} more finding(s) omitted (input budget)"
            ));
        }
        if body.len() <= MAX_SYNTH_INPUT_BYTES || ordered.is_empty() {
            break body;
        }
        ordered.pop();
        dropped += 1;
    };
    finder::untrusted_block("gated findings", &body, secret)
}

/// F7 reply-shape rejection (2.3): provisional-marker text,
/// HTML comment opener, or a fence-shaped line in the
/// (scrubbed) reply — backtick fences and tilde fences alike
/// (standard three-tilde runs and the daemon's own 6+ tilde
/// runs), at column 0, indented, blockquoted at any nesting,
/// or list-prefixed. Shape only — never echoes the match.
fn synth_reply_has_forbidden_shape(text: &str) -> bool {
    text.contains("<!--")
        || text.contains("Provisional: no verifier yet")
        || text.lines().any(fence_shaped)
}

/// Line-anchored fence test (F7): leading spaces/tabs and
/// any run of blockquote/list markers (`>`, `-`, `*`, `+`,
/// each followed by more trim) are stripped first, so
/// indented, nested-quoted, and list-item fences trip the
/// gate alike. Unlimited trim rather than CommonMark's
/// three-space rule — overreach is the safe direction
/// (worst case a fence-shaped prose line falls back to the
/// template; findings are unaffected).
fn fence_shaped(line: &str) -> bool {
    let mut t = line.trim_start_matches([' ', '\t']);
    while let Some(rest) = t.strip_prefix(|c| matches!(c, '>' | '-' | '*' | '+')) {
        t = rest.trim_start_matches([' ', '\t']);
    }
    t.starts_with("```") || t.starts_with("~~~")
}

/// Run the synth call and judge its reply in acceptance
/// order F8→F2→scrub(F9)→F3→F4→F7 (2.3 slice 3). A transient
/// provider failure resends exactly once before the F1
/// template forms; refusals and non-transient errors never
/// resend. The caller owns the F5/F6 pre-launch
/// short-circuits. Only `Cancelled`
/// propagates as `Err`; every other failure is a fallback
/// outcome with the template left to the caller. Stray
/// `tool_calls` are shape-rejected whole — never executed.
/// Sends race the wall-clock `deadline` via the finder's
/// `complete_with_deadline` (S4 helper): a deadline abort
/// mid-send is a launch failure like any other — F1
/// template, no resend past the deadline.
/// Back-compat entry point (pre-#835 signature): synth with
/// no wall-clock deadline. Prefer `run_synth_with_deadline`
/// when a deadline is in force.
pub async fn run_synth<C: ChatClient>(
    client: &C,
    model: &str,
    findings: &[FindingV3],
    secret: Option<&str>,
    voice_cfg: &Config,
    cancel: Option<CancellationToken>,
) -> CaduceusResult<SynthStageResult> {
    run_synth_with_deadline(client, model, findings, secret, voice_cfg, cancel, None).await
}

pub async fn run_synth_with_deadline<C: ChatClient>(
    client: &C,
    model: &str,
    findings: &[FindingV3],
    secret: Option<&str>,
    voice_cfg: &Config,
    cancel: Option<CancellationToken>,
    deadline: Option<Instant>,
) -> CaduceusResult<SynthStageResult> {
    let input = build_synth_input(findings, secret);
    let mut request = ChatRequest::new(
        model,
        vec![
            ChatMessage::system(SYNTH_INSTRUCTION),
            ChatMessage::user(input),
        ],
    );
    request.reasoning_effort = Some(ReasoningEffort::Low);
    // One launch, plus exactly one resend when the first outcome
    // is a transient provider failure (the class that classifies
    // Infrastructure and requeues): a recovering gateway should
    // not cost this run its summary. Refusals and non-transient
    // errors are deterministic — template at once, no resend.
    // `launched` counts launched sends for the result's
    // `attempts`.
    let mut launched: u32 = 1;
    let first =
        finder::complete_with_deadline(client, request.clone(), cancel.clone(), deadline).await;
    let response = match first {
        Ok(response) => response,
        Err(CaduceusError::Cancelled) => return Err(CaduceusError::Cancelled),
        Err(CaduceusError::ModelRefusal { .. }) => {
            return Ok(SynthStageResult::fallback(
                SynthOutcome::FallbackRefused,
                None,
                None,
                launched,
            ));
        }
        Err(error) if super::verifier::is_transient(&error) => {
            // The resend honours the wall-clock deadline like
            // every send: once it has passed, the transient
            // error stands at F1 and no second launch fires.
            if matches!(deadline, Some(d) if Instant::now() >= d) {
                return Ok(SynthStageResult::fallback(
                    SynthOutcome::FallbackF1,
                    None,
                    None,
                    launched,
                ));
            }
            launched += 1;
            match finder::complete_with_deadline(client, request, cancel, deadline).await {
                Ok(response) => response,
                Err(CaduceusError::Cancelled) => return Err(CaduceusError::Cancelled),
                Err(CaduceusError::ModelRefusal { .. }) => {
                    return Ok(SynthStageResult::fallback(
                        SynthOutcome::FallbackRefused,
                        None,
                        None,
                        launched,
                    ));
                }
                Err(_) => {
                    return Ok(SynthStageResult::fallback(
                        SynthOutcome::FallbackF1,
                        None,
                        None,
                        launched,
                    ));
                }
            }
        }
        Err(_) => {
            return Ok(SynthStageResult::fallback(
                SynthOutcome::FallbackF1,
                None,
                None,
                launched,
            ));
        }
    };
    let reported_model = if response.model.is_empty() {
        None
    } else {
        Some(truncate_bytes(&response.model, MAX_MODEL_NAME_BYTES))
    };
    let mut usage = response.usage.clone();
    if let Some(usage_row) = usage.as_mut() {
        usage_row.stamp_transport(response.http_attempts, response.retry_sleep_ms);
    }
    // Refusal before every content gate: refusal prose that
    // would pass the voice gate must never publish as the
    // summary. Deterministic fallback, named outcome.
    if response.refusal_reason().is_some() {
        return Ok(SynthStageResult::fallback(
            SynthOutcome::FallbackRefused,
            reported_model,
            usage,
            launched,
        ));
    }
    // F8 first: stray tool calls reject the whole reply before
    // content, voice, or publish ever see it.
    if !response.tool_calls.is_empty() {
        return Ok(SynthStageResult::fallback(
            SynthOutcome::FallbackF8,
            reported_model,
            usage,
            launched,
        ));
    }
    // F2: empty / whitespace-only / missing content.
    let content = response.content.clone().unwrap_or_default();
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return Ok(SynthStageResult::fallback(
            SynthOutcome::FallbackF2,
            reported_model,
            usage,
            launched,
        ));
    }
    // F3 (pre-scrub): an over-cap trimmed reply is rejected
    // here without paying the unbounded scrub scan below.
    if trimmed.len() > MAX_SYNTH_OUTPUT_BYTES {
        return Ok(SynthStageResult::fallback(
            SynthOutcome::FallbackF3,
            reported_model,
            usage,
            launched,
        ));
    }
    // Scrub (F9 is scrub-only acceptance): redaction runs
    // before the size and voice gates, and the scrubbed text
    // is the only text that may publish. Scrubbed UNCAPPED for
    // the gate: a capped scrub would truncate an over-cap
    // expansion back under the cap and the post-scrub check
    // below could never fire (a reply at the cap whose secret
    // redactions expand it past the cap must fall back, never
    // truncate-and-publish).
    let scrubbed = scrub_blob_field_capped(trimmed, secret, usize::MAX);
    // F3 (post-scrub): scrubbing must never grow a publishable
    // reply past the cap; never truncated-and-published.
    if scrubbed.len() > MAX_SYNTH_OUTPUT_BYTES {
        return Ok(SynthStageResult::fallback(
            SynthOutcome::FallbackF3,
            reported_model,
            usage,
            launched,
        ));
    }
    // F4: the shared publish-path voice gate — synth text
    // never bypasses it, and its `found` text never ships.
    if crate::github::client::voice::check_voice_or_error(
        &scrubbed,
        voice_cfg,
        crate::github::client::voice::VoiceChannel::Comment,
    )
    .is_err()
    {
        return Ok(SynthStageResult::fallback(
            SynthOutcome::FallbackF4,
            reported_model,
            usage,
            launched,
        ));
    }
    // F7: marker / comment / fence shapes.
    if synth_reply_has_forbidden_shape(&scrubbed) {
        return Ok(SynthStageResult::fallback(
            SynthOutcome::FallbackF7,
            reported_model,
            usage,
            launched,
        ));
    }
    Ok(SynthStageResult {
        accepted_text: Some(scrubbed),
        outcome: SynthOutcome::Accepted,
        attempts: launched,
        model: reported_model,
        usage,
    })
}

/// Daemon footer (2.3 slice 4): the counts line byte-exact in
/// both modes, composed from counted facts — never parsed
/// from synth text. The token-ceiling provenance line is
/// appended by the caller on the fallback path only (ceiling
/// ⇒ F6 no-call, so an accepted summary never carries it).
/// The remaining provenance (degraded/provisional prefixes,
/// skipped list, drop histogram, truncated clusters) is
/// composed by [`build_accepted_summary`] from the same
/// helpers the template uses, so acceptance never sheds
/// provenance (B2). Lane provenance lines ride the degraded
/// aggregate at this base (order-5 wire records are not
/// landed here).
pub fn build_footer(prep: &PrepBundle, findings: &[FindingV3]) -> String {
    counts_clause(prep, findings)
}

/// Accepted-mode summary (B2): model text, then the same
/// provenance the template carries — degraded/provisional
/// prefixes above the daemon footer, coverage / skipped-list /
/// drops / truncated lines below it — so an accepted summary never
/// sheds incomplete/provisional wording or the drop and skip
/// records. On a clean run (no prefixes, no provenance) this
/// is exactly `{text}\n\n{footer}` as before.
#[allow(clippy::too_many_arguments)]
pub fn build_accepted_summary(
    text: &str,
    prep: &PrepBundle,
    findings: &[FindingV3],
    degraded: Option<&str>,
    provisional: bool,
    drops: &[(String, u64)],
    truncated_clusters: u32,
    coverage: &CoverageReport,
) -> String {
    let prefixes = summary_prefixes(degraded, provisional);
    let footer = build_footer(prep, findings);
    let provenance = summary_provenance(prep, drops, truncated_clusters, coverage);
    truncate_bytes(
        &format!("{text}\n\n{prefixes}{footer}{provenance}"),
        MAX_REVIEW_SUMMARY_BYTES,
    )
}

/// Per-stage usage aggregates for the spend footer (#682):
/// finder lanes pooled / verifier / synth token legs plus
/// each stage's judged spend. Token legs are `None` when the
/// stage was absent or no response reported usage; USD legs
/// are `Some` only when the stage recorded judged spend.
#[derive(Debug)]
pub struct StageLegs {
    pub finder_usage: Option<TokenUsage>,
    pub verifier_usage: Option<TokenUsage>,
    pub synth_usage: Option<TokenUsage>,
    pub finder_usd_micro: Option<u64>,
    pub verifier_usd_micro: Option<u64>,
    pub synth_usd_micro: Option<u64>,
}

/// Aggregate one stage's responses for [`StageLegs`]: the
/// per-field sums from [`aggregate_usage_and_counts`], with a
/// subset-sum total dropped. Each field is summed over only
/// the calls reporting it, so the total is a complete sum
/// only when every call that reported any token field also
/// reported `total_tokens`; otherwise (a subset reported
/// totals, or total-only and parts-only calls are disjoint)
/// the total undercounts tokens the parts already include.
/// Dropping it lets the footer render the fuller per-field
/// parts instead of a confident partial total; because a
/// dropped total also drops blind total-only calls from
/// the parts figure, the renderer marks such legs with a
/// partial qualifier (`≥`, gen-3 #802 option C).
/// Blind-gateway total-only responses survive: every
/// reporting call reported a total.
fn stage_usage(responses: &[Option<TokenUsage>]) -> Option<TokenUsage> {
    let (mut usage, counts) = aggregate_usage_and_counts(responses);
    if let Some(usage) = usage.as_mut() {
        let reporting_n = responses
            .iter()
            .flatten()
            .filter(|u| {
                u.prompt_tokens.is_some()
                    || u.completion_tokens.is_some()
                    || u.total_tokens.is_some()
            })
            .count() as u32;
        if counts.total_n < reporting_n {
            usage.total_tokens = None;
        }
        // Per-stage cached leg (#811): fold per-response
        // `cache_read` sums here (the shared aggregate
        // resets it for pooled callers) so the footer
        // table can carry cached tokens per stage from
        // the existing captured responses — no new fields.
        let mut cached: Option<u64> = None;
        for response in responses.iter().flatten() {
            if let Some(v) = response.cache_read {
                cached = Some(cached.unwrap_or(0).saturating_add(v));
            }
        }
        usage.cache_read = cached;
    }
    usage
}

/// Build the per-stage legs stamped onto the meta (#682)
/// from each stage's response list and judged micro total.
/// `synth_response` is the guarded single synth usage
/// (`None` when synth never launched or no response
/// counted); USD legs are `Some` only on recorded spend.
pub fn stage_legs(
    finder_responses: &[Option<TokenUsage>],
    verifier_responses: &[Option<TokenUsage>],
    synth_response: Option<&TokenUsage>,
    finder_usd_micro: u64,
    verifier_usd_micro: u64,
    synth_usd_micro: u64,
) -> StageLegs {
    StageLegs {
        finder_usage: stage_usage(finder_responses),
        verifier_usage: stage_usage(verifier_responses),
        synth_usage: synth_response
            .cloned()
            .and_then(|u| stage_usage(&[Some(u)])),
        finder_usd_micro: (finder_usd_micro > 0).then_some(finder_usd_micro),
        verifier_usd_micro: (verifier_usd_micro > 0).then_some(verifier_usd_micro),
        synth_usd_micro: (synth_usd_micro > 0).then_some(synth_usd_micro),
    }
}

/// Assemble native-run meta. `finder_model` is the model actually
/// called (response-reported when available, else requested);
/// `verifier_model` is the last completed verifier response's
/// reported model (DV-6 stage-entry stamps derive here:
/// `rubric_version` is stamped iff `gate_entered`, so the
/// stamp-without-flag shape is unrepresentable through this
/// seam). `synth_model` is the completed synth call's
/// reported model iff a call completed (WA-5; F5/F6 never
/// stamp). `lane_failures` is the already-mapped wire vec
/// from [`lane_failure_records`] (present even when empty).
/// `stage_legs` carries the per-stage token/USD aggregates
/// (#682) stamped onto the meta for the spend footer.
/// `degraded_reason` must already be blob-scrubbed by the
/// caller (see [`scrub_blob_field`]).
#[allow(clippy::too_many_arguments)]
pub fn build_meta(
    finder_model: Option<String>,
    verifier_model: Option<String>,
    synth_model: Option<String>,
    gate_entered: bool,
    usage: Option<TokenUsage>,
    counts: UsageCounts,
    degraded_reason: Option<String>,
    tool_calls: u32,
    started_at: Option<chrono::DateTime<chrono::Utc>>,
    finished_at: Option<chrono::DateTime<chrono::Utc>>,
    lane_failures: Vec<LaneFailureRecord>,
    usd_ceiling_micro: u64,
    usd_pooled_micro: u64,
    usd_upstream_micro: u64,
    usd_computed_micro: u64,
    usd_estimated_micro: u64,
    billed_equiv_tokens: Option<u64>,
    billed_equiv_incomplete_n: u32,
    counted_face_tokens: Option<u64>,
    weighted_charged_tokens: Option<u64>,
    cached_read_tokens: u64,
    cached_read_incomplete_n: u32,
    stage_legs: StageLegs,
) -> RunMetaV3 {
    RunMetaV3 {
        engine_version: ENGINE_VERSION.to_string(),
        finder_model,
        verifier_model,
        synth_model,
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
        usd_ceiling_micro,
        usd_pooled_micro,
        usd_upstream_micro,
        usd_computed_micro,
        usd_estimated_micro,
        billed_equiv_tokens,
        billed_equiv_incomplete_n,
        counted_face_tokens,
        weighted_charged_tokens,
        cached_read_tokens,
        cached_read_incomplete_n,
        leg_weight_stage: super::r#loop::LEG_WEIGHT_STAGE.stamp().to_string(),
        finder_usage: stage_legs.finder_usage,
        verifier_usage: stage_legs.verifier_usage,
        synth_usage: stage_legs.synth_usage,
        finder_usd_micro: stage_legs.finder_usd_micro,
        verifier_usd_micro: stage_legs.verifier_usd_micro,
        synth_usd_micro: stage_legs.synth_usd_micro,
    }
}
