//! Per-run capture record: the versioned record assembled purely
//! from one run's outputs (`assemble_capture`), persisted
//! fail-soft (`persist_capture`), and queried read-only
//! (`query_captures`, `reconstruct_run_candidates`). The OCI host
//! tail re-validates container-supplied captures against these
//! types; the in-process path never reads a capture back.
//! Hygiene: finding bodies, rationales, and drop labels/paths are
//! re-scrubbed and bounded at write, and capture IO can never fail
//! a review. Echoed fields are visibility only.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

use super::dedupe::{Cluster, TruncatedClusters};
use super::finder::{FinderLoopStats, FinderOutcome, LoopBreakReason, StallNudgeOutcome};
use super::r#loop::countable_tokens;
use super::static_analysis::static_tier_for;
use super::synth::scrub_blob_field_capped;
use super::verifier::{SpanReadOutcome, VerifiedCluster};
use crate::infra::config::UsdRates;
use crate::infra::install::atomic_write_0600;
use crate::llm::types::ReasoningEffort;
use crate::review::gate::{GateAction, GateDecision, GateErrorClass, VerifierHalf};
use crate::review::{
    category_wire_name, Evidence, GateStratum, LaneFailureRecord, RunMeta, Severity, TokenUsage,
    Verification,
};

/// Capture record schema version (own versioning, bumped
/// only with a writer-side shape change). Every field added
/// after v1 is serde-defaulted and skipped at its default, so
/// payloads written by older schema versions still decode;
/// `deny_unknown_fields` on the record is what makes the
/// version the compatibility contract. Visibility/telemetry
/// fields added over time (pooled spend, USD legs, timing
/// echoes, provenance stamps) are never read by enforcement.
pub const CAPTURE_SCHEMA_VERSION: u32 = 1;
/// Capture directory name under the daemon state dir. The
/// retention prune and a snapshot test pin the same literal.
pub const CAPTURE_DIR_NAME: &str = "capture";
/// Schema stamp file in the capture dir holding the decimal
/// [`CAPTURE_SCHEMA_VERSION`] last scanned clean. Deliberately
/// not `run-*.json`, so prune/scan never treat it as a record.
pub const CAPTURE_SCHEMA_FILE_NAME: &str = "SCHEMA";
/// Gate-signal stamp for the confidence-banded gate.
pub const GATE_SIGNAL_CONFIDENCE_BANDS: &str = "confidence_bands";
/// Gate-signal stamp for the severity-verdict gate (the default).
pub const GATE_SIGNAL_SEVERITY_VERDICT: &str = "severity_verdict";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureRecord {
    pub capture_schema_version: u32,
    pub run_id: String,
    /// Queue-claim ULID stamped by `persist_capture` so captures
    /// join to their history row; empty on pre-existing rows.
    /// `run_id` stays the file stem.
    #[serde(default)]
    pub review_run_id: String,
    pub engine_version: String,
    pub rubric_version: Option<u32>,
    pub gate_ran: bool,
    pub degraded: bool,
    /// Scrubbed degraded-driver reason echo; `None` when the run
    /// did not degrade or on the partial path.
    #[serde(default)]
    pub degraded_reason: Option<String>,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    /// Per-stage usage kept separate, never merged.
    pub finder_usage_responses: Vec<Option<TokenUsage>>,
    pub verifier_usage_responses: Vec<Option<TokenUsage>>,
    /// Per-item finder decode failures.
    pub suspect_decode_failures: u32,
    pub truncated_clusters: CaptureTruncated,
    pub clusters: Vec<CaptureCluster>,
    pub dropped: Vec<CaptureRow>,
    pub finder_drops: Vec<CaptureFinderDrop>,
    /// Per-lane usage splits (concat = `finder_usage_responses`).
    pub finder_lane_usage_responses: Vec<CaptureLaneUsage>,
    /// Per-lane loop stats, aligned 1:1 with the lane usage rows.
    pub finder_lane_loop_stats: Vec<CaptureLaneLoopStats>,
    pub lane_failures: Vec<LaneFailureRecord>,
    pub lane_skips: Vec<CaptureLaneSkip>,
    /// Pooled finder-spend attribution over completed lanes:
    /// summed tokens, dominant (argmax) lane, ceiling/wall echoes.
    pub pooled_finder_tokens: u64,
    pub dominant_finder_lane: Option<String>,
    pub review_token_ceiling: u64,
    pub bucket_token_wall: u64,
    /// Synth outcome discriminant; `None` on partial captures
    /// where synth never ran.
    pub synth_outcome: Option<String>,
    pub synth_attempts: u32,
    /// A token/USD ceiling kept the verifier gate off at launch.
    pub ceiling_pre_gate: bool,
    /// Resolved USD ceiling echo in micro-USD (`0` = unset).
    pub review_usd_ceiling_micro: u64,
    /// Pooled judged USD spend at capture time.
    pub pooled_judged_micro_usd: u64,
    /// Responses judged Unavailable for lack of a rate card
    /// (serde-defaulted, skip-at-zero).
    #[serde(default, skip_serializing_if = "u32_is_zero")]
    pub usd_unavailable_n: u32,
    /// Raw changed files (reviewable + prep-skipped).
    #[serde(default)]
    pub changed_files: u32,
    /// Reviewable files (`prep.changed_files.len()`), kept distinct
    /// from `changed_files` so skip volume is the difference.
    #[serde(default)]
    pub reviewable_files: u32,
    /// Reviewable churn: added plus deleted lines in included files.
    #[serde(default)]
    pub total_churn: u32,
    /// Priority-set size (`min(reviewable, ceil(0.4 × calls))`) the
    /// coverage report judged against.
    #[serde(default)]
    pub priority_set_size: u32,
    /// Sampling engaged (priority set < reviewable set); a sampled
    /// posting is partial, never clean.
    #[serde(default)]
    pub sampled: bool,
    /// Leg-weight stage in force (empty on pre-stamp captures).
    /// Paired replay joins on this plus `leg_weight_stamp` to
    /// reconstruct the arm. Visibility only.
    #[serde(default)]
    pub leg_weight_stage: String,
    /// Exact leg-weight arm parameters in force (milli = per-mille
    /// of the stage model's input rate), echoed at assembly.
    #[serde(default)]
    pub leg_weight_stamp: LegWeightStamp,
    /// Synth rows: `Some` = completed call's row, `None` placeholder
    /// when no launched send produced usable usage; empty when
    /// synth never launched or on pre-existing rows. The meta billed
    /// figure keeps pooling the single retained synth row.
    #[serde(default)]
    pub synth_usage_responses: Vec<Option<TokenUsage>>,
    /// Resolved `budget_preset` echo; empty on pre-existing rows.
    #[serde(default)]
    pub budget_preset: String,
    /// Denormalised identity (PR `0`/empty SHA = unstamped) so
    /// captures join to history even after history rows prune.
    #[serde(default)]
    pub pull_request: u64,
    #[serde(default)]
    pub head_sha: String,
    #[serde(default)]
    pub merge_base_sha: String,
    /// Prep stage wall (ms) with listing-vs-fetch split; `None` =
    /// unmeasured (pre-existing row or timings never threaded).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prep_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prep_listing_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prep_fetch_ms: Option<u64>,
    /// Verifier wall around `verify_clusters`; `None` = never entered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verifier_ms: Option<u64>,
    /// Synth wall around `run_synth`; `None` = synth never launched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synth_ms: Option<u64>,
    /// Closed-set route-class echo; empty = unstamped. Never raw URL.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub route_class: String,
    /// Run-level template stamp: sha256 hex over
    /// the lane-invariant template bytes (core pack ‖ schema
    /// section, exactly as assembled in `build_messages`) —
    /// the no-pooling cell axis. Empty = unstamped
    /// (pre-stamp cohort; the aggregator reads it as
    /// `hash_unavailable`, never pooled with stamped rows).
    /// Lane focus and the operator instruction are excluded
    /// by construction. Stamped by both assemblies (the
    /// bytes are compile-time constants of this binary, so
    /// assembly-time stamping equals prime-build stamping).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub system_template_sha256: String,
    /// Provenance stamp (minimal): sha256 hex of
    /// the binary that ran this review, stamped at assembly
    /// by the assembling process itself — the worker under
    /// OCI (assembly runs in the container), the daemon
    /// in-process (one binary serves both roles there). The
    /// host persist seam never overwrites it: a daemon-side
    /// re-stamp under OCI would record the wrong binary in
    /// exactly the skew case provenance exists to catch.
    /// `None` = unstamped (pre-stamp row, or exe unreadable
    /// at stamp time — never fabricated).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_binary_sha256: Option<String>,
    /// Acquired OCI image identity (minimal):
    /// the runtime-inspection image id of the image the
    /// worker ran in, host-stamped at envelope persist from
    /// the executor's acquisition facts. Distinct from the
    /// configured image pin (never guessed from config).
    /// `None` in-process (no image in regime), on
    /// pre-stamp rows, and whenever no acquired digest was
    /// threaded to the persist seam.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_digest: Option<String>,
    /// Repository digest the configured pin verified
    /// against (full): the `repo_digests`
    /// entry carrying the pin's manifest digest, selected
    /// by the same rule `verify_digest` uses and
    /// host-stamped under OCI at envelope persist.
    /// Distinct from `image_digest` (inspection config
    /// id) — this is the manifest digest the pin names.
    /// `None` in-process, on unstamped rows, and when no
    /// entry matched (unreachable post-verification).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_repo_digest: Option<String>,
    /// Configured pin digest half (full):
    /// `sha256:<manifest>` from the configured image
    /// ref, host-stamped under OCI at envelope persist,
    /// so pin == suffix(`image_repo_digest`) is checkable
    /// on the record without registry topology. `None`
    /// in-process and on unstamped rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_pin_digest: Option<String>,
    /// Execution regime (full): `in_process`
    /// or `oci_binary`, stamped by the host persist seam
    /// that wrote the row — the seam is the regime
    /// authority; assembly leaves it absent and an
    /// envelope value is overwritten. `None` on unstamped
    /// rows and assemblies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_regime: Option<String>,
    /// Repository slug (`owner/repo`) from the review target;
    /// empty on pre-stamp rows.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub repository: String,
    /// Deterministic sha256 hex over canonical non-secret review
    /// configuration posture JSON; empty on pre-stamp rows.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub config_posture_sha256: String,
    /// Gate signal identifier stamped for calibration joins
    /// ([`crate::review::gate::GateMode::as_str`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_signal: Option<String>,
    /// Two-tier coverage snapshot; `None` on pre-existing rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage: Option<crate::review::CoverageMeta>,
}

/// Non-secret review configuration posture hashed into
/// [`CaptureRecord::config_posture_sha256`]. Serialized in fixed
/// alphabetical key order; never carries secrets, URLs, or host paths.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ConfigPosture<'a> {
    pub budget_preset: &'a str,
    pub coverage_token_nudge: bool,
    pub engine: &'a str,
    pub finder_model: &'a str,
    pub gate_signal: &'a str,
    pub max_changed_files: usize,
    pub min_display_confidence: Option<u8>,
    pub saturation_clean_exit_guard: bool,
    pub token_ceiling: u64,
    pub tool_batching: bool,
    pub usd_ceiling_micro: Option<u64>,
    pub verifier_model: &'a str,
}

/// Compute lowercase sha256 hex over deterministic canonical JSON
/// of the non-secret review posture.
pub fn compute_config_posture_sha256(posture: &ConfigPosture<'_>) -> String {
    use sha2::{Digest, Sha256};
    let canonical = serde_json::to_vec(posture).unwrap_or_default();
    hex::encode(Sha256::digest(&canonical))
}

/// Compute the posture hash from resolved config, finder/verifier
/// models, effective loop flags, and gate signal. Shared by the
/// in-process engine assembly and the OCI host persist seam.
pub fn config_posture_sha256_for_config(
    cfg: &crate::infra::config::Config,
    finder_model: &str,
    verifier_model: &str,
    coverage_token_nudge: bool,
    saturation_clean_exit_guard: bool,
    tool_batching: bool,
    gate_signal: &str,
) -> String {
    let budget_preset = crate::infra::config::review_budget_preset(cfg);
    let engine_wire = match cfg.review().map(|ar| ar.engine).unwrap_or_default() {
        crate::infra::config::ReviewEngine::InProcess => "in_process",
        crate::infra::config::ReviewEngine::Oci => "oci",
    };
    compute_config_posture_sha256(&ConfigPosture {
        budget_preset: budget_preset.as_str(),
        coverage_token_nudge,
        engine: engine_wire,
        finder_model,
        gate_signal,
        max_changed_files: crate::infra::config::review_max_changed_files(cfg),
        min_display_confidence: cfg.review().and_then(|ar| ar.min_display_confidence),
        saturation_clean_exit_guard,
        token_ceiling: crate::infra::config::review_token_ceiling(cfg),
        tool_batching,
        usd_ceiling_micro: crate::infra::config::review_usd_ceiling_micro(cfg),
        verifier_model,
    })
}

/// Process-lifetime cache: the exe is hashed once per process.
fn worker_binary_sha256_cached() -> Option<String> {
    use std::sync::OnceLock;
    static CACHE: OnceLock<Option<String>> = OnceLock::new();
    CACHE.get_or_init(worker_binary_sha256_uncached).clone()
}

// Streaming sha256 hex of the current executable; `None` on
// any IO failure (stamp degrades to unstamped, never fails).
fn worker_binary_sha256_uncached() -> Option<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let exe = std::env::current_exe().ok()?;
    let mut file = std::fs::File::open(exe).ok()?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => hasher.update(&buffer[..read]),
            Err(_) => return None,
        }
    }
    Some(hex::encode(hasher.finalize()))
}

/// Leg-weight reporting stage in force. Replay treats an unknown
/// stage as non-reconstructable rather than guessing.
pub const LEG_WEIGHT_STAGE_REPORTING: &str = "reporting";

/// Exact leg-weight arm parameters (milli = per-mille of input
/// rate), echoed so paired replay reconstructs each arm.
/// `None` per stage = no rate card in force (or declared-free model).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "snake_case", default)]
pub struct LegWeightStamp {
    pub finder_cache_read_milli: Option<u32>,
    pub finder_cache_write_milli: Option<u32>,
    pub verifier_cache_read_milli: Option<u32>,
    pub verifier_cache_write_milli: Option<u32>,
}

pub(crate) fn leg_milli(leg_nano: u64, input_nano: u64) -> Option<u32> {
    if input_nano == 0 {
        return None;
    }
    let milli = (leg_nano as u128 * 1000) / input_nano as u128;
    Some(u32::try_from(milli).unwrap_or(u32::MAX))
}

/// Stamp the leg-weight arm from the stage rate cards
/// (cache-write defaults to the input rate).
pub fn leg_weight_stamp(finder: Option<&UsdRates>, verifier: Option<&UsdRates>) -> LegWeightStamp {
    let pick = |rates: Option<&UsdRates>| match rates {
        Some(r) => (
            leg_milli(r.cache_read_nano, r.input_nano),
            leg_milli(r.cache_write_nano.unwrap_or(r.input_nano), r.input_nano),
        ),
        None => (None, None),
    };
    let (finder_cache_read_milli, finder_cache_write_milli) = pick(finder);
    let (verifier_cache_read_milli, verifier_cache_write_milli) = pick(verifier);
    LegWeightStamp {
        finder_cache_read_milli,
        finder_cache_write_milli,
        verifier_cache_read_milli,
        verifier_cache_write_milli,
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureLaneUsage {
    pub lane: String,
    pub model_used: String,
    pub usage_responses: Vec<Option<TokenUsage>>,
}

/// One lane that never launched, with its skip reason.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureLaneSkip {
    pub lane: String,
    pub reason: String,
}

/// Wire form of [`LoopBreakReason`], mirrored exhaustively in `from_tap`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureLoopBreakReason {
    Clean,
    Rounds,
    Calls,
    ToolBytes,
    Tokens,
    Deadline,
    Decode,
    NoProgressStrikes,
    NoProgressOccurrence,
    NoProgressStagnation,
    Pool,
    ContextWindow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureStallNudgeOutcome {
    NotFired,
    CompliedNewEvidence,
    RepeatedAgain,
    FindingsEmitted,
    LaneEndedOther,
}

/// One launched lane's loop aggregates: counts, bools, closed
/// enums, round indices only — no model-supplied text, so no scrubbing.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureLaneLoopStats {
    pub lane: String,
    pub rounds_run: u32,
    pub executed_calls: u32,
    pub stubbed_calls: u32,
    pub break_reason: CaptureLoopBreakReason,
    pub first_repeat_round: Option<u32>,
    pub first_strike_round: Option<u32>,
    pub repeat_pairs_distinct: u32,
    pub repeat_events_total: u32,
    pub max_pair_occurrences: u32,
    pub strikes_earned_total: u32,
    pub stall_nudge_fired: bool,
    pub stall_nudge_outcome: CaptureStallNudgeOutcome,
    pub diet_excuses_taken: u32,
    pub evidence_keys_distinct: u32,
    pub paths_read_distinct: u32,
    pub searches_with_hits_distinct: u32,
    pub results_empty_or_error: u32,
    pub results_truncated: u32,
    pub token_nudge_50_fired: bool,
    pub token_nudge_80_fired: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub context_window_nudge_fired: bool,
    /// Serde-defaulted so pre-existing rows decode.
    #[serde(default)]
    pub pool_nudge_fired: bool,
    /// Serde-defaulted so pre-existing rows decode
    /// (token-keyed coverage nudges at 35%/65% of the lane
    /// token ceiling).
    #[serde(default)]
    pub coverage_token_nudge_35_fired: bool,
    #[serde(default)]
    pub coverage_token_nudge_65_fired: bool,
    /// Serde-defaulted so pre-existing rows decode
    /// (saturation-aware clean-exit guard refusals).
    #[serde(default)]
    pub saturation_guard_fired: bool,
    pub final_pass_ran: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub forced_final_fallback_used: bool,
    pub final_pass_completion_tokens: Option<u32>,
    /// Countable finder tokens for this lane, filled at assembly
    /// (`from_tap` leaves 0: taps carry no usage).
    pub finder_tokens: u64,
    /// Distinct priority-set paths examined, filled at reap
    /// (`from_tap` leaves 0: taps carry no priority order).
    #[serde(default)]
    pub examined_priority_count: u32,
    /// Per-lane cache aggregates filled at assembly: summed
    /// `cache_read` and reported input legs present. Hit rate is
    /// `cache_read_tokens / input_leg_tokens` when positive.
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub input_leg_tokens: u64,
    /// Summed `execute_tool` wall (ms) in this lane, malformed/
    /// stubbed calls excluded. `Some(0)` = nothing timed on a
    /// launched lane; `None` = pre-existing/not echoed, never 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_exec_ms: Option<u64>,
    /// Summed `complete()` wall (ms) incl. in-client retries/
    /// backoff; presence rule same as `tool_exec_ms`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_send_ms: Option<u64>,
    /// Batch-saving numerator (ms): per tool-bearing round, summed
    /// executed durations minus the max (a one-call round saves 0).
    /// `Some(0)` = echoed zero saving; `None` = not echoed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_saving_ms: Option<u64>,
    /// Rounds executing ≥1 tool call; `0` = none (single-shot lanes).
    #[serde(default, skip_serializing_if = "u32_is_zero")]
    pub tool_rounds: u32,
    /// Widest tool-call vector observed on a tool round; `0` omitted.
    #[serde(default, skip_serializing_if = "u32_is_zero")]
    pub max_batch_width: u32,
    /// Repeated calls replaced with a duplicate-read stub; `0` omitted.
    #[serde(default, skip_serializing_if = "u32_is_zero")]
    pub duplicate_reads_stubbed: u32,
    /// Peak observed prompt tokens reported across sends; `0` omitted.
    #[serde(default, skip_serializing_if = "u64_is_zero")]
    pub peak_prompt_tokens: u64,
    /// Per-lane system-message stamp: sha256 over core pack +
    /// lane-focus segment + schema (operator instruction excluded).
    /// Empty = unstamped (`hash_unavailable`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub system_message_sha256: String,
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn u32_is_zero(value: &u32) -> bool {
    *value == 0
}

fn u64_is_zero(value: &u64) -> bool {
    *value == 0
}

impl CaptureLaneLoopStats {
    pub fn from_tap(lane: &str, stats: &FinderLoopStats) -> Self {
        Self {
            lane: lane.to_string(),
            rounds_run: stats.rounds_run,
            executed_calls: stats.executed_calls,
            stubbed_calls: stats.stubbed_calls,
            break_reason: match stats.break_reason {
                LoopBreakReason::Clean => CaptureLoopBreakReason::Clean,
                LoopBreakReason::Rounds => CaptureLoopBreakReason::Rounds,
                LoopBreakReason::Calls => CaptureLoopBreakReason::Calls,
                LoopBreakReason::ToolBytes => CaptureLoopBreakReason::ToolBytes,
                LoopBreakReason::Tokens => CaptureLoopBreakReason::Tokens,
                LoopBreakReason::Deadline => CaptureLoopBreakReason::Deadline,
                LoopBreakReason::Decode => CaptureLoopBreakReason::Decode,
                LoopBreakReason::NoProgressStrikes => CaptureLoopBreakReason::NoProgressStrikes,
                LoopBreakReason::NoProgressOccurrence => {
                    CaptureLoopBreakReason::NoProgressOccurrence
                }
                LoopBreakReason::NoProgressStagnation => {
                    CaptureLoopBreakReason::NoProgressStagnation
                }
                LoopBreakReason::Pool => CaptureLoopBreakReason::Pool,
                LoopBreakReason::ContextWindow => CaptureLoopBreakReason::ContextWindow,
            },
            first_repeat_round: stats.first_repeat_round,
            first_strike_round: stats.first_strike_round,
            repeat_pairs_distinct: stats.repeat_pairs_distinct,
            repeat_events_total: stats.repeat_events_total,
            max_pair_occurrences: stats.max_pair_occurrences,
            strikes_earned_total: stats.strikes_earned_total,
            stall_nudge_fired: stats.stall_nudge_fired,
            stall_nudge_outcome: match stats.stall_nudge_outcome {
                StallNudgeOutcome::NotFired => CaptureStallNudgeOutcome::NotFired,
                StallNudgeOutcome::CompliedNewEvidence => {
                    CaptureStallNudgeOutcome::CompliedNewEvidence
                }
                StallNudgeOutcome::RepeatedAgain => CaptureStallNudgeOutcome::RepeatedAgain,
                StallNudgeOutcome::FindingsEmitted => CaptureStallNudgeOutcome::FindingsEmitted,
                StallNudgeOutcome::LaneEndedOther => CaptureStallNudgeOutcome::LaneEndedOther,
            },
            diet_excuses_taken: stats.diet_excuses_taken,
            evidence_keys_distinct: stats.evidence_keys_distinct,
            paths_read_distinct: stats.paths_read_distinct,
            searches_with_hits_distinct: stats.searches_with_hits_distinct,
            results_empty_or_error: stats.results_empty_or_error,
            results_truncated: stats.results_truncated,
            token_nudge_50_fired: stats.token_nudge_50_fired,
            token_nudge_80_fired: stats.token_nudge_80_fired,
            context_window_nudge_fired: stats.context_window_nudge_fired,
            pool_nudge_fired: stats.pool_nudge_fired,
            coverage_token_nudge_35_fired: stats.coverage_token_nudge_35_fired,
            coverage_token_nudge_65_fired: stats.coverage_token_nudge_65_fired,
            saturation_guard_fired: stats.saturation_guard_fired,
            final_pass_ran: stats.final_pass_ran,
            forced_final_fallback_used: stats.forced_final_fallback_used,
            final_pass_completion_tokens: stats.final_pass_completion_tokens,
            finder_tokens: 0,
            examined_priority_count: 0,
            cache_read_tokens: 0,
            input_leg_tokens: 0,
            tool_exec_ms: stats.tool_exec_ms,
            model_send_ms: stats.model_send_ms,
            batch_saving_ms: stats.batch_saving_ms,
            tool_rounds: stats.tool_rounds,
            max_batch_width: stats.max_batch_width,
            duplicate_reads_stubbed: stats.duplicate_reads_stubbed,
            peak_prompt_tokens: stats.peak_prompt_tokens,
            system_message_sha256: stats.system_message_sha256.clone(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureTruncated {
    pub count: u32,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureFinderDrop {
    pub reason: String,
    /// Scrubbed and capped at 80 B at capture write.
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_finder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub severity: Option<Severity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureCluster {
    pub representative: CaptureRow,
    pub members: Vec<CaptureMember>,
    /// `"A"` | `"B"` | null, from the cluster tier.
    pub static_tier: Option<String>,
    pub representative_evidence_resolved: bool,
    /// Cap-bounded like `CaptureRow::union_n` (non-exempt
    /// representatives only); see that field.
    pub evidence_union_n: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureMember {
    pub finding_id: String,
    pub source_finder: String,
    pub category: String,
    pub severity: Severity,
    pub confidence: u8,
    pub static_tier: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureRow {
    pub finding_id: String,
    pub source_finder: String,
    pub category: String,
    pub title: String,
    /// Scrubbed finding body, capped at `MAX_FINDING_BODY_BYTES`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    pub path: Option<String>,
    pub line: Option<u32>,
    pub line_end: Option<u32>,
    pub symbol: Option<String>,
    /// Daemon-resolved evidence snippets (redacted at minting).
    pub evidence: Vec<Evidence>,
    /// Finder proposal, always present (capture join or own stamp).
    pub proposed_severity: Severity,
    pub effective_severity: Severity,
    pub finder_confidence: u8,
    pub evidence_resolved: bool,
    /// Post-dedupe representative evidence count: members append
    /// in priority order, skipping entries already present, capped
    /// at `MAX_EVIDENCE_PER_FINDING` (past the cap the count is the
    /// cap). Exempt representatives record only their own length.
    pub union_n: usize,
    pub verifier: Option<CaptureVerifier>,
    /// `verifier_error:<class>` from `GateErrorClass::as_str()`;
    /// error rows only, never on static-exempt rows.
    pub verifier_error: Option<String>,
    /// Verifier cited-span re-read outcome; `NotAttempted` when
    /// the read never ran. Dropped rows included.
    pub span_read: SpanReadOutcome,
    /// Decode tries entered (initial send = attempt 1 even if
    /// transport fails; deadline-stopped rows record 0). A
    /// repair-send failure leaves attempts at 1 while sends reaches 2.
    pub verify_attempts: u8,
    pub verify_sends: u32,
    pub verifier_model_reported: Option<String>,
    /// Lowercase wire name of the recorded effort; `None` before
    /// the first send and on static rows.
    pub verifier_effort: Option<String>,
    pub gate_action: String,
    /// `GateReason::as_str()` verbatim. Guarded rows carry
    /// `static_path_guard` from the producer's decision, not a
    /// capture-side heuristic.
    pub gate_reason: String,
    pub gate_secondary_reason: Option<String>,
    pub gate_stratum: Option<GateStratum>,
    pub persisted_severity: Option<Severity>,
    pub persisted_confidence: Option<u8>,
    /// `None` on error and pass-through rows.
    pub final_confidence: Option<u8>,
    /// Dedupe members absorbed into a dropped cluster representative
    /// (empty on persisted representatives, which carry `CaptureCluster::members`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub absorbed_members: Vec<CaptureMember>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureVerifier {
    pub verdict: Verification,
    pub confidence: u8,
    /// Re-scrubbed at capture write, capped 2048 B.
    pub rationale: String,
    pub category_agrees: bool,
}

/// Prep facts threaded into assembly (admission volume and
/// sampling echoes). The partial assembly writes all-zero facts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CapturePrepFacts {
    pub changed_files: u32,
    pub reviewable_files: u32,
    pub total_churn: u32,
    pub priority_set_size: u32,
    pub sampled: bool,
}

/// Count of a lane's distinct read paths inside the priority
/// set. `paths_read` is distinct-sorted, so a filter count is exact.
pub fn examined_priority_count(
    paths_read: &[String],
    priority_paths: &std::collections::HashSet<&str>,
) -> u32 {
    paths_read
        .iter()
        .filter(|path| priority_paths.contains(path.as_str()))
        .count() as u32
}

/// Assembly inputs. `clusters`, `verified`, `decisions` align
/// per cluster in run order; assembly zips them. Static-exempt
/// clusters carry a zero verifier row (recorded as no outcome).
pub struct CaptureAssembly<'a> {
    pub run_id: String,
    /// Stamp echo source (versions, gate flag, timestamps).
    pub meta_stamp: &'a RunMeta,
    pub degraded: bool,
    pub degraded_reason: Option<String>,
    pub finder_outcome: &'a FinderOutcome,
    pub clusters: &'a [Cluster],
    pub verified: &'a [VerifiedCluster],
    pub decisions: &'a [GateDecision],
    pub truncated: &'a TruncatedClusters,
    pub suspect_decode_failures: u32,
    /// Egress secret for the write-side re-scrubs.
    pub secret: Option<&'a str>,
    pub lane_usage: &'a [CaptureLaneUsage],
    pub lane_failures: &'a [LaneFailureRecord],
    pub lane_skips: &'a [CaptureLaneSkip],
    /// Per-lane loop stats aligned 1:1 with `lane_usage`;
    /// skipped lanes have no row.
    pub lane_loop_stats: &'a [CaptureLaneLoopStats],
    /// Resolved review token ceiling echo (`0` = uncapped).
    pub review_token_ceiling: u64,
    /// Bucket token wall echo (`0` = unlimited).
    pub bucket_token_wall: u64,
    pub synth_outcome: Option<String>,
    pub synth_attempts: u32,
    pub ceiling_pre_gate: bool,
    pub review_usd_ceiling_micro: u64,
    pub pooled_judged_micro_usd: u64,
    pub usd_unavailable_n: u32,
    pub prep_facts: CapturePrepFacts,
    pub leg_weight_stage: String,
    pub leg_weight_stamp: LegWeightStamp,
    pub synth_usage_responses: Vec<Option<TokenUsage>>,
    pub budget_preset: String,
    pub pull_request: u64,
    pub head_sha: String,
    pub merge_base_sha: String,
    /// Prep timings sidecar (never on the bundle itself);
    /// `None` = unmeasured.
    pub prep_timings: Option<super::prep::PrepTimings>,
    /// Verifier stage wall (ms); `None` = never entered.
    pub verifier_ms: Option<u64>,
    /// Synth stage wall (ms); `None` = never launched.
    pub synth_ms: Option<u64>,
    /// Closed-set route echo (host authoritative under OCI).
    pub route_class: String,
    pub repository: String,
    pub config_posture_sha256: String,
    pub gate_signal: Option<String>,
    pub coverage: Option<crate::review::CoverageMeta>,
}

impl std::fmt::Debug for CaptureAssembly<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CaptureAssembly")
            .field("secret", &self.secret.map(|_| "<redacted>"))
            .field("degraded", &self.degraded)
            .field("clusters", &self.clusters.len())
            .field("suspect_decode_failures", &self.suspect_decode_failures)
            .field("review_token_ceiling", &self.review_token_ceiling)
            .field("bucket_token_wall", &self.bucket_token_wall)
            .finish_non_exhaustive()
    }
}

fn tier_name(tier: super::static_analysis::Tier) -> String {
    match tier {
        super::static_analysis::Tier::A => "A".to_string(),
        super::static_analysis::Tier::B => "B".to_string(),
    }
}

// Countable finder tokens in a lane split (`None` responses count zero).
fn lane_finder_tokens(usage: &CaptureLaneUsage) -> u64 {
    usage
        .usage_responses
        .iter()
        .filter_map(|entry| entry.as_ref())
        .map(countable_tokens)
        .fold(0u64, u64::saturating_add)
}

// Per-lane cache-leg sums (visibility only): reported
// `cache_read` and input legs present. `None` responses count zero.
fn lane_cache_legs(usage: &CaptureLaneUsage) -> (u64, u64) {
    let mut cache_read_tokens: u64 = 0;
    let mut input_leg_tokens: u64 = 0;
    for entry in usage
        .usage_responses
        .iter()
        .filter_map(|entry| entry.as_ref())
    {
        cache_read_tokens = cache_read_tokens.saturating_add(entry.cache_read.unwrap_or(0));
        input_leg_tokens = input_leg_tokens
            .saturating_add(entry.input_uncached.unwrap_or(0))
            .saturating_add(entry.cache_read.unwrap_or(0))
            .saturating_add(entry.cache_write.unwrap_or(0));
    }
    (cache_read_tokens, input_leg_tokens)
}

/// Pooled finder-spend attribution (visibility only): pair usage
/// and stats rows by lane id, never position. Each paired row's
/// `finder_tokens` is filled; pooled (saturating sum) and dominant
/// (argmax lane, first in lane order wins ties, `None` when no row
/// spent) are computed over all usage rows.
fn attribute_finder_pool(
    lane_usage: &[CaptureLaneUsage],
    lane_loop_stats: &mut [CaptureLaneLoopStats],
) -> (u64, Option<String>) {
    let mut pooled: u64 = 0;
    let mut dominant: Option<(String, u64)> = None;
    for usage in lane_usage {
        let tokens = lane_finder_tokens(usage);
        pooled = pooled.saturating_add(tokens);
        if let Some(stats) = lane_loop_stats
            .iter_mut()
            .find(|row| row.lane == usage.lane)
        {
            stats.finder_tokens = tokens;
            // Cache-leg aggregates ride the same by-lane pairing.
            let (cache_read_tokens, input_leg_tokens) = lane_cache_legs(usage);
            stats.cache_read_tokens = cache_read_tokens;
            stats.input_leg_tokens = input_leg_tokens;
        }
        let beats = match &dominant {
            None => true,
            Some((_, best)) => tokens > *best,
        };
        if tokens > 0 && beats {
            dominant = Some((usage.lane.clone(), tokens));
        }
    }
    (pooled, dominant.map(|(lane, _)| lane))
}

/// Pure assembly: one run's outputs → the capture record. No I/O.
/// Pre-gate fields join the finder's `CandidateCapture` by finding
/// id when present; static rows resolve from their own stamps.
pub fn assemble_capture(input: CaptureAssembly<'_>) -> CaptureRecord {
    debug_assert_eq!(
        input.clusters.len(),
        input.verified.len(),
        "assembly inputs must align per cluster"
    );
    debug_assert_eq!(
        input.clusters.len(),
        input.decisions.len(),
        "assembly inputs must align per cluster"
    );
    debug_assert_eq!(
        input.lane_loop_stats.len(),
        input.lane_usage.len(),
        "loop stats align 1:1 with lane usage splits"
    );
    let secret = input.secret;
    let mut clusters_out: Vec<CaptureCluster> = Vec::new();
    let mut dropped: Vec<CaptureRow> = Vec::new();

    let mut persisted_clusters: Vec<CaptureCluster> = Vec::new();
    let mut dropped_rows: Vec<CaptureRow> = Vec::new();
    for (cluster, (verified, decision)) in input
        .clusters
        .iter()
        .zip(input.verified.iter().zip(input.decisions.iter()))
    {
        let rep = &cluster.representative;
        let joined = super::join_representative_capture(&input.finder_outcome.captures, rep);
        let proposed_severity = joined.map_or_else(
            || rep.proposed_severity.unwrap_or(rep.severity),
            |c| c.proposed_severity,
        );
        let finder_confidence = joined.map_or_else(
            || rep.finder_confidence.unwrap_or(rep.confidence),
            |c| c.finder_confidence,
        );
        let evidence_resolved = joined
            .map(|c| c.evidence_resolved)
            .unwrap_or_else(|| !rep.evidence.is_empty());
        let is_static_rep = rep.gate == Some(GateStratum::StaticExempt);

        let (verifier, verifier_error) = if is_static_rep {
            (None, None)
        } else {
            debug_assert!(
                !matches!(verified.half, VerifierHalf::Outcome { .. })
                    || verified.outcome.is_some()
                    || verified.sends == 0,
                "sent outcome rows must carry an outcome record"
            );
            match (&verified.half, &verified.outcome) {
                (
                    VerifierHalf::Outcome {
                        verdict,
                        confidence,
                        category_agrees,
                    },
                    Some(outcome),
                ) => (
                    Some(CaptureVerifier {
                        verdict: *verdict,
                        confidence: *confidence,
                        rationale: scrub_blob_field_capped(
                            &outcome.rationale,
                            secret,
                            crate::review::engine::verifier::VERIFIER_RATIONALE_BYTES,
                        ),
                        category_agrees: *category_agrees,
                    }),
                    None,
                ),
                (VerifierHalf::Error(class), _) => (None, Some(verifier_error_string(*class))),
                _ => (None, None),
            }
        };
        // Exhaustive match spells the lowercase wire names so a
        // future effort variant can never silently misrecord.
        let verifier_effort = verified.effort.map(|effort| {
            match effort {
                ReasoningEffort::None => "none",
                ReasoningEffort::Low => "low",
                ReasoningEffort::Medium => "medium",
                ReasoningEffort::High => "high",
            }
            .to_string()
        });

        let gate_reason = decision.reason.as_str().to_string();
        let body = (!rep.body.is_empty()).then(|| {
            scrub_blob_field_capped(&rep.body, secret, crate::review::MAX_FINDING_BODY_BYTES)
        });
        let members: Vec<CaptureMember> = cluster
            .members
            .iter()
            .map(|member| CaptureMember {
                finding_id: member.id.clone(),
                source_finder: member.source_finder.clone(),
                category: category_wire_name(member.category).to_string(),
                severity: member.severity,
                confidence: member.confidence,
                static_tier: static_tier_for(&member.source_finder).map(tier_name),
            })
            .collect();

        let mut row = CaptureRow {
            finding_id: rep.id.clone(),
            source_finder: rep.source_finder.clone(),
            category: category_wire_name(rep.category).to_string(),
            title: rep.title.clone(),
            body,
            path: rep.path.clone(),
            line: rep.line,
            line_end: rep.line_end,
            symbol: rep.symbol.clone(),
            evidence: rep.evidence.clone(),
            proposed_severity,
            effective_severity: rep.severity,
            finder_confidence,
            evidence_resolved,
            union_n: rep.evidence.len(),
            verifier,
            verifier_error,
            span_read: verified.span_read,
            verify_attempts: verified.attempts,
            verify_sends: verified.sends,
            verifier_model_reported: verified.model_reported.clone(),
            verifier_effort,
            gate_action: match decision.action {
                GateAction::Persist => "persist".to_string(),
                GateAction::Drop => "drop".to_string(),
            },
            gate_reason,
            gate_secondary_reason: decision
                .secondary_reason
                .map(|reason| reason.as_str().to_string()),
            gate_stratum: decision.gate_stratum,
            persisted_severity: decision.persisted_severity,
            persisted_confidence: decision.persisted_confidence,
            final_confidence: decision.final_confidence,
            absorbed_members: Vec::new(),
        };

        match decision.action {
            GateAction::Persist => persisted_clusters.push(CaptureCluster {
                representative: row,
                members,
                static_tier: cluster.static_tier.map(tier_name),
                representative_evidence_resolved: evidence_resolved,
                evidence_union_n: rep.evidence.len(),
            }),
            GateAction::Drop => {
                row.absorbed_members = members;
                dropped_rows.push(row);
            }
        }
    }
    clusters_out.append(&mut persisted_clusters);
    dropped.append(&mut dropped_rows);

    let finder_drops = input
        .finder_outcome
        .drops
        .iter()
        .map(|drop| {
            let path = drop.path.as_deref().and_then(|raw| {
                let scrubbed =
                    scrub_blob_field_capped(raw, secret, crate::review::MAX_FINDING_PATH_BYTES);
                crate::review::path_rejection_reason(&scrubbed)
                    .is_none()
                    .then_some(scrubbed)
            });
            CaptureFinderDrop {
                reason: drop.reason.to_string(),
                label: scrub_blob_field_capped(&drop.label, secret, 80),
                source_finder: drop.source_finder.clone(),
                severity: drop.severity,
                category: drop.category.clone(),
                confidence: drop.confidence.filter(|&c| c <= 100),
                path,
                line: drop.line.filter(|&l| l > 0),
                count: Some(drop.count),
            }
        })
        .collect();
    let mut lane_loop_stats = input.lane_loop_stats.to_vec();
    let (pooled_finder_tokens, dominant_finder_lane) =
        attribute_finder_pool(input.lane_usage, &mut lane_loop_stats);

    CaptureRecord {
        capture_schema_version: CAPTURE_SCHEMA_VERSION,
        run_id: input.run_id,
        review_run_id: String::new(),
        engine_version: input.meta_stamp.engine_version.clone(),
        rubric_version: input.meta_stamp.rubric_version,
        gate_ran: input.meta_stamp.gate_ran,
        degraded: input.degraded,
        degraded_reason: input.degraded_reason,
        started_at: input.meta_stamp.started_at,
        finished_at: input.meta_stamp.finished_at,
        finder_usage_responses: input.finder_outcome.usage_responses.clone(),
        verifier_usage_responses: input
            .verified
            .iter()
            .flat_map(|v| v.usage.iter().cloned())
            .collect(),
        suspect_decode_failures: input.suspect_decode_failures,
        truncated_clusters: CaptureTruncated {
            count: input.truncated.count,
            reason: input.truncated.reason.to_string(),
        },
        clusters: clusters_out,
        dropped,
        finder_drops,
        finder_lane_usage_responses: input.lane_usage.to_vec(),
        finder_lane_loop_stats: lane_loop_stats,
        lane_failures: input
            .lane_failures
            .iter()
            .map(|record| LaneFailureRecord {
                message: scrub_blob_field_capped(&record.message, secret, 80),
                ..record.clone()
            })
            .collect(),
        lane_skips: input.lane_skips.to_vec(),
        pooled_finder_tokens,
        dominant_finder_lane,
        review_token_ceiling: input.review_token_ceiling,
        bucket_token_wall: input.bucket_token_wall,
        synth_outcome: input.synth_outcome,
        synth_attempts: input.synth_attempts,
        ceiling_pre_gate: input.ceiling_pre_gate,
        review_usd_ceiling_micro: input.review_usd_ceiling_micro,
        pooled_judged_micro_usd: input.pooled_judged_micro_usd,
        usd_unavailable_n: input.usd_unavailable_n,
        changed_files: input.prep_facts.changed_files,
        reviewable_files: input.prep_facts.reviewable_files,
        total_churn: input.prep_facts.total_churn,
        priority_set_size: input.prep_facts.priority_set_size,
        sampled: input.prep_facts.sampled,
        leg_weight_stage: input.leg_weight_stage,
        leg_weight_stamp: input.leg_weight_stamp,
        synth_usage_responses: input.synth_usage_responses,
        budget_preset: input.budget_preset,
        pull_request: input.pull_request,
        head_sha: input.head_sha,
        merge_base_sha: input.merge_base_sha,
        prep_ms: input.prep_timings.map(|timings| timings.prep_ms),
        prep_listing_ms: input.prep_timings.map(|timings| timings.prep_listing_ms),
        prep_fetch_ms: input.prep_timings.map(|timings| timings.prep_fetch_ms),
        verifier_ms: input.verifier_ms,
        synth_ms: input.synth_ms,
        route_class: input.route_class,
        // Template stamp: pure function of this
        // binary's template constants (see the field doc).
        system_template_sha256: super::finder::system_template_sha256(),
        // Minimal provenance: this process ran the
        // engine (daemon in-process, worker under OCI), so
        // its own exe is the worker binary. The image
        // digest is host-known and stamped at envelope
        // persist; assembly never guesses it.
        worker_binary_sha256: worker_binary_sha256_cached(),
        image_digest: None,
        image_repo_digest: None,
        image_pin_digest: None,
        execution_regime: None,
        repository: input.repository,
        config_posture_sha256: input.config_posture_sha256,
        gate_signal: input.gate_signal,
        coverage: input.coverage,
    }
}

/// The single capture error-string site: `verifier_error:<class>`.
fn verifier_error_string(class: GateErrorClass) -> String {
    format!("verifier_error:{}", class.as_str())
}

/// Persist outcome; the store never returns `Err`.
#[derive(Clone, Debug)]
pub enum CapturePersist {
    Written(PathBuf),
    Skipped(&'static str),
}

/// The one stamp join site: validates the stamp name as a single
/// relative component (no separator, `.`/`..`, NUL, whitespace, or
/// `run-*.json` name) so it can never escape the capture dir or
/// masquerade as a record.
fn capture_schema_stamp_path(dir: &Path) -> Option<PathBuf> {
    let name = CAPTURE_SCHEMA_FILE_NAME;
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
        || name.chars().any(char::is_whitespace)
        || (name.starts_with("run-") && name.ends_with(".json"))
    {
        return None;
    }
    Some(dir.join(name))
}

/// Stamp content: trimmed decimal digits only; anything else is
/// malformed (`None`, scan fallback). Symlinks and non-regular
/// files also yield `None` instead of being followed/opened.
fn read_capture_schema_stamp(path: &Path) -> Option<u64> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => {}
        _ => return None,
    }
    let content = fs::read_to_string(path).ok()?;
    let trimmed = content.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    trimmed.parse::<u64>().ok()
}

/// True when any `run-*.json` record is newer than this binary's
/// version. Unparseable files are ignored.
fn capture_dir_has_future_schema(dir: &Path) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with("run-") || !name.ends_with(".json") {
            continue;
        }
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        let Ok(document) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            continue;
        };
        let version = document
            .get("capture_schema_version")
            .and_then(serde_json::Value::as_u64);
        if matches!(version, Some(v) if v > u64::from(CAPTURE_SCHEMA_VERSION)) {
            return true;
        }
    }
    false
}

/// Fail-soft store write to `<state_dir>/capture/run-<run_id>.json` (0600).
/// Forward-schema guard, stamp-accelerated: a newer stamp refuses
/// without scanning, an equal stamp skips the scan, and an older,
/// absent, or malformed stamp scans fully and upserts on clean
/// (best-effort). The upsert is load-bearing after a version bump.
pub fn persist_capture(
    state_dir: &Path,
    record: &CaptureRecord,
    review_run_id: &str,
) -> CapturePersist {
    // Write the claim ULID onto a clone at this seam; the caller's
    // record is never mutated and the file stem keeps `run_id`.
    let mut stamped = record.clone();
    stamped.review_run_id = review_run_id.to_string();
    let dir = state_dir.join(CAPTURE_DIR_NAME);
    match fs::symlink_metadata(&dir) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return CapturePersist::Skipped("capture_dir_refused");
            }
        }
        Err(_) => {
            #[cfg(unix)]
            let created = {
                use std::os::unix::fs::DirBuilderExt;
                fs::DirBuilder::new().mode(0o700).create(&dir)
            };
            #[cfg(not(unix))]
            let created = fs::create_dir(&dir);
            if created.is_err() {
                return CapturePersist::Skipped("capture_dir_unavailable");
            }
        }
    }

    let stamp_path = capture_schema_stamp_path(&dir);
    let stamp = stamp_path.as_deref().and_then(read_capture_schema_stamp);
    let current = u64::from(CAPTURE_SCHEMA_VERSION);
    match stamp {
        Some(version) if version > current => {
            return CapturePersist::Skipped("future_capture_schema");
        }
        Some(version) if version == current => {}
        _ => {
            if capture_dir_has_future_schema(&dir) {
                return CapturePersist::Skipped("future_capture_schema");
            }
            if let Some(path) = &stamp_path {
                let _ = atomic_write_0600(path, CAPTURE_SCHEMA_VERSION.to_string().as_bytes());
            }
        }
    }

    let path = dir.join(format!("run-{}.json", record.run_id));
    let Ok(data) = serde_json::to_vec(&stamped) else {
        return CapturePersist::Skipped("capture_write_failed");
    };
    match atomic_write_0600(&path, &data) {
        Ok(()) => CapturePersist::Written(path),
        Err(_) => CapturePersist::Skipped("capture_write_failed"),
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispositionFilter {
    #[default]
    All,
    Persisted,
    Dropped,
    FinderDrop,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BandFilter {
    #[default]
    All,
    High,
    Mid,
    Low,
}

/// Filter parameters for [`query_captures`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CaptureQueryFilter {
    pub repo: Option<String>,
    pub pr: Option<u64>,
    pub sha_prefix: Option<String>,
    pub run_id: Option<String>,
    pub disposition: DispositionFilter,
    pub band: BandFilter,
    pub reason: Option<String>,
    pub limit: Option<usize>,
}

/// One reconstructed candidate view from a persisted capture record
/// (persisted cluster representative, dropped cluster representative,
/// or pre-dedupe `finder_drop`). Absorbed dedupe members ride on their
/// cluster representative's `absorbed_members`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateView {
    pub run_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub review_run_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub repository: String,
    pub pull_request: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub head_sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finder_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verifier_model: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub system_template_sha256: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub config_posture_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_signal: Option<String>,
    /// `"persisted"`, `"dropped"`, or `"finder_drop"`.
    pub disposition: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_secondary_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_stratum: Option<GateStratum>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finding_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_finder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub severity: Option<Severity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposed_severity: Option<Severity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persisted_severity: Option<Severity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finder_confidence: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persisted_confidence: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_confidence: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub band: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verifier_verdict: Option<Verification>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verifier_confidence: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verifier_error: Option<String>,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_end: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub absorbed_members: Vec<CaptureMember>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureQueryCounts {
    pub persisted: usize,
    pub dropped: usize,
    pub finder_drop: usize,
    pub absorbed_members: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureQueryResult {
    pub runs_scanned: usize,
    pub runs_matched: usize,
    pub unreadable_files: usize,
    pub total_matched: usize,
    pub truncated: bool,
    pub counts: CaptureQueryCounts,
    pub candidates: Vec<CandidateView>,
}

/// Confidence band label: `high` (≥70), `mid` (40..=69), `low` (<40).
pub fn confidence_band(confidence: u8) -> &'static str {
    if confidence >= 70 {
        "high"
    } else if confidence >= 40 {
        "mid"
    } else {
        "low"
    }
}

fn lane_model_for(record: &CaptureRecord, source_finder: Option<&str>) -> Option<String> {
    if let Some(lane) = source_finder {
        if let Some(found) = record
            .finder_lane_usage_responses
            .iter()
            .find(|u| u.lane == lane && !u.model_used.is_empty())
        {
            return Some(found.model_used.clone());
        }
    }
    record
        .finder_lane_usage_responses
        .iter()
        .find(|u| !u.model_used.is_empty())
        .map(|u| u.model_used.clone())
}

fn candidate_from_row(
    record: &CaptureRecord,
    row: &CaptureRow,
    disposition: &str,
    absorbed_members: Vec<CaptureMember>,
) -> CandidateView {
    let confidence = row
        .final_confidence
        .or(row.persisted_confidence)
        .unwrap_or(row.finder_confidence);
    CandidateView {
        run_id: record.run_id.clone(),
        review_run_id: record.review_run_id.clone(),
        repository: record.repository.clone(),
        pull_request: record.pull_request,
        head_sha: record.head_sha.clone(),
        started_at: record.started_at,
        finished_at: record.finished_at,
        finder_model: lane_model_for(record, Some(&row.source_finder)),
        verifier_model: row.verifier_model_reported.clone(),
        system_template_sha256: record.system_template_sha256.clone(),
        config_posture_sha256: record.config_posture_sha256.clone(),
        gate_signal: record.gate_signal.clone(),
        disposition: disposition.to_string(),
        reason: row.gate_reason.clone(),
        gate_secondary_reason: row.gate_secondary_reason.clone(),
        gate_stratum: row.gate_stratum,
        finding_id: Some(row.finding_id.clone()),
        source_finder: Some(row.source_finder.clone()),
        category: Some(row.category.clone()),
        severity: Some(row.effective_severity),
        proposed_severity: Some(row.proposed_severity),
        persisted_severity: row.persisted_severity,
        confidence: Some(confidence),
        finder_confidence: Some(row.finder_confidence),
        persisted_confidence: row.persisted_confidence,
        final_confidence: row.final_confidence,
        band: Some(confidence_band(confidence).to_string()),
        verifier_verdict: row.verifier.as_ref().map(|v| v.verdict),
        verifier_confidence: row.verifier.as_ref().map(|v| v.confidence),
        verifier_error: row.verifier_error.clone(),
        title: row.title.clone(),
        body: row.body.clone(),
        path: row.path.clone(),
        line: row.line,
        line_end: row.line_end,
        symbol: row.symbol.clone(),
        count: None,
        absorbed_members,
    }
}

/// Reconstruct every candidate in one capture record in stable order:
/// persisted cluster representatives (carrying `cluster.members`),
/// dropped cluster representatives (carrying `row.absorbed_members`),
/// and pre-dedupe `finder_drops`.
pub fn reconstruct_run_candidates(record: &CaptureRecord) -> Vec<CandidateView> {
    let mut out = Vec::with_capacity(
        record.clusters.len() + record.dropped.len() + record.finder_drops.len(),
    );
    for cluster in &record.clusters {
        out.push(candidate_from_row(
            record,
            &cluster.representative,
            "persisted",
            cluster.members.clone(),
        ));
    }
    for row in &record.dropped {
        out.push(candidate_from_row(
            record,
            row,
            "dropped",
            row.absorbed_members.clone(),
        ));
    }
    for drop in &record.finder_drops {
        out.push(CandidateView {
            run_id: record.run_id.clone(),
            review_run_id: record.review_run_id.clone(),
            repository: record.repository.clone(),
            pull_request: record.pull_request,
            head_sha: record.head_sha.clone(),
            started_at: record.started_at,
            finished_at: record.finished_at,
            finder_model: lane_model_for(record, drop.source_finder.as_deref()),
            verifier_model: None,
            system_template_sha256: record.system_template_sha256.clone(),
            config_posture_sha256: record.config_posture_sha256.clone(),
            gate_signal: record.gate_signal.clone(),
            disposition: "finder_drop".to_string(),
            reason: drop.reason.clone(),
            gate_secondary_reason: None,
            gate_stratum: None,
            finding_id: None,
            source_finder: drop.source_finder.clone(),
            category: drop.category.clone(),
            severity: drop.severity,
            proposed_severity: None,
            persisted_severity: None,
            confidence: drop.confidence,
            finder_confidence: drop.confidence,
            persisted_confidence: None,
            final_confidence: None,
            band: drop.confidence.map(|c| confidence_band(c).to_string()),
            verifier_verdict: None,
            verifier_confidence: None,
            verifier_error: None,
            title: drop.label.clone(),
            body: None,
            path: drop.path.clone(),
            line: drop.line,
            line_end: None,
            symbol: None,
            count: drop.count,
            absorbed_members: Vec::new(),
        });
    }
    out
}

fn record_matches_filter(record: &CaptureRecord, filter: &CaptureQueryFilter) -> bool {
    if let Some(repo) = filter.repo.as_deref() {
        if !record.repository.eq_ignore_ascii_case(repo) {
            return false;
        }
    }
    if let Some(pr) = filter.pr {
        if record.pull_request != pr {
            return false;
        }
    }
    if let Some(prefix) = filter.sha_prefix.as_deref() {
        let head = record.head_sha.to_ascii_lowercase();
        if !head.starts_with(&prefix.to_ascii_lowercase()) {
            return false;
        }
    }
    if let Some(run_id) = filter.run_id.as_deref() {
        let matches_capture_id = record.run_id == run_id;
        let matches_review_id = !record.review_run_id.is_empty() && record.review_run_id == run_id;
        if !matches_capture_id && !matches_review_id {
            return false;
        }
    }
    true
}

fn candidate_matches_filter(candidate: &CandidateView, filter: &CaptureQueryFilter) -> bool {
    let disp_ok = match filter.disposition {
        DispositionFilter::All => true,
        DispositionFilter::Persisted => candidate.disposition == "persisted",
        DispositionFilter::Dropped => candidate.disposition == "dropped",
        DispositionFilter::FinderDrop => candidate.disposition == "finder_drop",
    };
    if !disp_ok {
        return false;
    }
    let band_ok = match filter.band {
        BandFilter::All => true,
        BandFilter::High => candidate.band.as_deref() == Some("high"),
        BandFilter::Mid => candidate.band.as_deref() == Some("mid"),
        BandFilter::Low => candidate.band.as_deref() == Some("low"),
    };
    if !band_ok {
        return false;
    }
    if let Some(reason) = filter.reason.as_deref() {
        if !candidate.reason.eq_ignore_ascii_case(reason) {
            return false;
        }
    }
    true
}

/// Read-only scan of `<state_dir>/capture/run-*.json` without taking
/// any daemon lock. Unreadable or corrupt files are skipped and
/// counted in `unreadable_files`; files are scanned newest-first by
/// ULID filename.
pub fn query_captures(state_dir: &Path, filter: &CaptureQueryFilter) -> CaptureQueryResult {
    let mut result = CaptureQueryResult::default();
    let dir = state_dir.join(CAPTURE_DIR_NAME);
    match fs::symlink_metadata(&dir) {
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
        Ok(_) => {
            result.unreadable_files = 1;
            return result;
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return result,
        Err(_) => {
            result.unreadable_files = 1;
            return result;
        }
    }
    let Ok(entries) = fs::read_dir(&dir) else {
        result.unreadable_files = 1;
        return result;
    };
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with("run-") || !name.ends_with(".json") {
            continue;
        }
        files.push((name.to_string(), path));
    }
    // Reverse lexical order puts newest ULID runs first, deterministically.
    files.sort_by(|a, b| b.0.cmp(&a.0));

    for (_, path) in files {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            result.unreadable_files += 1;
            continue;
        };
        if !meta.is_file() || meta.file_type().is_symlink() {
            result.unreadable_files += 1;
            continue;
        }
        let Ok(bytes) = fs::read(&path) else {
            result.unreadable_files += 1;
            continue;
        };
        let Ok(record) = serde_json::from_slice::<CaptureRecord>(&bytes) else {
            result.unreadable_files += 1;
            continue;
        };
        result.runs_scanned += 1;
        if !record_matches_filter(&record, filter) {
            continue;
        }
        result.runs_matched += 1;
        for candidate in reconstruct_run_candidates(&record) {
            if !candidate_matches_filter(&candidate, filter) {
                continue;
            }
            match candidate.disposition.as_str() {
                "persisted" => result.counts.persisted += 1,
                "dropped" => result.counts.dropped += 1,
                "finder_drop" => result.counts.finder_drop += 1,
                _ => {}
            }
            result.counts.absorbed_members += candidate.absorbed_members.len();
            result.total_matched += 1;
            if filter
                .limit
                .is_none_or(|limit| result.candidates.len() < limit)
            {
                result.candidates.push(candidate);
            } else {
                result.truncated = true;
            }
        }
    }
    result
}
