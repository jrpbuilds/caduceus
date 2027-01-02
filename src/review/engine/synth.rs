//! Synthesis: the template summary ([`build_summary`]) or one
//! tool-less model call over the gated findings. A reply ships
//! only after F8→F2→scrub(F9)→F3→F4→F7 acceptance; every other
//! outcome falls back. Synthesis never fails a review except
//! `Cancelled`; footer counts are daemon-counted facts.

use std::time::Instant;

use super::finder;
use super::prep::PrepBundle;
use crate::infra::config::Config;
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::llm::client::ChatClient;
use crate::llm::types::{ChatMessage, ChatRequest, ReasoningEffort};
use crate::review::packs::RUBRIC_VERSION;
use crate::review::{
    category_wire_name, Finding, LaneFailureRecord, RunMeta, Severity, TokenUsage, Verification,
    MAX_DEGRADED_REASON_BYTES, MAX_LANE_FAILURES, MAX_LANE_FAILURE_CLASS_BYTES,
    MAX_LANE_FAILURE_LANE_BYTES, MAX_LANE_FAILURE_MESSAGE_BYTES, MAX_MODEL_NAME_BYTES,
    MAX_REVIEW_SUMMARY_BYTES, MAX_UNSEEN_PATHS,
};
use tokio_util::sync::CancellationToken;

/// Output-token cap for synthesis stage requests.
pub const SYNTH_MAX_OUTPUT_TOKENS: u32 = 4_096;

/// Provenance only, never a calibration-stratum input.
pub const ENGINE_VERSION: &str = "caduceus-engine-3";

/// Per-field usage denominators: one completed response is the
/// unit. Blind calls carrying no usage still count in `calls_total`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct UsageCounts {
    pub calls_total: u32,
    pub prompt_n: u32,
    pub completion_n: u32,
    pub total_n: u32,
}

/// Per-field sums and denominator counts in one pass, never
/// re-derived from aggregates. `usage == None` implies every
/// `*_n` is 0, even when blind calls raise `calls_total`.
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

/// Name-scrub, secret-value and credential-pattern redaction,
/// then truncation. Name-scrub alone is insufficient for blobs.
pub fn scrub_blob_field(text: &str, secret: Option<&str>) -> String {
    scrub_blob_field_capped(text, secret, MAX_DEGRADED_REASON_BYTES)
}

/// Redaction precedes truncation so a credential straddling
/// the cap cannot leak residue. One implementation for blobs.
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

fn severity_counts(findings: &[Finding]) -> (usize, usize, usize) {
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

/// Exact coverage counts, never capped. Summary rendering
/// stays counts-only; persisted unseen paths are capped
/// separately. The skip manifest has its own byte cap.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoverageReport {
    pub reviewable: usize,
    /// Reviewable files covered by a surviving turn-1 verbatim
    /// (or deleted-file) block, or by a non-withheld tool read.
    pub diffs_seen: usize,
    /// Reviewable files neither prompt-visible nor tool-read.
    pub unseen: usize,
    /// Reviewable files explicitly read via non-withheld tools.
    pub deep_read_reviewable: usize,
    /// Alias of [`Self::diffs_seen`] for existing call sites.
    pub examined_reviewable: usize,
    /// Distinct non-withheld paths read, including unchanged context.
    pub examined_paths: usize,
    /// Alias of [`Self::unseen`] for existing call sites.
    pub not_examined: usize,
    /// Equals `reviewable` when sampling is not engaged.
    pub priority_set: usize,
    pub priority_unexamined: usize,
    /// True iff the priority set is smaller than the reviewable set.
    pub sampled: bool,
    pub skipped_total: usize,
    pub skipped_by_reason: Vec<(&'static str, usize)>,
    pub lane_stops: Vec<(String, &'static str)>,
    /// `None` iff clean scope is claimable; otherwise the dominant
    /// partial reason, ceiling first.
    pub partial_reason: Option<&'static str>,
    /// Canonical unseen reviewable paths, prep order.
    pub unseen_paths: Vec<String>,
}

/// Caps the priority set at ceil(0.4 * per-lane calls); a zero
/// calls budget disables sampling engagement.
pub fn priority_set_size(reviewable: usize, max_calls: usize) -> usize {
    if max_calls == 0 {
        return reviewable;
    }
    reviewable.min(max_calls.saturating_mul(2).div_ceil(5))
}

fn canonicalize_paths(
    prep: &PrepBundle,
    paths: &std::collections::HashSet<String>,
) -> std::collections::HashSet<String> {
    paths
        .iter()
        .map(|path| {
            prep.canonical_changed_path(path)
                .unwrap_or(path.as_str())
                .to_string()
        })
        .collect()
}

impl CoverageReport {
    /// Precedence for `partial_reason`: ceiling bound, then no
    /// lane ran, then a budget stop, a non-converged stop, a lost
    /// lane, sampled files unexamined, then unseen files.
    #[allow(clippy::too_many_arguments)] // two-tier inputs plus existing stop/ceiling flags
    pub fn new(
        prep: &PrepBundle,
        prompt_visible: &std::collections::HashSet<String>,
        deep_read: &std::collections::HashSet<String>,
        lane_stops: &[(String, &'static str)],
        ceiling_bound: bool,
        lanes_ran: usize,
        lane_unavailable: bool,
        priority_set: usize,
    ) -> Self {
        let prompt_visible = canonicalize_paths(prep, prompt_visible);
        let deep_read = canonicalize_paths(prep, deep_read);
        let reviewable_paths: std::collections::HashSet<&str> =
            prep.changed_files.iter().map(|f| f.path.as_str()).collect();
        let diffs_seen = prep
            .changed_files
            .iter()
            .filter(|file| prompt_visible.contains(&file.path) || deep_read.contains(&file.path))
            .count();
        let deep_read_reviewable = deep_read
            .iter()
            .filter(|p| reviewable_paths.contains(p.as_str()))
            .count();
        let unseen_paths: Vec<String> = prep
            .changed_files
            .iter()
            .filter(|file| !prompt_visible.contains(&file.path) && !deep_read.contains(&file.path))
            .map(|file| file.path.clone())
            .collect();
        let unseen = unseen_paths.len();
        let examined_reviewable = diffs_seen;
        let not_examined = unseen;
        let priority_set = priority_set.min(prep.changed_files.len());
        let sampled = priority_set < prep.changed_files.len();
        let priority_unexamined = prep
            .changed_files
            .iter()
            .take(priority_set)
            .filter(|f| !prompt_visible.contains(&f.path) && !deep_read.contains(&f.path))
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
        } else if lane_stops.iter().any(|(_, label)| is_budget_stop(label)) {
            Some("lane budget stop")
        } else if lane_stops
            .iter()
            .any(|(_, label)| *label != "clean" && !is_unavailable_stop(label))
        {
            Some("lane did not converge")
        } else if lane_unavailable
            || lane_stops
                .iter()
                .any(|(_, label)| is_unavailable_stop(label))
        {
            Some("lane unavailable")
        } else if sampled && priority_unexamined > 0 {
            Some("sampled files unexamined")
        } else if unseen > 0 {
            Some("unexamined files remain")
        } else {
            None
        };
        Self {
            reviewable: prep.changed_files.len(),
            diffs_seen,
            unseen,
            deep_read_reviewable,
            examined_reviewable,
            examined_paths: deep_read.len(),
            not_examined,
            priority_set,
            priority_unexamined,
            sampled,
            skipped_total: prep.skipped_files.len(),
            skipped_by_reason,
            lane_stops: lane_stops.to_vec(),
            partial_reason,
            unseen_paths,
        }
    }

    pub fn to_meta(&self, secret: Option<&str>) -> crate::review::CoverageMeta {
        crate::review::CoverageMeta {
            reviewable: self.reviewable,
            diffs_seen: self.diffs_seen,
            unseen: self.unseen,
            deep_read_reviewable: self.deep_read_reviewable,
            examined_paths: self.examined_paths,
            partial_reason: self.partial_reason.map(str::to_string),
            unseen_paths: redact_unseen_paths(&self.unseen_paths, secret),
        }
    }
}

fn redact_unseen_paths(paths: &[String], secret: Option<&str>) -> Vec<String> {
    paths
        .iter()
        .filter(|path| !super::prep::is_secret_path(path))
        .filter_map(|path| {
            let scrubbed =
                scrub_blob_field_capped(path, secret, crate::review::MAX_FINDING_PATH_BYTES);
            (crate::review::path_rejection_reason(&scrubbed).is_none()
                && !super::prep::is_secret_path(&scrubbed))
            .then_some(scrubbed)
        })
        .take(MAX_UNSEEN_PATHS)
        .collect()
}

fn is_budget_stop(label: &str) -> bool {
    matches!(
        label,
        "rounds" | "calls" | "tool_bytes" | "tokens" | "deadline" | "pool"
    )
}

fn is_unavailable_stop(label: &str) -> bool {
    matches!(
        label,
        "failed" | "skipped_deadline" | "skipped_token_ceiling"
    )
}

/// Clean lane stops collapse to `none`; non-clean stops list
/// only themselves. The leading blank line separates it.
fn summary_coverage(report: &CoverageReport) -> String {
    let mut out = format!(
        "\n\n**Coverage:** {} of {} {} reviewed ({} changed {} read via tools, {} {} read)",
        report.diffs_seen,
        report.reviewable,
        count_word(report.reviewable, "diff", "diffs"),
        report.deep_read_reviewable,
        count_word(report.deep_read_reviewable, "file", "files"),
        report.examined_paths,
        count_word(report.examined_paths, "path", "paths"),
    );
    if report.unseen > 0 {
        out.push_str(&format!(", {} unseen", report.unseen));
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
            if report.partial_reason == Some("lane unavailable") {
                "lane unavailable".to_string()
            } else {
                "none".to_string()
            }
        } else {
            stops.join(", ")
        }
    ));
    if report.reviewable == 0 {
        // Scope-zero rows are Skipped on the Check Run; keep the
        // summary from claiming a clean or partial examined set.
        out.push_str(" · **Verdict scope:** skipped (no reviewable files)");
    } else {
        match report.partial_reason {
            Some(reason) => out.push_str(&format!(" · **Verdict scope:** partial ({reason})")),
            None => out.push_str(" · **Verdict scope:** clean over the examined set"),
        }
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

/// One builder for both modes so template and accepted counts
/// surfaces can never contradict each other.
fn counts_clause(prep: &PrepBundle, findings: &[Finding]) -> String {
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

/// Template summary; `degraded` renders incomplete-review
/// wording and `drops` is the resolution drop-reason histogram.
pub fn build_summary(
    prep: &PrepBundle,
    findings: &[Finding],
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

/// Single source for the producer and the sticky strip that
/// removes it, so the two stay in lockstep.
pub(crate) fn degraded_paragraph(bare_note: &str) -> String {
    format!("**Incomplete review:** {bare_note}\n\n")
}

/// Provenance wording must not depend on the synthesis path.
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

/// Template provenance blocks, each leading with a blank line
/// so paragraphs separate uniformly in both compositions.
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

/// Single classification site for the trio: terminal operator
/// faults, infrastructure transport/provider faults, worker
/// faults otherwise. `Cancelled` falls to worker (total match).
fn lane_failure_class(error: &CaduceusError) -> &'static str {
    match error {
        CaduceusError::Config(_) => "terminal",
        CaduceusError::ConfigMissingSection { .. } => "terminal",
        CaduceusError::Http(_) => "infrastructure",
        // Mirrors scheduler classification so wire and tick
        // routing agree. Scoped to lane-realistic variants;
        // pre-lane variants keep historical classes elsewhere.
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
        // Deterministic per prompt/model; wire must agree.
        CaduceusError::ModelRefusal { .. } => "terminal",
        _ => "worker",
    }
}

/// Lane-ordered wire records, failures only, at the imported
/// cap. Scrubbed before 512B truncation so a straddling
/// credential leaves no residue; panic payloads never rebuilt.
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

/// One tool-less `Low` attempt on the primary model. Gated
/// findings travel in the untrusted fence; no diet enters.
pub const SYNTH_INSTRUCTION: &str = "You are the synthesis stage of a code-review daemon. \
Write 1 to 2 warm, concise executive sentences summarizing the overall takeaway of the \
gated findings listed in the untrusted block below. Do not re-list individual findings \
as bullets, do not repeat counts or invent new findings (finding cards and counts are \
rendered separately), and do not use em-dashes (use a plain hyphen '-' if needed). \
Call no tools. Reply with plain prose only.";

/// Cap on the rendered body; see [`build_synth_input`].
pub const MAX_SYNTH_INPUT_BYTES: usize = 32 * 1024;
/// Oversize replies fall back whole, never truncate-and-publish.
pub const MAX_SYNTH_OUTPUT_BYTES: usize = 4096;

/// Closed outcome tag set; unit variants only, so no marker,
/// snippet, or error text can ride the tag.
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

/// `accepted_text` is `Some` only when accepted. `attempts`
/// is 0 for no-call, 1 for a launched call, 2 after one resend;
/// `model` is stamped iff a call completed, never configured.
#[derive(Debug)]
pub struct SynthStageResult {
    pub accepted_text: Option<String>,
    pub outcome: SynthOutcome,
    pub attempts: u32,
    pub model: Option<String>,
    pub usage: Option<TokenUsage>,
}

impl SynthStageResult {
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

/// One gated finding as a synth input line. Bodies, snippets,
/// remediations, and rationales never enter synth input.
fn synth_finding_line(finding: &Finding) -> String {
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
        "- {severity} {} confidence={} at {location}{verifier} - {}",
        category_wire_name(finding.category),
        finding.confidence,
        finding.title
    )
}

/// Gated findings only, suggestions last, in one untrusted
/// fence. Tail-drop removes whole lines and records an exact
/// omitted count; never a mid-line cut.
pub fn build_synth_input(findings: &[Finding], secret: Option<&str>) -> String {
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

/// Rejects provisional-marker text, HTML-comment openers, and
/// fence-shaped lines (backtick or tilde, including 6+ runs).
/// Shape only; the match is never echoed.
fn synth_reply_has_forbidden_shape(text: &str) -> bool {
    text.contains("<!--")
        || text.contains("Provisional: no verifier yet")
        || text.lines().any(fence_shaped)
}

/// Strips leading whitespace and blockquote/list markers so
/// indented or quoted fences trip the gate. Unlimited trim
/// overreach is safe: worst case is a template fallback.
fn fence_shaped(line: &str) -> bool {
    let mut t = line.trim_start_matches([' ', '\t']);
    while let Some(rest) = t.strip_prefix(|c| matches!(c, '>' | '-' | '*' | '+')) {
        t = rest.trim_start_matches([' ', '\t']);
    }
    t.starts_with("```") || t.starts_with("~~~")
}

/// Back-compat entry point: synth with
/// no wall-clock deadline. Prefer `run_synth_with_deadline`
/// when a deadline is in force.
pub async fn run_synth<C: ChatClient>(
    client: &C,
    model: &str,
    findings: &[Finding],
    secret: Option<&str>,
    voice_cfg: &Config,
    cancel: Option<CancellationToken>,
) -> CaduceusResult<SynthStageResult> {
    run_synth_with_deadline(client, model, findings, secret, voice_cfg, cancel, None).await
}

/// Resends exactly once on a transient provider failure;
/// refusals and deterministic errors never resend. Only
/// `Cancelled` propagates; stray `tool_calls` reject whole.
/// Sends race the wall-clock `deadline` via the finder's
/// `complete_with_deadline`: a deadline abort mid-send is
/// a launch failure — F1 template, no resend past it. The
/// caller owns the F5/F6 pre-launch short-circuits.
pub async fn run_synth_with_deadline<C: ChatClient>(
    client: &C,
    model: &str,
    findings: &[Finding],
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
    request.max_tokens = Some(SYNTH_MAX_OUTPUT_TOKENS);
    // Exactly one resend after a transient provider failure,
    // so a recovering gateway does not cost the run its summary.
    // Deterministic errors and refusals template at once.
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
    // Refusal before every content gate: refusal prose must
    // never publish as the summary.
    if response.refusal_reason().is_some() {
        return Ok(SynthStageResult::fallback(
            SynthOutcome::FallbackRefused,
            reported_model,
            usage,
            launched,
        ));
    }
    // Stray tool calls reject the whole reply before content.
    if !response.tool_calls.is_empty() {
        return Ok(SynthStageResult::fallback(
            SynthOutcome::FallbackF8,
            reported_model,
            usage,
            launched,
        ));
    }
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
    // Reject over-cap input before the unbounded scrub scan.
    if trimmed.len() > MAX_SYNTH_OUTPUT_BYTES {
        return Ok(SynthStageResult::fallback(
            SynthOutcome::FallbackF3,
            reported_model,
            usage,
            launched,
        ));
    }
    // Scrub uncapped for the gate: a capped scrub would hide
    // over-cap expansion. Over-cap replies must fall back.
    // The scrubbed text is the only text that may publish.
    let scrubbed = scrub_blob_field_capped(trimmed, secret, usize::MAX);
    // Scrubbing must never grow a publishable reply past cap.
    if scrubbed.len() > MAX_SYNTH_OUTPUT_BYTES {
        return Ok(SynthStageResult::fallback(
            SynthOutcome::FallbackF3,
            reported_model,
            usage,
            launched,
        ));
    }
    // Voice gate is never bypassed; its `found` never ships.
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

/// Counts line byte-exact in both modes, from counted facts,
/// never parsed from synth text. The caller appends the
/// ceiling line on the fallback path only (ceiling means no
/// call, so accepted summaries never carry it).
pub fn build_footer(prep: &PrepBundle, findings: &[Finding]) -> String {
    counts_clause(prep, findings)
}

/// Model text with template provenance: prefixes above the
/// footer, coverage and drops below. A clean run renders
/// exactly `{text}\n\n{footer}`.
#[allow(clippy::too_many_arguments)]
pub fn build_accepted_summary(
    text: &str,
    prep: &PrepBundle,
    findings: &[Finding],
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

/// Token legs are `None` when absent or unreported; USD legs
/// are `Some` only on recorded judged spend; tool-call legs
/// are `Some` iff the stage ran and every response carried a
/// usage row (any blind response drops the leg rather than
/// undercounting).
#[derive(Debug)]
pub struct StageLegs {
    pub finder_usage: Option<TokenUsage>,
    pub verifier_usage: Option<TokenUsage>,
    pub synth_usage: Option<TokenUsage>,
    pub finder_usd_micro: Option<u64>,
    pub verifier_usd_micro: Option<u64>,
    pub synth_usd_micro: Option<u64>,
    pub finder_tool_calls: Option<u64>,
    pub verifier_tool_calls: Option<u64>,
    pub synth_tool_calls: Option<u64>,
}

/// Sums per-response `tool_calls` across one stage's
/// responses; returns `None` when the stage did not run or
/// any response was blind (`None` usage), so a stage leg
/// never renders a subset count known to undercount.
fn stage_tool_calls(responses: &[Option<TokenUsage>]) -> Option<u64> {
    if responses.is_empty() || responses.iter().any(Option::is_none) {
        return None;
    }
    Some(
        responses
            .iter()
            .flatten()
            .map(|u| u64::from(u.tool_calls))
            .fold(0u64, u64::saturating_add),
    )
}

/// Per-field sums, with a subset-sum total dropped: a total
/// from only some reporting calls would undercount the parts.
/// Dropping it renders fuller parts with a partial (`≥`)
/// qualifier; blind total-only calls then leave the parts.
/// Total-only survives when every reporting call reported one.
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
        // Shared aggregation resets `cache_read` for pooled
        // callers, so per-stage cached sums fold in here.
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

/// Builds [`StageLegs`] from each stage's responses and judged
/// totals; `synth_response` is the guarded single synth usage.
pub fn stage_legs(
    finder_responses: &[Option<TokenUsage>],
    verifier_responses: &[Option<TokenUsage>],
    synth_response: Option<&TokenUsage>,
    finder_usd_micro: u64,
    verifier_usd_micro: u64,
    synth_usd_micro: u64,
) -> StageLegs {
    let synth_slice = synth_response.cloned().map(Some);
    let synth_responses = synth_slice.as_slice();
    StageLegs {
        finder_usage: stage_usage(finder_responses),
        verifier_usage: stage_usage(verifier_responses),
        synth_usage: stage_usage(synth_responses),
        finder_usd_micro: (finder_usd_micro > 0).then_some(finder_usd_micro),
        verifier_usd_micro: (verifier_usd_micro > 0).then_some(verifier_usd_micro),
        synth_usd_micro: (synth_usd_micro > 0).then_some(synth_usd_micro),
        finder_tool_calls: stage_tool_calls(finder_responses),
        verifier_tool_calls: stage_tool_calls(verifier_responses),
        synth_tool_calls: stage_tool_calls(synth_responses),
    }
}

/// Assembles native-run meta. Models are reported when
/// available, else requested; `rubric_version` is stamped iff
/// `gate_entered`, so stamp-without-flag is unrepresentable.
/// `synth_model` is set iff a synth call completed.
/// `degraded_reason` must be pre-scrubbed; see [`scrub_blob_field`].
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
    usd_unavailable_n: u32,
    billed_equiv_tokens: Option<u64>,
    billed_equiv_incomplete_n: u32,
    counted_face_tokens: Option<u64>,
    weighted_charged_tokens: Option<u64>,
    cached_read_tokens: u64,
    cached_read_incomplete_n: u32,
    stage_legs: StageLegs,
) -> RunMeta {
    RunMeta {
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
        usd_unavailable_n,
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
        finder_tool_calls: stage_legs.finder_tool_calls,
        verifier_tool_calls: stage_legs.verifier_tool_calls,
        synth_tool_calls: stage_legs.synth_tool_calls,
        gate_mode: None,
        coverage: None,
    }
}
