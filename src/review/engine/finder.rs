//! Single-finder prompt, candidate decode, and evidence resolution.
//! Trust: system message trusted; prep untrusted (fenced, escaped,
//! scrubbed, secret-redacted); snippets minted daemon-side from
//! tool-served lines.

use std::collections::HashMap;
use std::time::Instant;

use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use super::dedupe::severity_rank;
use super::lanes::{LaneDef, MAX_FINDINGS_PER_LANE};
use super::prep::PrepBundle;
use super::static_analysis::redact_all_credential_patterns;
use super::synth::{scrub_blob_field_capped, truncate_bytes};
use super::tools::RepoTools;
use crate::github::client::voice::{check_voice_or_error, VoiceChannel};
use crate::infra::config::Config;
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::llm::client::{redact_secret_value, ChatClient};
use crate::llm::types::{ChatMessage, ChatRequest, ChatResponse, ReasoningEffort, ResponseFormat};
use crate::review::packs::CORE_PACK;
use crate::review::{
    category_wire_name, finding_fingerprint, Category, Evidence, Finding, Repro, ReproKind,
    Severity, MAX_FINDING_BODY_BYTES, MAX_FINDING_REMEDIATION_BYTES, MAX_FINDING_TITLE_BYTES,
    MAX_MODEL_NAME_BYTES, MAX_REPRO_DETAIL_BYTES, MAX_SYMBOL_BYTES,
};

/// Output-token cap for finder stage requests (single-shot, tool loop,
/// and forced-final emission).
pub const FINDER_MAX_OUTPUT_TOKENS: u32 = 16_384;
/// Default context window assumed when discovery finds none and no
/// override is configured.
pub const DEFAULT_CONTEXT_WINDOW_TOKENS: u64 = 200_000;
/// Prompt-token headroom reserved alongside [`FINDER_MAX_OUTPUT_TOKENS`]
/// for framing and tokenizer drift.
pub const PROMPT_SAFETY_MARGIN_TOKENS: u64 = 8_192;
/// Minimum context window tokens reserved for output and safety margin;
/// non-zero discovered or configured windows must exceed this value.
pub const MIN_RESERVED_CONTEXT_WINDOW_TOKENS: u64 =
    FINDER_MAX_OUTPUT_TOKENS as u64 + PROMPT_SAFETY_MARGIN_TOKENS;
/// Default effective prompt-token limit for a 200k-class model
/// (`200_000 - 16_384 - 8_192 = 175_424`).
pub const DEFAULT_MAX_PROMPT_TOKENS: u64 =
    DEFAULT_CONTEXT_WINDOW_TOKENS - MIN_RESERVED_CONTEXT_WINDOW_TOKENS;
/// Conservative bytes-per-token conversion for prompt byte budgets.
pub const PROMPT_BYTES_PER_TOKEN: usize = 3;
/// Hard prompt budget; tail file sections drop first.
pub const MAX_PROMPT_BYTES: usize = 2 * 1024 * 1024;
/// Large-diff prime trim budget: file diffs ride verbatim only up
/// to this cumulative budget; later files stub.
pub const PRIME_TRIM_BUDGET_BYTES: usize = 256 * 1024;

/// Effective prompt-token limit for a known model context window.
pub const fn effective_prompt_limit(context_window_tokens: u64) -> u64 {
    context_window_tokens
        .saturating_sub(FINDER_MAX_OUTPUT_TOKENS as u64)
        .saturating_sub(PROMPT_SAFETY_MARGIN_TOKENS)
}

/// Turn-1 prime diff byte cap: `min(PRIME_TRIM_BUDGET_BYTES, 40% of limit * 3)`.
/// A zero `max_prompt_tokens` disables proportional clamping.
pub const fn effective_prime_trim_budget_bytes(max_prompt_tokens: u64) -> usize {
    if max_prompt_tokens == 0 {
        return PRIME_TRIM_BUDGET_BYTES;
    }
    let proportional = (max_prompt_tokens as u128) * (PROMPT_BYTES_PER_TOKEN as u128) * 40 / 100;
    let clamped = if proportional > usize::MAX as u128 {
        usize::MAX
    } else {
        proportional as usize
    };
    if clamped < PRIME_TRIM_BUDGET_BYTES {
        clamped
    } else {
        PRIME_TRIM_BUDGET_BYTES
    }
}

/// Cumulative verbatim tool-history byte cap: `min(bucket, 45% of limit * 3)`.
/// A zero `max_prompt_tokens` disables proportional clamping.
pub const fn effective_diet_retain_bytes(
    bucket_diet_retain_bytes: usize,
    max_prompt_tokens: u64,
) -> usize {
    if max_prompt_tokens == 0 {
        return bucket_diet_retain_bytes;
    }
    let proportional = (max_prompt_tokens as u128) * (PROMPT_BYTES_PER_TOKEN as u128) * 45 / 100;
    let clamped = if proportional > usize::MAX as u128 {
        usize::MAX
    } else {
        proportional as usize
    };
    if clamped < bucket_diet_retain_bytes {
        clamped
    } else {
        bucket_diet_retain_bytes
    }
}
/// Candidates examined by evidence resolution per response:
/// presorted prefix; the rest count as over-cap before mirror reads.
pub const MAX_CANDIDATES_PRE_RESOLUTION: usize = 100;
/// Widest evidence span resolved per citation: a model `line_end`
/// cannot widen one resolution into whole-blob materialisation.
pub const MAX_EVIDENCE_SPAN_LINES: u32 = 64;
const MAX_META_BLOCK_BYTES: usize = 64 * 1024;
pub(crate) const MAX_REPAIR_NOTE_BYTES: usize = 2048;
pub(crate) const MAX_REPAIR_ECHO_BYTES: usize = 256 * 1024;

/// Echo of a failed finder reply for a repair retry: scrubbed
/// (name, secret-value, credential-pattern) then bounded at
/// [`MAX_REPAIR_ECHO_BYTES`] with an explicit omission marker.
/// Scrub precedes the bound so a credential straddling the cap
/// cannot leak residue. One helper for every repair site
/// (single-shot and loop) so the semantics cannot drift.
pub(crate) fn repair_echo(content: &str, secret: Option<&str>) -> String {
    let scrubbed = scrub_blob_field_capped(content, secret, usize::MAX);
    if scrubbed.len() <= MAX_REPAIR_ECHO_BYTES {
        return scrubbed;
    }
    let head = truncate_bytes(&scrubbed, MAX_REPAIR_ECHO_BYTES);
    let omitted = scrubbed.len() - head.len();
    format!(
        "{head}\n[... {omitted} bytes omitted (echo truncated at {} KiB) ...]",
        MAX_REPAIR_ECHO_BYTES / 1024
    )
}

pub const DROP_INVALID: &str = "invalid_candidate";
pub const DROP_UNRESOLVED: &str = "unresolved_evidence";
pub const DROP_VOICE: &str = "voice_rejected";
pub const DROP_OVER_CAP: &str = "over_cap";
/// Candidate whose category belongs to a different lane: dropped
/// before caps, voice, and mirror resolution.
pub const DROP_OFF_LANE: &str = "off_lane_category";

/// One dropped candidate. `count` is 1 per labelled drop; an
/// aggregate entry carries the excess so the histogram total is exact.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapturedDrop {
    pub reason: &'static str,
    pub label: String,
    pub count: u64,
    pub source_finder: Option<String>,
    pub severity: Option<Severity>,
    pub category: Option<String>,
    pub confidence: Option<u8>,
    pub path: Option<String>,
    pub line: Option<u32>,
}

impl CapturedDrop {
    pub fn minimal(reason: &'static str, label: String, count: u64) -> Self {
        Self {
            reason,
            label,
            count,
            source_finder: None,
            severity: None,
            category: None,
            confidence: None,
            path: None,
            line: None,
        }
    }
}

fn drop_from_candidate(
    reason: &'static str,
    label: String,
    cand: &Candidate,
    lane: &LaneDef,
) -> CapturedDrop {
    let path = cand
        .path
        .as_deref()
        .or_else(|| cand.evidence.first().map(|ev| ev.path.as_str()))
        .map(redact_all_credential_patterns);
    let line = cand
        .line
        .or_else(|| cand.evidence.first().map(|ev| ev.line_start));
    CapturedDrop {
        reason,
        label,
        count: 1,
        source_finder: Some(lane.id.to_string()),
        severity: Some(cand.severity),
        category: Some(category_wire_name(cand.category).to_string()),
        confidence: Some(cand.confidence),
        path,
        line,
    }
}

pub(crate) fn drop_from_capture(reason: &'static str, capture: &CandidateCapture) -> CapturedDrop {
    CapturedDrop {
        reason,
        label: drop_label(&capture.finding.title),
        count: 1,
        source_finder: Some(capture.finding.source_finder.clone()),
        severity: Some(capture.finding.severity),
        category: Some(category_wire_name(capture.finding.category).to_string()),
        confidence: Some(capture.finder_confidence),
        path: capture.finding.path.clone(),
        line: capture.finding.line,
    }
}

/// A validated candidate as captured pre-gate: finding plus derivation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CandidateCapture {
    pub finding: Finding,
    pub proposed_severity: Severity,
    pub finder_confidence: u8,
    pub evidence_resolved: bool,
    /// True when a capped-category (`style|docs|tests|other`) proposal was downgraded.
    pub downgraded: bool,
}

/// Why a finder lane's tool loop ended: set explicitly at each
/// break site, never parsed from the degraded-reason string.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LoopBreakReason {
    #[default]
    Clean,
    Rounds,
    Calls,
    ToolBytes,
    Tokens,
    Deadline,
    Decode,
    NoProgressStrikes,
    /// One pair's total occurrences reached the cap.
    NoProgressOccurrence,
    /// Consecutive rounds with no new evidence reached the
    /// stagnation limit.
    NoProgressStagnation,
    /// The pool, not this lane's wall, bound the run.
    Pool,
    /// Projected or observed prompt tokens would exceed the model context limit.
    ContextWindow,
}

impl LoopBreakReason {
    pub fn as_str(self) -> &'static str {
        match self {
            LoopBreakReason::Clean => "clean",
            LoopBreakReason::Rounds => "rounds",
            LoopBreakReason::Calls => "calls",
            LoopBreakReason::ToolBytes => "tool_bytes",
            LoopBreakReason::Tokens => "tokens",
            LoopBreakReason::Deadline => "deadline",
            LoopBreakReason::Decode => "decode",
            LoopBreakReason::NoProgressStrikes => "no_progress_strikes",
            LoopBreakReason::NoProgressOccurrence => "no_progress_occurrence",
            LoopBreakReason::NoProgressStagnation => "no_progress_stagnation",
            LoopBreakReason::Pool => "pool",
            LoopBreakReason::ContextWindow => "context_window",
        }
    }
}

/// How the lane responded to the stall nudge (first free round after firing).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StallNudgeOutcome {
    #[default]
    NotFired,
    CompliedNewEvidence,
    RepeatedAgain,
    FindingsEmitted,
    LaneEndedOther,
}

/// Per-lane finder-loop aggregates: counters tapped from
/// `run_finder_loop` locals. No model text except `paths_read`;
/// the capture wire row stays counts-only.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FinderLoopStats {
    /// Prompt-sending iterations (repair rounds included; pre-send breaks excluded).
    pub rounds_run: u32,
    pub executed_calls: u32,
    pub stubbed_calls: u32,
    pub break_reason: LoopBreakReason,
    pub first_repeat_round: Option<u32>,
    pub first_strike_round: Option<u32>,
    pub repeat_pairs_distinct: u32,
    pub repeat_events_total: u32,
    pub max_pair_occurrences: u32,
    /// Cumulative strikes (live count resets on growth; total does not).
    pub strikes_earned_total: u32,
    pub stall_nudge_fired: bool,
    pub stall_nudge_outcome: StallNudgeOutcome,
    pub diet_excuses_taken: u32,
    pub evidence_keys_distinct: u32,
    pub paths_read_distinct: u32,
    /// Distinct paths served, sorted; internal only (wire row counts-only).
    pub paths_read: Vec<String>,
    /// Turn-1 paths whose full diff (or deleted-file) section survived
    /// the final prompt ceiling slice. Internal; capture stays counts-only.
    pub prompt_visible_paths: Vec<String>,
    /// Distinct hit-bearing search patterns served; patterns never stored.
    pub searches_with_hits_distinct: u32,
    /// Executed calls whose result errored or recorded no evidence.
    pub results_empty_or_error: u32,
    /// Executed calls whose result was truncated by a tool cap.
    pub results_truncated: u32,
    /// Repeated tool calls replaced with a duplicate-read stub pointing
    /// to an earlier verbatim serve.
    pub duplicate_reads_stubbed: u32,
    pub token_nudge_50_fired: bool,
    pub token_nudge_80_fired: bool,
    /// One-shot ~80% prompt-window wrap-up nudge fired.
    pub context_window_nudge_fired: bool,
    /// The shared-pool 75% nudge fired for this lane.
    pub pool_nudge_fired: bool,
    /// Token-keyed coverage inventory nudges fired
    /// for this lane at 35% / 65% of the lane token ceiling.
    pub coverage_token_nudge_35_fired: bool,
    pub coverage_token_nudge_65_fired: bool,
    /// The saturation-aware clean-exit guard refused
    /// a first volunteer for this lane.
    pub saturation_guard_fired: bool,
    pub final_pass_ran: bool,
    pub forced_final_fallback_used: bool,
    /// Final-pass completion tokens, present only when a final response was received.
    pub final_pass_completion_tokens: Option<u32>,
    /// Peak observed prompt tokens reported across sends in this lane; `0` if unreported.
    pub peak_prompt_tokens: u64,
    /// Summed tool/model wall and batch-saving numerator; `Some(0)`
    /// on single-shot lanes, `None` only on pre-stamp rows.
    pub tool_exec_ms: Option<u64>,
    pub model_send_ms: Option<u64>,
    pub batch_saving_ms: Option<u64>,
    pub tool_rounds: u32,
    /// Widest tool-call vector observed on a tool round.
    pub max_batch_width: u32,
    /// Sha256 hex over core pack + lane-focus segment + schema
    /// section exactly as assembled; operator instruction
    /// excluded. Empty on synthetic rows that never built a prime.
    pub system_message_sha256: String,
}

#[derive(Clone, Debug)]
pub struct FinderOutcome {
    pub captures: Vec<CandidateCapture>,
    pub drops: Vec<CapturedDrop>,
    pub usage_responses: Vec<Option<crate::review::TokenUsage>>,
    pub model_used: String,
    pub tool_calls: u32,
    pub degraded: Option<String>,
    /// Per-item decode failures in the parse that produced this outcome.
    pub suspect_decode_failures: u32,
    /// `Some` for every launched lane; `None` only on synthetic/test outcomes.
    pub loop_stats: Option<FinderLoopStats>,
}

impl FinderOutcome {
    pub fn drop_histogram(&self) -> Vec<(String, u64)> {
        let mut counts: Vec<(String, u64)> = Vec::new();
        for drop in &self.drops {
            match counts.iter_mut().find(|(r, _)| r == drop.reason) {
                Some((_, n)) => *n += drop.count,
                None => counts.push((drop.reason.to_string(), drop.count)),
            }
        }
        counts.sort_by(|a, b| a.0.cmp(&b.0));
        counts
    }

    pub fn findings(&self) -> Vec<Finding> {
        self.captures.iter().map(|c| c.finding.clone()).collect()
    }
}

#[derive(Clone)]
pub struct FinderInputs<'a> {
    pub voice_cfg: &'a Config,
    /// LLM API key for egress redaction; never rendered by `Debug`.
    pub secret: Option<String>,
    pub cancel: Option<CancellationToken>,
    /// Operator instruction, fence-escaped in the trusted zone after the packs.
    pub instruction: Option<String>,
    /// Wall-clock deadline for evidence resolution and send racing;
    /// `None` = unbounded.
    pub deadline: Option<Instant>,
    /// Leg weights: finder-lane spend weighted at pool/wall ratios.
    pub leg_weights: super::r#loop::LegWeights,
}

impl std::fmt::Debug for FinderInputs<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FinderInputs")
            .field("secret", &self.secret.as_ref().map(|_| "<redacted>"))
            .field("cancel", &self.cancel.is_some())
            .field("instruction", &self.instruction.as_ref().map(|i| i.len()))
            .field("deadline", &self.deadline)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CandidateDoc {
    // Raw items: the root decodes strictly, then each item decodes
    // individually so one malformed candidate cannot reject the whole
    // document. `RawValue` keeps exact item text for per-item strictness.
    findings: Vec<Box<serde_json::value::RawValue>>,
}

/// Decoded candidates, counted decode drops, and the raw item
/// count (the "had candidates" signal; malformed items count as attempted).
pub(crate) struct ParsedCandidates {
    pub candidates: Vec<Candidate>,
    pub drops: Vec<CapturedDrop>,
    pub item_count: usize,
    /// Per-item decode failures; root faults error instead and
    /// never reach this counter.
    pub suspect_decode_failures: u32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Candidate {
    severity: Severity,
    category: Category,
    confidence: u8,
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    line: Option<u32>,
    #[serde(default)]
    line_end: Option<u32>,
    #[serde(default)]
    symbol: Option<String>,
    #[serde(default)]
    evidence: Vec<CandidateRef>,
    #[serde(default)]
    repro: Option<CandidateRepro>,
    #[serde(default)]
    remediation: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CandidateRef {
    path: String,
    line_start: u32,
    #[serde(default)]
    line_end: Option<u32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CandidateRepro {
    kind: String,
    #[serde(default)]
    detail: String,
}

fn repro_kind(kind: &str) -> Option<ReproKind> {
    match kind {
        "test" => Some(ReproKind::Test),
        "command" => Some(ReproKind::Command),
        "scenario" => Some(ReproKind::Scenario),
        "none" => Some(ReproKind::None),
        _ => None,
    }
}

/// Drop label: credential-redacted, control-flattened, 80-byte bounded.
/// Labels reach repair prompts, so they are minted like every other
/// republication surface.
pub(crate) fn drop_label(title: &str) -> String {
    let redacted = redact_all_credential_patterns(title);
    let flattened: String = redacted
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    truncate_bytes(flattened.trim(), 80)
}

/// Label for a decode-dropped item: its title via `drop_label`,
/// else a placeholder. Lenient reparse is last-wins for duplicate
/// `title` keys (diagnostic-only; labels are redacted and bounded).
fn undecodable_label(raw: &str) -> String {
    let title = serde_json::from_str::<serde_json::Value>(raw)
        .ok()
        .and_then(|v| {
            v.get("title")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        });
    match title {
        Some(t) => {
            let label = drop_label(&t);
            if label.is_empty() {
                "(undecodable candidate)".to_string()
            } else {
                label
            }
        }
        None => "(undecodable candidate)".to_string(),
    }
}

/// Per-item decode accounting: decodable items collect; failures
/// become counted drops with bounded labelled enumeration. Excess
/// folds into one aggregate so the histogram total stays exact
/// while the drops vec stays bounded.
#[derive(Default)]
struct ItemAccount {
    candidates: Vec<Candidate>,
    drops: Vec<CapturedDrop>,
    labelled: usize,
    excess: u64,
    suspect_decode_failures: u32,
}

impl ItemAccount {
    fn reserve(&mut self, item_count: usize) {
        // Cap preallocation: an adversarial reply with ~10^5 tiny items
        // would otherwise transiently allocate ~200 MB of slots.
        self.candidates = Vec::with_capacity(item_count.min(MAX_CANDIDATES_PRE_RESOLUTION));
    }

    fn push(&mut self, raw: &str) {
        match serde_json::from_str::<Candidate>(raw) {
            Ok(cand) => self.candidates.push(cand),
            Err(_) => {
                self.suspect_decode_failures = self.suspect_decode_failures.saturating_add(1);
                if self.labelled < MAX_CANDIDATES_PRE_RESOLUTION {
                    self.drops.push(CapturedDrop::minimal(
                        DROP_INVALID,
                        undecodable_label(raw),
                        1,
                    ));
                    self.labelled += 1;
                } else {
                    self.excess = self.excess.saturating_add(1);
                }
            }
        }
    }

    fn finish(mut self) -> (Vec<Candidate>, Vec<CapturedDrop>, u32) {
        if self.excess > 0 {
            // Aggregate first: repair-note truncation keeps the head of the
            // join, so the total survives the byte cap.
            self.drops.insert(
                0,
                CapturedDrop::minimal(
                    DROP_INVALID,
                    format!("(+{} more undecodable candidates)", self.excess),
                    self.excess,
                ),
            );
        }
        (self.candidates, self.drops, self.suspect_decode_failures)
    }
}

/// Strip an optional markdown fence, then parse the candidate
/// document: the root must decode strictly, but each item decodes
/// individually; failures become counted drops. On strict-root
/// failure, recovery admits only a sole-key `findings` object with
/// at least one decodable item; every other root fault errors.
pub(crate) fn parse_candidates(content: &str) -> Result<ParsedCandidates, String> {
    let trimmed = content.trim();
    let unfenced = match trimmed.strip_prefix("```") {
        Some(rest) => {
            let body = rest.strip_prefix("json").unwrap_or(rest);
            body.strip_suffix("```").unwrap_or(body).trim()
        }
        None => trimmed,
    };
    let mut account = ItemAccount::default();
    let item_count = match serde_json::from_str::<CandidateDoc>(unfenced) {
        Ok(doc) => {
            account.reserve(doc.findings.len());
            for raw in &doc.findings {
                account.push(raw.get());
            }
            doc.findings.len()
        }
        Err(strict_err) => {
            let strict_msg = truncate_bytes(&format!("invalid findings JSON: {strict_err}"), 512);
            let Some(slices) = recover_item_slices(unfenced) else {
                return Err(strict_msg);
            };
            account.reserve(slices.len());
            for slice in &slices {
                account.push(slice);
            }
            if account.candidates.is_empty() {
                return Err(strict_msg);
            }
            slices.len()
        }
    };
    let (candidates, drops, suspect_decode_failures) = account.finish();
    Ok(ParsedCandidates {
        candidates,
        drops,
        item_count,
        suspect_decode_failures,
    })
}

fn recover_skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\r' | b'\n') {
        i += 1;
    }
    i
}

fn recover_scan_string(bytes: &[u8], mut i: usize) -> Option<(std::ops::Range<usize>, usize)> {
    let start = i + 1;
    i += 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'"' => return Some((start..i, i + 1)),
            _ => i += 1,
        }
    }
    None
}

/// Skip one loosely scanned value extent; only the extent matters.
fn recover_skip_value(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = recover_skip_ws(bytes, start);
    match *bytes.get(i)? {
        b'"' => recover_scan_string(bytes, i).map(|(_, next)| next),
        b'{' | b'[' => {
            let mut depth = 0usize;
            let mut in_string = false;
            let mut escaped = false;
            while i < bytes.len() {
                let b = bytes[i];
                if in_string {
                    if escaped {
                        escaped = false;
                    } else if b == b'\\' {
                        escaped = true;
                    } else if b == b'"' {
                        in_string = false;
                    }
                } else {
                    match b {
                        b'"' => in_string = true,
                        b'{' | b'[' => depth += 1,
                        b'}' | b']' => {
                            depth -= 1;
                            if depth == 0 {
                                return Some(i + 1);
                            }
                        }
                        _ => {}
                    }
                }
                i += 1;
            }
            None
        }
        _ => {
            while i < bytes.len()
                && !matches!(bytes[i], b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n')
            {
                i += 1;
            }
            Some(i)
        }
    }
}

/// Split one `findings` array into item texts by top-level commas.
/// EOF-truncated arrays still yield items; empty items are skipped.
fn recover_scan_items(text: &str, start: usize) -> Option<(Vec<&str>, usize)> {
    fn push_slice<'a>(slices: &mut Vec<&'a str>, text: &'a str, range: std::ops::Range<usize>) {
        let slice = text[range].trim();
        if !slice.is_empty() {
            slices.push(slice);
        }
    }
    let bytes = text.as_bytes();
    let mut slices = Vec::new();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    let mut item_start: Option<usize> = None;
    let mut i = start + 1;
    while i < bytes.len() {
        let b = bytes[i];
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'"' => {
                in_string = true;
                item_start.get_or_insert(i);
            }
            b'{' | b'[' => {
                depth += 1;
                item_start.get_or_insert(i);
            }
            b'}' => {
                if depth == 0 {
                    return None;
                }
                depth -= 1;
            }
            b']' => {
                if depth == 0 {
                    if let Some(s) = item_start.take() {
                        push_slice(&mut slices, text, s..i);
                    }
                    return Some((slices, i + 1));
                }
                depth -= 1;
            }
            b',' if depth == 0 => {
                if let Some(s) = item_start.take() {
                    push_slice(&mut slices, text, s..i);
                }
            }
            _ => {
                if !b.is_ascii_whitespace() {
                    item_start.get_or_insert(i);
                }
            }
        }
        i += 1;
    }
    if let Some(s) = item_start.take() {
        push_slice(&mut slices, text, s..bytes.len());
    }
    Some((slices, bytes.len()))
}

/// Bounded syntax-fault recovery: linear scans only. Succeeds only
/// for a sole depth-1 `findings` array key; the caller decodes each
/// item text through the shared accounting path.
fn recover_item_slices(text: &str) -> Option<Vec<&str>> {
    let bytes = text.as_bytes();
    let mut i = recover_skip_ws(bytes, 0);
    if bytes.get(i) != Some(&b'{') {
        return None;
    }
    i += 1;
    let mut keys: Vec<&str> = Vec::new();
    let mut slices: Option<Vec<&str>> = None;
    loop {
        i = recover_skip_ws(bytes, i);
        match bytes.get(i) {
            Some(b'}') => {
                i += 1;
                break;
            }
            None => break,
            Some(b'"') => {
                let (range, next) = recover_scan_string(bytes, i)?;
                let key = &text[range];
                i = recover_skip_ws(bytes, next);
                if bytes.get(i) != Some(&b':') {
                    return None;
                }
                i += 1;
                keys.push(key);
                if key == "findings" {
                    if slices.is_some() {
                        return None;
                    }
                    i = recover_skip_ws(bytes, i);
                    if bytes.get(i) != Some(&b'[') {
                        return None;
                    }
                    let (found, next) = recover_scan_items(text, i)?;
                    slices = Some(found);
                    i = next;
                } else {
                    i = recover_skip_value(bytes, i)?;
                }
            }
            _ => return None,
        }
        i = recover_skip_ws(bytes, i);
        match bytes.get(i) {
            Some(b',') => {
                i += 1;
            }
            Some(b'}') => {
                i += 1;
                break;
            }
            None => break,
            _ => return None,
        }
    }
    if keys.len() != 1 || keys[0] != "findings" {
        return None;
    }
    if recover_skip_ws(bytes, i) != bytes.len() {
        return None;
    }
    slices
}

const SCHEMA_SECTION: &str = "\n\n## Output schema (trusted)\n\
Reply with exactly one JSON object and nothing else:\n\
{\"findings\": [{\"severity\": \"blocking\"|\"warning\"|\"suggestion\", \
\"category\": \"correctness\"|\"security\"|\"performance\"|\"api_compat\"|\"tests\"|\"docs\"|\"style\"|\"other\", \
\"confidence\": 0-100, \"title\": string, \"body\": string, \
\"path\": string|null, \"line\": number|null, \"line_end\": number|null, \
\"symbol\": string|null, \
\"evidence\": [{\"path\": string, \"line_start\": number, \"line_end\": number|null}], \
\"repro\": {\"kind\": \"test\"|\"command\"|\"scenario\"|\"none\", \"detail\": string}|null, \
\"remediation\": string|null}]}\n\
Evidence entries are pointers only (path + line range inside the diff); \
never invent snippet text.";

// Lane-focus segment as spliced by `build_messages` (single-sourced for the hash).
fn lane_focus_segment(lane: &LaneDef) -> String {
    format!("\n\n## Lane focus\n{}", lane.focus_markdown)
}

// Hex sha256 over concatenated parts (no separators inserted).
fn sha256_hex_parts(parts: &[&str]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part.as_bytes());
    }
    hex::encode(hasher.finalize())
}

/// Sha256 hex over core pack + schema section exactly as assembled
/// in `build_messages`; lane focus and operator instruction excluded.
pub fn system_template_sha256() -> String {
    sha256_hex_parts(&[CORE_PACK.finder_markdown, SCHEMA_SECTION])
}

/// Sha256 hex over core pack + lane-focus segment + schema section
/// exactly as assembled for this lane; operator instruction excluded.
pub fn system_message_sha256(lane: &LaneDef) -> String {
    sha256_hex_parts(&[
        CORE_PACK.finder_markdown,
        &lane_focus_segment(lane),
        SCHEMA_SECTION,
    ])
}

pub(crate) fn untrusted_block(heading: &str, body: &str, secret: Option<&str>) -> String {
    let redacted = redact_secret_value(body, secret);
    let scrubbed = crate::infra::error::scrub(&redacted);
    // Repo-derived sections can carry credential shapes the value/name
    // layers cannot match; this pass is secret-independent (covers OCI no-op).
    let patterned = redact_all_credential_patterns(&scrubbed);
    let fenced = crate::worker::prompt::sanitise_fences(&patterned);
    // Headings embed path text; mask credential shapes there too.
    let heading = redact_all_credential_patterns(heading);
    format!("## Untrusted data: {heading}\n```\n{fenced}\n```")
}

/// Path text for a section heading: controls and backticks never
/// reach the heading (a newline filename would escape the fence).
pub(crate) fn heading_safe_path(path: &str) -> String {
    path.chars()
        .map(|c| if c.is_control() || c == '`' { '?' } else { c })
        .collect()
}

/// Keep the last `cap` bytes at a char boundary; most recent context wins.
fn tail_sample_bytes(text: &str, cap: usize) -> String {
    if text.len() <= cap {
        return text.to_string();
    }
    let mut start = text.len() - cap;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].to_string()
}

/// Prime path class: source (0) first, tests (1), fixture bulk (2).
/// Lockfile/vendor paths never reach prime (prep diverts them).
fn prime_path_class(path: &str) -> u8 {
    // Lowercased once, matching is_test_path/path_priority_class
    // normalisation, so mixed-case fixture dirs demote too.
    if path
        .to_lowercase()
        .split('/')
        .any(|component| component == "fixtures")
    {
        return 2;
    }
    if super::static_analysis::is_test_path(path) {
        return 1;
    }
    0
}

fn prime_trim_range_note(file: &super::prep::ChangedFile) -> String {
    let ranges = super::prep::diff_line_ranges(file);
    let Some(lo) = ranges.iter().map(|(start, _)| *start).min() else {
        return " ".to_string();
    };
    let hi = ranges.iter().map(|(_, end)| *end).max().unwrap_or(lo);
    if lo == hi {
        format!(" lines {lo}; ")
    } else {
        format!(" lines {lo}-{hi}; ")
    }
}

/// Turn-1 file sections that survived intact in the final user
/// message. Stubbed, omitted, and ceiling-sliced sections are absent.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PromptVisibility {
    pub verbatim_paths: Vec<String>,
}

/// Assembled finder prime plus the post-slice visibility manifest.
#[derive(Clone, Debug)]
pub struct FinderPrompt {
    pub messages: Vec<ChatMessage>,
    pub visibility: PromptVisibility,
}

struct FileSectionMark {
    path: String,
    block: String,
    start: usize,
}

/// Build the two finder messages. Effective order: path class,
/// status (deletions last within class), prep order. Under the
/// large-diff trim, files past the budget stub instead of riding verbatim.
/// Visibility is classified after the final `user_budget` ceiling slice.
pub fn build_messages(
    prep: &PrepBundle,
    secret: Option<&str>,
    instruction: Option<&str>,
    lane: &LaneDef,
) -> FinderPrompt {
    build_messages_with_prime_budget(prep, secret, instruction, lane, PRIME_TRIM_BUDGET_BYTES)
}

pub fn build_messages_with_prime_budget(
    prep: &PrepBundle,
    secret: Option<&str>,
    instruction: Option<&str>,
    lane: &LaneDef,
    prime_trim_budget_bytes: usize,
) -> FinderPrompt {
    // Trusted order: core pack, lane focus, operator instruction,
    // schema last; the untrusted zone is lane-identical.
    let mut system = CORE_PACK.finder_markdown.to_string();
    system.push_str(&lane_focus_segment(lane));
    if let Some(instruction) = instruction.filter(|i| !i.trim().is_empty()) {
        let escaped = crate::worker::prompt::sanitise_fences(&truncate_bytes(
            instruction.trim(),
            MAX_META_BLOCK_BYTES,
        ));
        system.push_str(&format!("\n\n## Operator instruction\n```\n{escaped}\n```"));
    }
    system.push_str(SCHEMA_SECTION);

    let mut sections: Vec<String> = Vec::new();
    sections.push(untrusted_block(
        "pull request title",
        &truncate_bytes(&prep.pr_title, MAX_META_BLOCK_BYTES),
        secret,
    ));
    if !prep.pr_body.trim().is_empty() {
        sections.push(untrusted_block(
            "pull request body",
            &truncate_bytes(&prep.pr_body, MAX_META_BLOCK_BYTES),
            secret,
        ));
    }
    if !prep.discussion.trim().is_empty() {
        let tail = tail_sample_bytes(&prep.discussion, MAX_META_BLOCK_BYTES);
        sections.push(untrusted_block("discussion (tail)", &tail, secret));
    }
    if !prep.prior_findings.is_empty() {
        let mut lines = String::new();
        for prior in prep.prior_findings.iter().take(100) {
            lines.push_str(&format!(
                "- {} {} {}: {}\n",
                prior.id,
                match prior.severity {
                    Severity::Blocking => "blocking",
                    Severity::Warning => "warning",
                    Severity::Suggestion => "suggestion",
                },
                prior.path.as_deref().unwrap_or("—"),
                truncate_bytes(&prior.title, 256),
            ));
        }
        sections.push(untrusted_block(
            "prior findings (do not re-report settled items)",
            &lines,
            secret,
        ));
    }
    if !prep.skipped_files.is_empty() {
        sections.push(untrusted_block(
            "skipped files manifest",
            &prep.skip_manifest(),
            secret,
        ));
    }

    let mut files: Vec<&super::prep::ChangedFile> = prep.changed_files.iter().collect();
    files.sort_by_key(|f| u8::from(f.status == 'D'));
    // Active only past the large-diff bucket edges; smaller primes
    // assemble unchanged.
    let prime_trim = prep.changed_files.len() > 15 || prep.reviewable_churn() > 1500;
    if prime_trim {
        // Bulk cannot crowd source out of the verbatim budget; stable,
        // inactive primes stay byte-identical.
        files.sort_by_key(|f| prime_path_class(&f.path));
    }

    let mut user = sections.join("\n\n");
    // The 2 MiB ceiling covers the WHOLE prompt (system rides
    // first): file sections budget against what remains.
    let user_budget = MAX_PROMPT_BYTES.saturating_sub(system.len());
    // Uniform across lanes (the untrusted zone is lane-identical);
    // overflow files stub rather than omit.
    let mut omitted = 0usize;
    let mut stubbed = 0usize;
    let mut diff_bytes = 0usize;
    // Once tripped, every later file stubs too (prep priority order
    // is never inverted by a smaller later file).
    let mut trim_exhausted = false;
    let mut marks: Vec<FileSectionMark> = Vec::new();
    for file in files {
        let heading = format!(
            "diff for {} ({})",
            heading_safe_path(&file.path),
            file.status
        );
        let block = untrusted_block(&heading, &file.diff, secret);
        if prime_trim && (trim_exhausted || diff_bytes + block.len() > prime_trim_budget_bytes) {
            trim_exhausted = true;
            let stub_body = format!(
                "[prime trimmed (large-diff candidate): {} added line(s), {} diff bytes;{}\
use read_file(path, start_line, end_line)/file_diff for the full diff]",
                file.added_lines.len(),
                file.diff.len(),
                prime_trim_range_note(file),
            );
            let stub = untrusted_block(&heading, &stub_body, secret);
            user.push_str("\n\n");
            user.push_str(&stub);
            stubbed += 1;
            continue;
        }
        if user.len() + block.len() + 64 > user_budget {
            omitted += 1;
            continue;
        }
        user.push_str("\n\n");
        let start = user.len();
        let block_len = block.len();
        user.push_str(&block);
        marks.push(FileSectionMark {
            path: file.path.clone(),
            block,
            start,
        });
        diff_bytes += block_len;
    }
    if omitted > 0 {
        user.push_str(&format!(
            "\n\n[{omitted} file section(s) omitted to fit the prompt budget.]"
        ));
    }
    if stubbed > 0 {
        user.push_str(&format!(
            "\n\n[{stubbed} file section(s) trimmed in prime under the large-diff \
             candidate; full diffs remain available via read tools.]"
        ));
    }
    // Enforce the total ceiling regardless of section shape; cut at a
    // fence boundary where possible.
    if user.len() > user_budget {
        // Floor to a char boundary first: the budget byte can land
        // mid-UTF-8, and raw slicing there panicked.
        let mut cut = user_budget.min(user.len());
        while cut > 0 && !user.is_char_boundary(cut) {
            cut -= 1;
        }
        user = match user[..cut].rfind("\n\n## Untrusted data:") {
            Some(pos) => user[..pos].to_string(),
            None => truncate_bytes(&user, cut),
        };
    }

    let mut verbatim_paths = Vec::new();
    for mark in marks {
        let end = mark.start.saturating_add(mark.block.len());
        if end <= user.len() && user.get(mark.start..end) == Some(mark.block.as_str()) {
            verbatim_paths.push(mark.path);
        }
    }

    FinderPrompt {
        messages: vec![ChatMessage::system(system), ChatMessage::user(user)],
        visibility: PromptVisibility { verbatim_paths },
    }
}

// No minimum/maximum anywhere: Anthropic strict schemas reject
// numeric bounds on integer types (HTTP 400); ranges are enforced
// by Rust validation at decode instead.
fn candidate_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "findings": {
                "type": "array",
                "items": {
                    "type": "object",
                    "properties": {
                        "severity": {"type": "string", "enum": ["blocking", "warning", "suggestion"]},
                        "category": {"type": "string", "enum": ["correctness", "security", "performance", "api_compat", "tests", "docs", "style", "other"]},
                        "confidence": {"type": "integer"},
                        "title": {"type": "string"},
                        "body": {"type": "string"},
                        "path": {"type": ["string", "null"]},
                        "line": {"type": ["integer", "null"]},
                        "line_end": {"type": ["integer", "null"]},
                        "symbol": {"type": ["string", "null"]},
                        "evidence": {"type": "array", "items": {
                            "type": "object",
                            "properties": {
                                "path": {"type": "string"},
                                "line_start": {"type": "integer"},
                                "line_end": {"type": ["integer", "null"]}
                            },
                            "required": ["path", "line_start"],
                            "additionalProperties": false
                        }},
                        "repro": {"type": ["object", "null"], "properties": {
                            "kind": {"type": "string", "enum": ["test", "command", "scenario", "none"]},
                            "detail": {"type": "string"}
                        }, "required": ["kind"], "additionalProperties": false},
                        "remediation": {"type": ["string", "null"]}
                    },
                    "required": ["severity", "category", "confidence", "title", "body", "evidence"],
                    "additionalProperties": false
                }
            }
        },
        "required": ["findings"],
        "additionalProperties": false
    })
}

#[cfg(test)]
#[path = "../../../tests/review/finder_schema_test.rs"]
mod tests;

pub(crate) fn strict_response_format() -> ResponseFormat {
    ResponseFormat::JsonSchemaStrict {
        name: "caduceus_findings".to_string(),
        schema: candidate_schema(),
    }
}

fn finder_request(model: &str, messages: Vec<ChatMessage>) -> ChatRequest {
    let mut request = ChatRequest::new(model, messages);
    request.response_format = Some(strict_response_format());
    // Strict emission needs reasoning off: thinking-on corrupts strict
    // JSON on some providers.
    request.reasoning_effort = Some(ReasoningEffort::None);
    request.max_tokens = Some(FINDER_MAX_OUTPUT_TOKENS);
    request
}

fn snippet_from_lines(lines: &[String]) -> String {
    // The model may cite any served line, so redact every credential
    // pattern, not just static-rule matches.
    let joined = redact_all_credential_patterns(&lines.join("\n"));
    if joined.len() > crate::review::MAX_EVIDENCE_SNIPPET_BYTES {
        // Ellipsis is 3 bytes in UTF-8; stay inside the
        // validator's byte budget after appending it.
        format!(
            "{}…",
            truncate_bytes(&joined, crate::review::MAX_EVIDENCE_SNIPPET_BYTES - 3)
        )
    } else {
        joined
    }
}

async fn resolve_span(
    tools: &RepoTools,
    path: &str,
    start: u32,
    end: u32,
) -> Option<(Evidence, String)> {
    RepoTools::validate_path(path).ok()?;
    let clamped_end = end.min(start.saturating_add(MAX_EVIDENCE_SPAN_LINES - 1).max(start));
    let (lines, _total) = tools.read_lines(path, start, clamped_end).await.ok()?;
    if lines.is_empty() {
        return None;
    }
    let snippet = snippet_from_lines(&lines);
    // A blank-only span mints an empty snippet that fails whole-document
    // validation; treat it as unresolved.
    if snippet.trim().is_empty() {
        return None;
    }
    let actual_end = start + lines.len() as u32 - 1;
    let evidence = Evidence {
        path: path.to_string(),
        line_start: start,
        line_end: actual_end,
        snippet: snippet.clone(),
    };
    Some((evidence, snippet))
}

/// Resolve decoded candidates into captures over the mirror.
/// Per-field isolation: truncate to validator caps or drop the
/// candidate individually. Bounds: capped presorted prefix, capped
/// spans, cited lines must intersect a diff hunk in `changed_files`,
/// cancel/deadline honoured.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn resolve_candidates(
    candidates: Vec<Candidate>,
    tools: &RepoTools,
    voice_cfg: &Config,
    changed_files: &[super::prep::ChangedFile],
    cancel: Option<&CancellationToken>,
    deadline: Option<Instant>,
    lane: &LaneDef,
) -> CaduceusResult<(Vec<CandidateCapture>, Vec<CapturedDrop>)> {
    let mut captures: Vec<CandidateCapture> = Vec::new();
    let mut drops: Vec<CapturedDrop> = Vec::new();
    let diff_ranges: HashMap<&str, Vec<(u32, u32)>> = changed_files
        .iter()
        .map(|file| (file.path.as_str(), super::prep::diff_line_ranges(file)))
        .collect();

    // Count the over-cap prefix before any mirror reads.
    let mut ordered = candidates;
    ordered.sort_by(|a, b| {
        severity_rank(a.severity)
            .cmp(&severity_rank(b.severity))
            .then(b.confidence.cmp(&a.confidence))
            .then(a.title.cmp(&b.title))
    });
    let overflow: Vec<Candidate> = ordered
        .drain(MAX_CANDIDATES_PRE_RESOLUTION.min(ordered.len())..)
        .collect();
    for cand in overflow {
        drops.push(drop_from_candidate(
            DROP_OVER_CAP,
            drop_label(&cand.title),
            &cand,
            lane,
        ));
    }

    for (idx, cand) in ordered.into_iter().enumerate() {
        if let Some(token) = cancel {
            if token.is_cancelled() {
                return Err(CaduceusError::Cancelled);
            }
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            drops.push(drop_from_candidate(
                DROP_OVER_CAP,
                drop_label(&cand.title),
                &cand,
                lane,
            ));
            // No mirror reads past the deadline.
            let _ = idx;
            continue;
        }
        // Off-lane dies before caps, voice, and mirror reads; the presort
        // over-cap drain above runs first.
        if !lane.categories.contains(&cand.category) {
            drops.push(drop_from_candidate(
                DROP_OFF_LANE,
                drop_label(&cand.title),
                &cand,
                lane,
            ));
            continue;
        }
        let label = drop_label(&cand.title);
        if label.is_empty() {
            drops.push(drop_from_candidate(
                DROP_INVALID,
                "(empty title)".to_string(),
                &cand,
                lane,
            ));
            continue;
        }
        if cand.confidence > 100 {
            drops.push(drop_from_candidate(DROP_INVALID, label, &cand, lane));
            continue;
        }
        if cand.body.trim().is_empty() {
            drops.push(drop_from_candidate(DROP_INVALID, label, &cand, lane));
            continue;
        }
        let repro = match &cand.repro {
            Some(r) if r.kind != "none" => match repro_kind(&r.kind) {
                Some(kind) => {
                    let detail = redact_all_credential_patterns(r.detail.trim());
                    let detail = truncate_bytes(&detail, MAX_REPRO_DETAIL_BYTES);
                    if detail.trim().is_empty() {
                        // Kind without detail fails validation;
                        // keep the finding, drop the repro claim.
                        None
                    } else {
                        Some(Repro { kind, detail })
                    }
                }
                None => {
                    drops.push(drop_from_candidate(DROP_INVALID, label, &cand, lane));
                    continue;
                }
            },
            _ => None,
        };

        // Explicit evidence refs win; the primary path+line synthesises
        // fallback evidence. Capped; prep changed-files only.
        let mut spans: Vec<(String, u32, u32)> = Vec::new();
        for ev in &cand.evidence {
            spans.push((
                ev.path.clone(),
                ev.line_start,
                ev.line_end.unwrap_or(ev.line_start),
            ));
        }
        if let (Some(path), Some(line)) = (&cand.path, cand.line) {
            spans.push((path.clone(), line, cand.line_end.unwrap_or(line)));
        }
        spans.truncate(4);
        let mut resolved: Option<(Evidence, String)> = None;
        for (path, start, end) in &spans {
            let Some(ranges) = diff_ranges.get(path.as_str()) else {
                continue;
            };
            let clamped_end = (*end).min(
                (*start)
                    .saturating_add(MAX_EVIDENCE_SPAN_LINES - 1)
                    .max(*start),
            );
            if *start > clamped_end
                || !ranges
                    .iter()
                    .any(|&(r_start, r_end)| *start <= r_end && clamped_end >= r_start)
            {
                continue;
            }
            if let Some(res) = resolve_span(tools, path, *start, *end).await {
                resolved = Some(res);
                break;
            }
        }
        let Some((evidence, snippet)) = resolved else {
            drops.push(drop_from_candidate(DROP_UNRESOLVED, label, &cand, lane));
            continue;
        };

        // Style/docs/tests/other are never blocking (pack rubric, daemon-side).
        let proposed = cand.severity;
        let downgraded = proposed == Severity::Blocking
            && matches!(
                cand.category,
                Category::Style | Category::Docs | Category::Tests | Category::Other
            );
        let severity = if downgraded {
            Severity::Warning
        } else {
            proposed
        };

        let remediation = cand
            .remediation
            .as_deref()
            .filter(|r| !r.trim().is_empty())
            .map(|r| {
                truncate_bytes(
                    &redact_all_credential_patterns(r.trim()),
                    MAX_FINDING_REMEDIATION_BYTES,
                )
            });
        let symbol = cand
            .symbol
            .as_deref()
            .map(str::trim)
            .filter(|sym| !sym.is_empty())
            .map(|sym| truncate_bytes(&redact_all_credential_patterns(sym), MAX_SYMBOL_BYTES));
        let title = truncate_bytes(
            &redact_all_credential_patterns(cand.title.trim()),
            MAX_FINDING_TITLE_BYTES,
        );
        let body = truncate_bytes(
            &redact_all_credential_patterns(cand.body.trim()),
            MAX_FINDING_BODY_BYTES,
        );

        // Voice gate per finding: drop, never poison publish.
        let voice_texts = [
            title.as_str(),
            body.as_str(),
            remediation.as_deref().unwrap_or(""),
            repro.as_ref().map_or("", |r| r.detail.as_str()),
        ];
        let voice_ok = voice_texts.iter().all(|t| {
            t.is_empty() || check_voice_or_error(t, voice_cfg, VoiceChannel::Comment).is_ok()
        });
        if !voice_ok {
            drops.push(drop_from_candidate(DROP_VOICE, label, &cand, lane));
            continue;
        }

        let head: String = snippet.chars().take(80).collect();
        let id = finding_fingerprint(
            cand.category,
            Some(&evidence.path),
            Some(evidence.line_start),
            symbol.as_deref(),
            &head,
        );
        captures.push(CandidateCapture {
            finding: Finding {
                id,
                severity,
                category: cand.category,
                confidence: cand.confidence,
                title,
                body,
                path: Some(evidence.path.clone()),
                line: Some(evidence.line_start),
                line_end: Some(evidence.line_end),
                symbol,
                evidence: vec![evidence],
                repro,
                remediation,
                source_finder: lane.id.to_string(),
                verifier: None,
                legacy: false,
                finder_confidence: Some(cand.confidence),
                proposed_severity: if downgraded { Some(proposed) } else { None },
                gate: None,
            },
            proposed_severity: proposed,
            finder_confidence: cand.confidence,
            evidence_resolved: true,
            downgraded,
        });
    }

    captures.sort_by(|a, b| {
        severity_rank(a.finding.severity)
            .cmp(&severity_rank(b.finding.severity))
            .then(b.finding.confidence.cmp(&a.finding.confidence))
            .then(a.finding.title.cmp(&b.finding.title))
    });
    if captures.len() > MAX_FINDINGS_PER_LANE {
        for extra in captures.drain(MAX_FINDINGS_PER_LANE..) {
            drops.push(drop_from_capture(DROP_OVER_CAP, &extra));
        }
    }
    Ok((captures, drops))
}

/// Race one completion against the wall-clock deadline: the
/// in-flight future drops at the deadline instead of running
/// to the per-request timeout. A deadline abort is a plain
/// `Other`; callers reclassify via their own past-deadline check.
pub(crate) async fn complete_with_deadline<C: ChatClient>(
    client: &C,
    request: ChatRequest,
    cancel: Option<CancellationToken>,
    deadline: Option<Instant>,
) -> CaduceusResult<ChatResponse> {
    match deadline {
        None => client.complete(request, cancel).await,
        Some(deadline) => {
            tokio::select! {
                biased;
                result = client.complete(request, cancel) => result,
                _ = tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)) => {
                    Err(CaduceusError::Other(
                        "wall-clock deadline reached during request".to_string(),
                    ))
                }
            }
        }
    }
}

/// One no-tools finder pass with a single repair retry. Every
/// failure returns usage and model; the caller decides isolation vs abort.
#[allow(clippy::result_large_err)]
pub(crate) async fn run_finder_single<C: ChatClient>(
    client: &C,
    model: &str,
    prep: &PrepBundle,
    tools: &RepoTools,
    inputs: &FinderInputs<'_>,
    lane: &LaneDef,
) -> Result<FinderOutcome, super::LaneFailure> {
    let prompt = build_messages(
        prep,
        inputs.secret.as_deref(),
        inputs.instruction.as_deref(),
        lane,
    );
    let mut messages = prompt.messages;
    let prompt_visible_paths = prompt.visibility.verbatim_paths;
    let mut last_error = String::new();
    let mut usage_responses: Vec<Option<crate::review::TokenUsage>> = Vec::new();
    let mut model_used = model.to_string();
    let mut model_send_ms: u64 = 0;

    for attempt in 0..2 {
        let request = finder_request(model, messages.clone());
        let send_start = Instant::now();
        let response: ChatResponse =
            match complete_with_deadline(client, request, inputs.cancel.clone(), inputs.deadline)
                .await
            {
                Ok(response) => response,
                Err(error) => {
                    return Err(super::LaneFailure::new(
                        error,
                        usage_responses,
                        0,
                        Vec::new(),
                        Vec::new(),
                        0,
                    ));
                }
            };
        model_send_ms = model_send_ms
            .saturating_add(u64::try_from(send_start.elapsed().as_millis()).unwrap_or(u64::MAX));
        if !response.model.is_empty() {
            model_used = truncate_bytes(&response.model, MAX_MODEL_NAME_BYTES);
        }
        let mut stamped_usage = response.usage.clone();
        if let Some(usage) = stamped_usage.as_mut() {
            usage.stamp_transport(response.http_attempts, response.retry_sleep_ms);
        }
        usage_responses.push(stamped_usage);

        // A refusal is deterministic for this prompt: fail immediately,
        // with no repair retry.
        if let Some(error) = response.refusal_error(inputs.secret.as_deref()) {
            return Err(super::LaneFailure::new(
                error,
                usage_responses,
                0,
                Vec::new(),
                Vec::new(),
                0,
            ));
        }

        let content = response.content.clone().unwrap_or_default();
        match parse_candidates(&content) {
            Ok(parsed) => {
                // A reply holding only malformed items counts as "candidates
                // existed" for repair, exactly like all-semantic-dropped.
                let kept_empty = parsed.item_count == 0;
                let (captures, mut drops) = match resolve_candidates(
                    parsed.candidates,
                    tools,
                    inputs.voice_cfg,
                    &prep.changed_files,
                    inputs.cancel.as_ref(),
                    inputs.deadline,
                    lane,
                )
                .await
                {
                    Ok(pair) => pair,
                    Err(error) => {
                        return Err(super::LaneFailure::new(
                            error,
                            usage_responses,
                            0,
                            Vec::new(),
                            Vec::new(),
                            0,
                        ));
                    }
                };
                let mut all_drops = parsed.drops;
                for drop in &mut all_drops {
                    drop.source_finder
                        .get_or_insert_with(|| lane.id.to_string());
                }
                all_drops.append(&mut drops);
                let drops = all_drops;
                if kept_empty || !captures.is_empty() || attempt == 1 {
                    return Ok(FinderOutcome {
                        captures,
                        drops,
                        usage_responses,
                        model_used,
                        tool_calls: 0,
                        degraded: None,
                        suspect_decode_failures: parsed.suspect_decode_failures,
                        // Single-shot lanes carry a zeroed stats row so every launched
                        // lane has stats (timed send echoed; tool aggregates `Some(0)`).
                        loop_stats: Some(FinderLoopStats {
                            break_reason: LoopBreakReason::Clean,
                            model_send_ms: Some(model_send_ms),
                            tool_exec_ms: Some(0),
                            batch_saving_ms: Some(0),
                            system_message_sha256: system_message_sha256(lane),
                            prompt_visible_paths: prompt_visible_paths.clone(),
                            ..FinderLoopStats::default()
                        }),
                    });
                }
                // One repair retry naming the drop reasons.
                let reasons = drops
                    .iter()
                    .map(|d| format!("{}: {}", d.reason, d.label))
                    .collect::<Vec<_>>()
                    .join("; ");
                last_error = format!("all candidates dropped ({reasons})");
            }
            Err(e) => {
                last_error = e;
                if attempt == 1 {
                    break;
                }
            }
        }
        // Echo the failed reply first so the model sees what it sent
        // before the note; one push covers both failure kinds. The
        // echo is scrubbed and bounded: raw credential-shaped
        // or secret-bearing text never rides the repair request.
        messages.push(ChatMessage::assistant(repair_echo(
            &content,
            inputs.secret.as_deref(),
        )));
        let note = truncate_bytes(&last_error, MAX_REPAIR_NOTE_BYTES);
        messages.push(ChatMessage::user(format!(
            "Your previous reply could not be used: {note}\n\
             Reply again with exactly one JSON object matching the schema; \
             cite evidence pointers only inside the diff."
        )));
    }
    Err(super::LaneFailure::new(
        CaduceusError::Other(format!(
            "finder decode failed after repair retry: {last_error}"
        )),
        usage_responses,
        0,
        Vec::new(),
        Vec::new(),
        0,
    ))
}
