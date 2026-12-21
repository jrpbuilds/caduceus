//! Single-finder prompt, candidate decode, and evidence
//! resolution (Phase 1 §1.4; loop form in §1.5).
//!
//! Trust zones: the system message is trusted (core pack finder
//! markdown, schema section after the packs). Everything from
//! the prep bundle is untrusted data — fenced, fence-escaped,
//! scrubbed, and secret-redacted at egress. Candidate evidence
//! is pointers only; snippets are minted daemon-side from
//! tool-served lines, so the model can never inject snippet
//! text. Findings with no resolvable evidence are dropped and
//! counted (spec: "Prompt & candidate contract").

use std::collections::HashSet;
use std::time::Instant;

use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use super::dedupe::severity_rank;
use super::lanes::{LaneDef, MAX_FINDINGS_PER_LANE};
use super::prep::PrepBundle;
use super::static_analysis::redact_all_credential_patterns;
use super::synth::truncate_bytes;
use super::tools::RepoTools;
use crate::github::client::voice::{check_voice_or_error, VoiceChannel};
use crate::infra::config::Config;
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::llm::client::{redact_secret_value, ChatClient};
use crate::llm::types::{ChatMessage, ChatRequest, ChatResponse, ReasoningEffort, ResponseFormat};
use crate::review::packs::CORE_PACK;
use crate::review::{
    finding_fingerprint, Category, Evidence, FindingV3, Repro, ReproKind, Severity,
    MAX_FINDING_BODY_BYTES, MAX_FINDING_REMEDIATION_BYTES, MAX_FINDING_TITLE_BYTES,
    MAX_MODEL_NAME_BYTES, MAX_REPRO_DETAIL_BYTES, MAX_SYMBOL_BYTES,
};

/// Hard prompt budget; tail file sections drop first.
pub const MAX_PROMPT_BYTES: usize = 2 * 1024 * 1024;
/// Large-diff prime trim budget (#747 candidate): for B2/B3-sized
/// preps only (see `build_messages`), file diff sections ride
/// verbatim only up to this cumulative byte budget (first file
/// excepted, mirroring the diet newest-exemption); later files
/// are named as stubs so tools remain the depth path. Pending
/// the #740 paired-replay adoption gate; revert = restore the
/// pre-candidate loop (budget effectively the 2 MiB ceiling).
pub const PRIME_TRIM_BUDGET_BYTES: usize = 256 * 1024;
/// Candidates examined by evidence resolution per response
/// (security B3): presorted by severity/confidence, the rest
/// count as over-cap drops before any mirror reads happen.
pub const MAX_CANDIDATES_PRE_RESOLUTION: usize = 100;
/// Widest evidence span resolved per citation (security
/// S-B3 residual): a model-supplied `line_end` can no longer
/// widen one resolution into a whole-blob materialisation.
/// 64 lines comfortably covers the 2048-byte snippet budget
/// for ordinary lines; longer spans clamp (evidence still
/// resolves from the span head).
pub const MAX_EVIDENCE_SPAN_LINES: u32 = 64;
/// Title/body/discussion block caps inside the prompt.
const MAX_META_BLOCK_BYTES: usize = 64 * 1024;
/// Bounded repair-feedback summary fed back on retry.
pub(crate) const MAX_REPAIR_NOTE_BYTES: usize = 2048;

/// Drop-reason labels (histogram keys in the summary).
pub const DROP_INVALID: &str = "invalid_candidate";
pub const DROP_UNRESOLVED: &str = "unresolved_evidence";
pub const DROP_VOICE: &str = "voice_rejected";
pub const DROP_OVER_CAP: &str = "over_cap";
/// Candidate whose category belongs to a different lane:
/// dropped daemon-side before stage-2 caps, voice, and
/// mirror resolution (Phase 2.2 partition enforcement).
pub const DROP_OFF_LANE: &str = "off_lane_category";

/// One dropped candidate, counted by reason. `count` is 1
/// for individually labelled drops; the bounded-enumeration
/// aggregate (#514 review, A1 major 1) carries the excess
/// malformed count in a single entry so the histogram total
/// stays exact while the drops vec stays bounded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapturedDrop {
    pub reason: &'static str,
    pub label: String,
    pub count: u64,
}

/// A validated candidate as captured pre-gate (B8): the finding
/// plus how it was derived. The Phase 2 gate consumes this
/// record, not a bare finding list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CandidateCapture {
    pub finding: FindingV3,
    /// Severity the finder proposed, before any downgrade.
    pub proposed_severity: Severity,
    /// Finder-reported confidence (Phase 1 has no gate).
    pub finder_confidence: u8,
    pub evidence_resolved: bool,
    /// True when a capped-category (`style|docs|tests|other`)
    /// blocking proposal was downgraded to warning.
    pub downgraded: bool,
}

/// Why a finder lane's tool loop ended (#581 calibration
/// tap): set explicitly at each break site in `run_finder_loop`,
/// never parsed back from the degraded-reason string. Counts
/// and closed enums only — no payload text ever rides here.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LoopBreakReason {
    /// Findings emitted on a free round; no limit bound.
    #[default]
    Clean,
    /// Round budget ran out (the residual fallback).
    Rounds,
    /// Tool-call budget exhausted.
    Calls,
    /// Tool-byte budget exhausted.
    ToolBytes,
    /// Token ceiling reached.
    Tokens,
    /// Wall-clock deadline reached.
    Deadline,
    /// Findings decode failed after the repair allowance.
    Decode,
    /// Consecutive zero-growth strikes reached the limit.
    NoProgressStrikes,
    /// One pair's total occurrences reached the cap.
    NoProgressOccurrence,
    /// Consecutive rounds with no new evidence reached the
    /// stagnation limit (#572 F2).
    NoProgressStagnation,
    /// Shared review token pool drained to the other lanes'
    /// floor line (L4 S3): the pool, not this lane's wall,
    /// bound the run.
    Pool,
}

impl LoopBreakReason {
    /// Short label for posting provenance (CAD-94): the
    /// dominant-stop vocabulary the coverage block renders.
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
        }
    }
}

/// How the lane responded to the stall nudge, judged on the
/// first free round after it fired (#581).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StallNudgeOutcome {
    /// The nudge never fired.
    #[default]
    NotFired,
    /// The next round gathered new evidence or changed calls.
    CompliedNewEvidence,
    /// The next round repeated with zero growth (strike).
    RepeatedAgain,
    /// Findings emitted cleanly on the round after the nudge.
    FindingsEmitted,
    /// The lane ended (budgets/final pass) before a free
    /// judging round.
    LaneEndedOther,
}

/// Per-lane finder-loop aggregates (#581): counters tapped
/// from `run_finder_loop` locals so detector calibration can
/// be measured from captures. Every field is a count, a bool,
/// a closed enum, or a round index — no model-supplied text —
/// except `paths_read`, which holds tap-maintained
/// repo-relative paths for coverage accounting (internal
/// only; the capture wire row stays counts-only).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FinderLoopStats {
    /// Prompt-sending loop iterations (repair-continue rounds
    /// included; pre-send budget breaks excluded).
    pub rounds_run: u32,
    /// Executed tool calls (equals this lane's `tool_calls`).
    pub executed_calls: u32,
    /// Calls answered with the synthetic budget stub.
    pub stubbed_calls: u32,
    /// Limit that ended the loop.
    pub break_reason: LoopBreakReason,
    /// 1-indexed round of the first non-excused repeat.
    pub first_repeat_round: Option<u32>,
    /// 1-indexed round of the first zero-growth strike.
    pub first_strike_round: Option<u32>,
    /// Distinct pairs seen at least twice.
    pub repeat_pairs_distinct: u32,
    /// Non-excused repeat judgments, all pairs summed.
    pub repeat_events_total: u32,
    /// Largest per-pair occurrence count.
    pub max_pair_occurrences: u32,
    /// Cumulative strike increments (the live strike count
    /// resets on growth; this total does not).
    pub strikes_earned_total: u32,
    /// The stall scaffold nudge fired at least once.
    pub stall_nudge_fired: bool,
    /// First nudge's judged outcome.
    pub stall_nudge_outcome: StallNudgeOutcome,
    /// Diet-recovery excuses taken.
    pub diet_excuses_taken: u32,
    /// Distinct evidence keys served.
    pub evidence_keys_distinct: u32,
    /// Distinct read/diff paths served.
    pub paths_read_distinct: u32,
    /// The distinct paths themselves, sorted (CAD-94): the
    /// coverage accounting unions these across lanes. Internal
    /// only — the capture wire row stays counts-only.
    pub paths_read: Vec<String>,
    /// Distinct hit-bearing search patterns served
    /// (counted from the evidence set; patterns never stored
    /// in the stats).
    pub searches_with_hits_distinct: u32,
    /// Executed calls whose result errored or recorded no
    /// evidence (empty/failed serves).
    pub results_empty_or_error: u32,
    /// Executed calls whose result was truncated by a tool
    /// cap (D6 tap: splits source-truncated re-reads from
    /// hot-file re-checks).
    pub results_truncated: u32,
    /// Token nudges fired at 50% / 80% of the ceiling.
    pub token_nudge_50_fired: bool,
    pub token_nudge_80_fired: bool,
    /// L4 S2 (CAD-118): the shared-pool 75% nudge fired for
    /// this lane.
    pub pool_nudge_fired: bool,
    /// The B9 forced-final pass was entered.
    pub final_pass_ran: bool,
    /// Final-pass completion tokens, when a final response
    /// was received.
    pub final_pass_completion_tokens: Option<u32>,
    /// H0-ECHO lane timing twins (internal tap side of the
    /// capture stats fields): summed executed-tool wall,
    /// summed model-send wall (incl. in-client retries), and
    /// the exact-path batch-saving numerator — all `Option`
    /// so single-shot lanes stamp `Some(0)` echoes and only
    /// pre-bump rows read `None` after capture mapping.
    pub tool_exec_ms: Option<u64>,
    pub model_send_ms: Option<u64>,
    pub batch_saving_ms: Option<u64>,
    /// Rounds that executed ≥1 tool call (E2 companion).
    pub tool_rounds: u32,
    /// H0-ECHO two-hash stamp (J-7d), per-lane twin of the
    /// capture stats field: sha256 hex over core pack +
    /// lane-focus segment + schema section exactly as
    /// assembled in `build_messages`, operator instruction
    /// excluded. Stamped at prime-build; empty on synthetic
    /// rows that never built a prime.
    pub system_message_sha256: String,
}

/// Everything one finder pass produced, before dedupe.
#[derive(Clone, Debug)]
pub struct FinderOutcome {
    pub captures: Vec<CandidateCapture>,
    pub drops: Vec<CapturedDrop>,
    /// Per-call usage, aggregated by the caller (M11).
    pub usage_responses: Vec<Option<crate::review::TokenUsage>>,
    /// Model that actually answered (response-reported).
    pub model_used: String,
    pub tool_calls: u32,
    /// Loop degradation note (Phase 1.5); `None` on clean runs.
    pub degraded: Option<String>,
    /// Per-item decode failures in the parse that produced
    /// this outcome (R-G4 sink; threaded into capture).
    pub suspect_decode_failures: u32,
    /// Loop aggregates for this lane (#581). `Some` for every
    /// launched lane (tool loop and single-shot alike); `None`
    /// only on synthetic/test outcomes that never ran a lane.
    pub loop_stats: Option<FinderLoopStats>,
}

impl FinderOutcome {
    /// Drop-reason histogram, sorted by reason for determinism.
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

    pub fn findings(&self) -> Vec<FindingV3> {
        self.captures.iter().map(|c| c.finding.clone()).collect()
    }
}

/// Inputs beyond the prep bundle and client.
#[derive(Clone)]
pub struct FinderInputs<'a> {
    /// Voice configuration for per-finding checks (M8).
    pub voice_cfg: &'a Config,
    /// LLM API key value for egress redaction, if any. Never
    /// rendered by `Debug` (security M4).
    pub secret: Option<String>,
    pub cancel: Option<CancellationToken>,
    /// Operator standing instruction (`worker_instruction`),
    /// rendered fence-escaped in the trusted system zone
    /// after the packs (spec M5).
    pub instruction: Option<String>,
    /// Wall-clock deadline for evidence resolution and send
    /// racing (#829 I1); `None` = unbounded.
    pub deadline: Option<Instant>,
    /// Leg weights in force (Slice B): finder-lane counting
    /// weights pool/wall spend at these ratios.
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

// ---------------------------------------------------------------------------
// Wire candidate shape (lenient outer, strict per-candidate)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CandidateDoc {
    // Raw items (#507): the root decodes strictly (object with
    // exactly this array), then each item is decoded into
    // `Candidate` individually so one malformed candidate
    // cannot reject the whole document. RawValue preserves
    // the exact item text, so per-item strictness (unknown
    // fields, duplicate fields, u8 overflow, enum domains)
    // is identical to decoding the document in one pass.
    findings: Vec<Box<serde_json::value::RawValue>>,
}

/// Result of decoding one finder reply (#507): the candidates
/// that decoded, the per-item decode failures as counted
/// `invalid_candidate` drops, and the raw item count (the
/// "had candidates" signal for repair decisions — malformed
/// items count as attempted findings).
pub(crate) struct ParsedCandidates {
    pub candidates: Vec<Candidate>,
    pub drops: Vec<CapturedDrop>,
    pub item_count: usize,
    /// Per-item decode failures in this parse (R-G4 sink):
    /// labelled drops and the excess aggregate both count,
    /// one per malformed item; root-document faults error
    /// instead and never reach this counter.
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

/// Shared drop-label construction (A1 major 2): extended
/// credential redaction, control/newline flattening, then
/// the historical 80-byte char-boundary bound. Labels reach
/// repair prompts (and, from 2.1, capture records), so they
/// are minted to the same standard as every other
/// republication surface. Never echoes raw item text beyond
/// the (redacted) title string.
pub(crate) fn drop_label(title: &str) -> String {
    let redacted = redact_all_credential_patterns(title);
    let flattened: String = redacted
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    truncate_bytes(flattened.trim(), 80)
}

/// Bounded label for a decode-dropped item: the item's own
/// title when it carries a string one (through
/// [`drop_label`]), else a fixed placeholder.
///
/// Note (barkley gen=2): the title is extracted via a lenient
/// `Value` reparse, which is last-wins for duplicate `title`
/// keys — the diagnostic label may therefore show the second
/// title of a duplicate-title item. Diagnostic-only today
/// (labels reach repair prompts, never persisted state, and
/// are redacted/bounded regardless); deterministic first-wins
/// extraction is deferred to the 2.1 capture seam if drop
/// labels ever persist there.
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

/// Per-item decode accounting shared by the strict root
/// parse and syntax-fault recovery (#519): decodable items
/// collect; failures become counted `invalid_candidate`
/// drops with bounded labelled enumeration — at most
/// MAX_CANDIDATES_PRE_RESOLUTION malformed items get
/// individual labels (label extraction reparses the item);
/// any excess folds into one aggregate drop carrying the
/// exact excess count, so a response of many tiny malformed
/// items cannot mint unbounded drops while the histogram
/// total stays exact.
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
        // Allocation hint only (barkley gen=2): cap
        // preallocation at the resolution bound — an
        // adversarial 2 MiB reply can carry ~10^5 tiny items,
        // and hinting the full count would transiently
        // allocate ~200 MB of Candidate slots for a reply
        // that is almost certainly all-malformed.
        self.candidates = Vec::with_capacity(item_count.min(MAX_CANDIDATES_PRE_RESOLUTION));
    }

    fn push(&mut self, raw: &str) {
        match serde_json::from_str::<Candidate>(raw) {
            Ok(cand) => self.candidates.push(cand),
            Err(_) => {
                self.suspect_decode_failures = self.suspect_decode_failures.saturating_add(1);
                if self.labelled < MAX_CANDIDATES_PRE_RESOLUTION {
                    self.drops.push(CapturedDrop {
                        reason: DROP_INVALID,
                        label: undecodable_label(raw),
                        count: 1,
                    });
                    self.labelled += 1;
                } else {
                    self.excess = self.excess.saturating_add(1);
                }
            }
        }
    }

    fn finish(mut self) -> (Vec<Candidate>, Vec<CapturedDrop>, u32) {
        if self.excess > 0 {
            // Aggregate first: repair-note truncation keeps
            // the head of the join, so the total picture
            // survives the byte cap even when individual
            // labels are cut.
            self.drops.insert(
                0,
                CapturedDrop {
                    reason: DROP_INVALID,
                    label: format!("(+{} more undecodable candidates)", self.excess),
                    count: self.excess,
                },
            );
        }
        (self.candidates, self.drops, self.suspect_decode_failures)
    }
}

/// Strip an optional markdown fence, then parse the candidate
/// document (#507): the root must decode strictly (object
/// with a `findings` array — root faults still error here and
/// consume the document-level repair retry as before), but
/// each array item decodes individually; failures become
/// counted `invalid_candidate` drops instead of rejecting
/// the document. Errors are short strings safe to feed back.
///
/// #519: when the strict root parse fails, bounded item
/// recovery rescans the array textually and feeds each item
/// slice through the same per-item accounting, so a
/// syntax-fault item (trailing comma, truncated tail) drops
/// while decodable siblings publish first-pass. Recovery
/// only applies to a root object whose sole key is
/// `findings` with an array value, and only when at least
/// one item decodes; every other root fault keeps the
/// strict error verbatim.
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

/// Scan a string token at `bytes[i] == '"'`: returns the
/// content range and the index past the closing quote.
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

/// Skip one loosely scanned value extent (root-member walk:
/// only the extent matters, never the content).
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

/// Slice one `findings` array (starting at its `[`) into
/// item texts by top-level commas; string- and nesting-aware.
/// An EOF-truncated array still yields its slices (the
/// partial tail included) with the end index at EOF. Empty
/// slices (trailing-comma artefacts) are skipped.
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

/// Bounded syntax-fault item recovery (#519): _linear_ byte
/// scans only (structural chars are ASCII; bytes ≥ 0x80
/// inside strings never match). Succeeds only for a root
/// object whose sole depth-1 key is `findings` with an
/// array value — duplicate/unknown keys, non-array values,
/// and non-object roots stay document faults for the caller.
/// The caller decodes each slice, so schema and syntax
/// faults share the one accounting path.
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

/// Lane-focus segment exactly as `build_messages` splices it
/// into the system message (single-sourced so the hash below
/// can never drift from the assembled bytes).
fn lane_focus_segment(lane: &LaneDef) -> String {
    format!("\n\n## Lane focus\n{}", lane.focus_markdown)
}

/// Lowercase hex sha256 over the concatenation of `parts`
/// (no separators inserted — callers pass exact wire bytes).
fn sha256_hex_parts(parts: &[&str]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part.as_bytes());
    }
    hex::encode(hasher.finalize())
}

/// Run-level template stamp (J-7d): sha256 hex over
/// `CORE_PACK.finder_markdown ‖ SCHEMA_SECTION` — the
/// lane-invariant template bytes exactly as assembled in
/// `build_messages`, with no separator inserted. This is
/// the H0-AGG no-pooling cell axis; lane focus and the
/// operator instruction are excluded by construction.
pub fn system_template_sha256() -> String {
    sha256_hex_parts(&[CORE_PACK.finder_markdown, SCHEMA_SECTION])
}

/// Per-lane system-message stamp (J-7d): sha256 hex over
/// core pack + lane-focus segment + schema section exactly
/// as assembled in `build_messages` for this lane. The
/// operator instruction segment is excluded by
/// construction (per-operator config, not template;
/// hashing it would fragment pooling cells). Differs per
/// lane by construction; stamped at prime-build.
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
    // All-pattern pass (B1 extended set): prep diffs and other
    // repo-derived sections can carry credential shapes the
    // value/name layers cannot match. Secret-independent, so
    // it also covers OCI runs where the value layer no-ops.
    let patterned = redact_all_credential_patterns(&scrubbed);
    let fenced = crate::worker::prompt::sanitise_fences(&patterned);
    // Headings embed path text (control/backtick-safe via
    // heading_safe_path at call sites); mask credential
    // shapes there too — same egress class as the body (#775).
    let heading = redact_all_credential_patterns(heading);
    format!("## Untrusted data: {heading}\n```\n{fenced}\n```")
}

/// Path text for a section heading: filenames are untrusted,
/// so control characters and backticks never reach the heading
/// (security M1 — a newline filename would otherwise put
/// attacker text structurally outside the fence).
pub(crate) fn heading_safe_path(path: &str) -> String {
    path.chars()
        .map(|c| if c.is_control() || c == '`' { '?' } else { c })
        .collect()
}

/// Keep the LAST `cap` bytes at a char boundary (discussion is
/// tail-sampled: most recent context wins, spec M4).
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

/// Prime path class for the large-diff ordering (#747
/// fast-follow): fixture bulk (2) rides last under the trim
/// budget, tests (1) next, real source (0) first.
/// Lockfile/vendor/generated paths never reach the prime —
/// prep diverts them to skipped_files before changed_files
/// is built — so only the `fixtures` component demotes here.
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

/// Build the two finder messages. File sections for deletions
/// sort after additions/modifications and drop from the tail
/// first when the prompt budget binds (M14) — globally, except
/// that under the large-diff trim the path-class sort takes
/// precedence across classes (source before tests before
/// fixture bulk), so deletions-last holds within each class:
/// the effective order is (path class, status, prep order).
/// Large-diff preps (past the B1 bucket edges) additionally
/// trim prime diff sections past `PRIME_TRIM_BUDGET_BYTES` to
/// named stubs (#747 candidate; B0/B1 primes are unchanged).
pub fn build_messages(
    prep: &PrepBundle,
    secret: Option<&str>,
    instruction: Option<&str>,
    lane: &LaneDef,
) -> Vec<ChatMessage> {
    // Trusted zone order (spec): core pack, lane focus,
    // operator instruction (fence-escaped), schema section
    // last. The untrusted zone below is identical for every
    // lane over the same prep.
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
        // Tail-sampled here (most recent kept, spec M4).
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

    // Additions/modifications first; deletions last (tail-drop).
    let mut files: Vec<&super::prep::ChangedFile> = prep.changed_files.iter().collect();
    files.sort_by_key(|f| u8::from(f.status == 'D'));
    // Large-diff prime trim (#747 candidate): active only past
    // the B1 bucket edges (the same files/churn bounds
    // `LoopBudgets::tiered` selects B2/B3 on); B0/B1 primes
    // keep the pre-candidate assembly unchanged.
    let prime_trim = prep.changed_files.len() > 15 || prep.reviewable_churn() > 1500;
    if prime_trim {
        // Path-class order under the trim (#747 fast-follow):
        // source before tests before fixture/lockfile/vendor
        // bulk, so bulk bytes cannot crowd source out of the
        // verbatim budget by prep (churn-descending) luck.
        // Stable: prep order within each class, deletions last
        // within class (the sort above ran first). Inactive
        // primes never reorder — byte-identical assembly.
        files.sort_by_key(|f| prime_path_class(&f.path));
    }

    let mut user = sections.join("\n\n");
    // The 2 MiB ceiling covers the WHOLE prompt (system rides
    // first, N6): file sections budget against what remains.
    let user_budget = MAX_PROMPT_BYTES.saturating_sub(system.len());
    // Large-diff prime trim (#747 candidate), applied
    // uniformly — the untrusted zone is lane-identical, so no
    // lane is skipped or singled out — and overflow files stay
    // named (stub) rather than omitted, with read tools as
    // the depth path. (`prime_trim` computed above, with the
    // path-class ordering it gates.)
    let mut omitted = 0usize;
    let mut stubbed = 0usize;
    let mut diff_bytes = 0usize;
    // The first verbatim file is exempt even over budget;
    // once the budget trips, every later file stubs too
    // (prefix semantics — prep's priority order is never
    // inverted by a smaller later file fitting leftover
    // budget).
    let mut kept_any = false;
    let mut trim_exhausted = false;
    for file in files {
        let heading = format!(
            "diff for {} ({})",
            heading_safe_path(&file.path),
            file.status
        );
        let block = untrusted_block(&heading, &file.diff, secret);
        if prime_trim
            && (trim_exhausted || (kept_any && diff_bytes + block.len() > PRIME_TRIM_BUDGET_BYTES))
        {
            trim_exhausted = true;
            let stub_body = format!(
                "[prime trimmed (#747 candidate): {} added line(s), {} diff bytes; \
                 use read_file/file_diff tools for the full diff]",
                file.added_lines.len(),
                file.diff.len()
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
        user.push_str(&block);
        diff_bytes += block.len();
        kept_any = true;
    }
    if omitted > 0 {
        user.push_str(&format!(
            "\n\n[{omitted} file section(s) omitted to fit the prompt budget.]"
        ));
    }
    if stubbed > 0 {
        user.push_str(&format!(
            "\n\n[{stubbed} file section(s) trimmed in prime under the large-diff \
             candidate (#747); full diffs remain available via read tools.]"
        ));
    }
    // Global ceiling (spec M4 + N6): meta sections are
    // individually capped and the skip manifest is byte-capped
    // in prep, but enforce the total regardless of section
    // shape — cutting at a fence boundary where possible so
    // the tail never ends mid-block.
    if user.len() > user_budget {
        // Floor to a char boundary first: the budget byte can
        // land mid-UTF-8 character in multibyte tail content
        // (security round 3 — raw slicing here panicked).
        let mut cut = user_budget.min(user.len());
        while cut > 0 && !user.is_char_boundary(cut) {
            cut -= 1;
        }
        user = match user[..cut].rfind("\n\n## Untrusted data:") {
            Some(pos) => user[..pos].to_string(),
            None => truncate_bytes(&user, cut),
        };
    }

    vec![ChatMessage::system(system), ChatMessage::user(user)]
}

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
                        "confidence": {"type": "integer", "minimum": 0, "maximum": 100},
                        "title": {"type": "string"},
                        "body": {"type": "string"},
                        "path": {"type": ["string", "null"]},
                        "line": {"type": ["integer", "null"], "minimum": 1},
                        "line_end": {"type": ["integer", "null"], "minimum": 1},
                        "symbol": {"type": ["string", "null"]},
                        "evidence": {"type": "array", "items": {
                            "type": "object",
                            "properties": {
                                "path": {"type": "string"},
                                "line_start": {"type": "integer", "minimum": 1},
                                "line_end": {"type": ["integer", "null"], "minimum": 1}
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

pub(crate) fn strict_response_format() -> ResponseFormat {
    ResponseFormat::JsonSchemaStrict {
        name: "caduceus_findings".to_string(),
        schema: candidate_schema(),
    }
}

fn finder_request(model: &str, messages: Vec<ChatMessage>) -> ChatRequest {
    let mut request = ChatRequest::new(model, messages);
    request.response_format = Some(strict_response_format());
    // Strict emission sends reasoning_effort=none: thinking-on
    // corrupts strict-JSON values on the DeepSeek family; the
    // endpoint accepts "none" with reasoning off (probe 2026-12-18
    // on the uncensored slug; deepseek-flash-latest's catalogue
    // entry lists "none" in supported_reasoning_efforts on its
    // openrelay/experiential_cloud rungs, re-read 2026-12-18).
    request.reasoning_effort = Some(ReasoningEffort::None);
    request
}

fn snippet_from_lines(lines: &[String]) -> String {
    // Redact across ALL credential patterns (security B1):
    // the model may cite any served line, not just static-rule
    // matches, and one line can carry several shapes.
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
    // B2 residual: a blank-only span mints an empty snippet, which
    // fails whole-document validation downstream. Treat it as
    // unresolved so the candidate is dropped, never poisons the doc.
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

/// Resolve decoded candidates into captures. Pure over the
/// mirror: every snippet is tool-served text.
///
/// Isolation (spec B2): every model-controlled field is
/// truncated to its validator cap or the candidate is dropped
/// individually — one bad field never fails the run. Bounds
/// (security B3): at most `MAX_CANDIDATES_PRE_RESOLUTION`
/// candidates are examined (presorted), spans per candidate
/// are capped, only prep changed-files are citable (S-m8),
/// and cancel/deadline are honoured between candidates.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn resolve_candidates(
    candidates: Vec<Candidate>,
    tools: &RepoTools,
    voice_cfg: &Config,
    changed_paths: &HashSet<String>,
    cancel: Option<&CancellationToken>,
    deadline: Option<Instant>,
    lane: &LaneDef,
) -> CaduceusResult<(Vec<CandidateCapture>, Vec<CapturedDrop>)> {
    let mut captures: Vec<CandidateCapture> = Vec::new();
    let mut drops: Vec<CapturedDrop> = Vec::new();

    // Pre-resolution bound: presort, examine a capped prefix,
    // count the rest over-cap before any mirror reads.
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
        drops.push(CapturedDrop {
            count: 1,
            reason: DROP_OVER_CAP,
            label: drop_label(&cand.title),
        });
    }

    for (idx, cand) in ordered.into_iter().enumerate() {
        if let Some(token) = cancel {
            if token.is_cancelled() {
                return Err(CaduceusError::Cancelled);
            }
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            drops.push(CapturedDrop {
                count: 1,
                reason: DROP_OVER_CAP,
                label: drop_label(&cand.title),
            });
            // Remaining candidates are likewise unexamined; fold
            // them into the same counted drop by continuing the
            // loop cheaply (no mirror reads past the deadline).
            let _ = idx;
            continue;
        }
        // Partition drop first (Phase 2.2): an off-lane
        // candidate dies here — before stage-2 caps, voice,
        // and any mirror reads — never downgraded-persisted.
        // The presort over-cap drain above still ran first.
        if !lane.categories.contains(&cand.category) {
            drops.push(CapturedDrop {
                count: 1,
                reason: DROP_OFF_LANE,
                label: drop_label(&cand.title),
            });
            continue;
        }
        let label = drop_label(&cand.title);
        if label.is_empty() {
            drops.push(CapturedDrop {
                count: 1,
                reason: DROP_INVALID,
                label: "(empty title)".to_string(),
            });
            continue;
        }
        if cand.confidence > 100 {
            drops.push(CapturedDrop {
                count: 1,
                reason: DROP_INVALID,
                label,
            });
            continue;
        }
        if cand.body.trim().is_empty() {
            drops.push(CapturedDrop {
                count: 1,
                reason: DROP_INVALID,
                label,
            });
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
                    drops.push(CapturedDrop {
                        count: 1,
                        reason: DROP_INVALID,
                        label,
                    });
                    continue;
                }
            },
            _ => None,
        };

        // Spans (D9): explicit evidence refs win; the primary
        // candidate path+line synthesises fallback evidence.
        // Capped, and only prep changed-files are citable.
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
            if !changed_paths.contains(path) {
                continue;
            }
            if let Some(res) = resolve_span(tools, path, *start, *end).await {
                resolved = Some(res);
                break;
            }
        }
        let Some((evidence, snippet)) = resolved else {
            drops.push(CapturedDrop {
                count: 1,
                reason: DROP_UNRESOLVED,
                label,
            });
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

        let remediation = cand.remediation.filter(|r| !r.trim().is_empty()).map(|r| {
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

        // Voice gate per finding (M8): drop, never poison publish.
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
            drops.push(CapturedDrop {
                count: 1,
                reason: DROP_VOICE,
                label,
            });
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
            finding: FindingV3 {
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

    // Deterministic pre-dedupe cap: severity, then confidence.
    captures.sort_by(|a, b| {
        severity_rank(a.finding.severity)
            .cmp(&severity_rank(b.finding.severity))
            .then(b.finding.confidence.cmp(&a.finding.confidence))
            .then(a.finding.title.cmp(&b.finding.title))
    });
    if captures.len() > MAX_FINDINGS_PER_LANE {
        for extra in captures.drain(MAX_FINDINGS_PER_LANE..) {
            drops.push(CapturedDrop {
                count: 1,
                reason: DROP_OVER_CAP,
                label: drop_label(&extra.finding.title),
            });
        }
    }
    Ok((captures, drops))
}

/// Race one buffered completion against the wall-clock
/// deadline (#829 I1): the in-flight future is dropped at
/// the deadline instead of running to the per-request
/// timeout, so exhaustion is governed by wall clock
/// independent of request count and per-request latency.
/// The timeout error is a plain `Other` — callers that own
/// a deadline break reason reclassify via their own
/// past-deadline check.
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

/// One no-tools finder pass with a single repair retry (M4).
/// Every failure — transport, resolve, or decode after the
/// repair retry — returns as a `LaneFailure` carrying the
/// pre-failure usage slice and model name; the caller
/// decides isolation vs. abort.
#[allow(clippy::result_large_err)]
pub(crate) async fn run_finder_single<C: ChatClient>(
    client: &C,
    model: &str,
    prep: &PrepBundle,
    tools: &RepoTools,
    inputs: &FinderInputs<'_>,
    lane: &LaneDef,
) -> Result<FinderOutcome, super::LaneFailure> {
    let mut messages = build_messages(
        prep,
        inputs.secret.as_deref(),
        inputs.instruction.as_deref(),
        lane,
    );
    let changed_paths: HashSet<String> =
        prep.changed_files.iter().map(|f| f.path.clone()).collect();
    let mut last_error = String::new();
    let mut usage_responses: Vec<Option<crate::review::TokenUsage>> = Vec::new();
    let mut model_used = model.to_string();
    // H0-ECHO: summed `complete()` wall over both repair
    // attempts (includes in-client retries/backoff).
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

        // A model refusal is deterministic for this prompt: fail
        // as the typed refusal error immediately — no repair
        // retry (which would refuse again) and no mislabelled
        // decode failure.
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
                // #507: per-item decode drops join the semantic
                // drops; a reply holding only malformed items
                // counts as "candidates existed" for repair
                // accounting, exactly like all-semantic-dropped.
                let kept_empty = parsed.item_count == 0;
                let (captures, mut drops) = match resolve_candidates(
                    parsed.candidates,
                    tools,
                    inputs.voice_cfg,
                    &changed_paths,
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
                        // #581 decision (i): single-shot lanes
                        // carry a zeroed clean row so every
                        // launched lane has stats. H0-ECHO
                        // presence baseline: the timed send is
                        // echoed; tool aggregates stamp `Some(0)`
                        // with `tool_rounds = 0`.
                        loop_stats: Some(FinderLoopStats {
                            break_reason: LoopBreakReason::Clean,
                            model_send_ms: Some(model_send_ms),
                            tool_exec_ms: Some(0),
                            batch_saving_ms: Some(0),
                            system_message_sha256: system_message_sha256(lane),
                            ..FinderLoopStats::default()
                        }),
                    });
                }
                // Candidates existed but all dropped: one repair
                // retry naming the drop reasons (M4).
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
        // Repair retry: bounded validation feedback appended.
        // Echo the failed reply first (loop parity, #829 F1):
        // the model sees what it actually sent before the note.
        // Both failure kinds (decode error, all-dropped) reach
        // this shared tail, so one push covers both sites.
        messages.push(ChatMessage::assistant(content.clone()));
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
