//! Per-run capture record (2.1 Step F): the versioned
//! record the sweep (2.4) measures from. Pure assembly
//! from one run's outputs (`assemble_capture`) plus the
//! fail-soft store (`persist_capture`); the `run_engine`
//! tap and caller persistence wiring land with slice 6,
//! which calls these seams and changes neither. The
//! `Deserialize` read side (#712) serves the OCI binary
//! host tail, which re-validates container-supplied
//! captures against these types before persisting; the
//! in-process path never reads a capture back.
//!
//! Hygiene invariants: no finding body text is ever carried
//! (rows are built field-by-field; `FindingV3.body` is never
//! read), verifier rationales and finder-drop labels are
//! re-scrubbed through the shared composition at write,
//! and capture IO can never fail a review (the store
//! returns `Skipped`, never `Err`).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

use super::dedupe::{Cluster, TruncatedClusters};
use super::finder::{
    CapturedDrop, FinderLoopStats, FinderOutcome, LoopBreakReason, StallNudgeOutcome,
};
use super::r#loop::countable_tokens;
use super::static_analysis::static_tier_for;
use super::synth::scrub_blob_field_capped;
use super::verifier::{SpanReadOutcome, VerifiedCluster};
use crate::infra::config::UsdRates;
use crate::infra::install::atomic_write_0600;
use crate::llm::types::ReasoningEffort;
use crate::review::gate::{GateAction, GateDecision, GateErrorClass, VerifierHalf};
use crate::review::{
    category_wire_name, Evidence, GateStratum, LaneFailureRecord, RunMetaV3, Severity, TokenUsage,
    Verification,
};

/// Capture record schema version (own versioning, bumped
/// only with a writer-side shape change). v2 adds the
/// non-Option `span_read` outcome on every row; v1 rows
/// carry no such key, absent by version definition. v3
/// adds the lane-strata fields (order 6); v4 adds the
/// per-lane loop stats (#581); v5 adds the truncated-result
/// count to each stats row (D6); v6 adds pooled
/// finder-spend attribution (L4-S1: per-lane `finder_tokens`
/// on stats rows plus pooled/dominant/ceiling/wall on the
/// record — visibility only, nothing enforces against
/// these fields); v7 adds the `no_progress_stagnation`
/// break reason (#572 F2); v8 is the consolidated bump:
/// USD legs/witnesses plus #562 slice-6 producers and USD
/// visibility echoes (CAD-119; serde-defaulted, so v≤7
/// payloads still read), the `review_run_id` claim stamp
/// (GT2), and the `degraded_reason` echo (CP4 P2) — that
/// combined diff landed as a single assignment at 8. v9
/// adds `pool_nudge_fired` to each stats row (L4-S2: the
/// shared-pool 75% nudge, CAD-118 — visibility only; the
/// pool still does not stop lanes); v10 adds the `pool`
/// break reason (L4-S3: the pool drain-stop is the first
/// pool-applied stop — a new break-reason value on the wire
/// mirrors the v7 precedent); v11 added the leg-weight
/// stamp echo (`leg_weight_stage` + `leg_weight_stamp`;
/// serde-defaulted, visibility only — paired-replay arm
/// reconstruction) and the L2-S5 prep facts
/// (changed/reviewable file counts, total churn,
/// priority-set size, sampled flag, plus
/// `examined_priority_count` per stats row; CAD-111) on
/// parallel branches; the #749 merge ships the prep facts
/// as v12 (which also carries the T5b diff-size echoes:
/// `reviewable_files`/`total_churn` are the #737 bucket
/// inputs under their shorter names); v13 adds the remaining
/// T5 telemetry echoes (#737): per-response
/// `tool_calls`/`legs_incomplete_reasons` and finder
/// prompt-part/diet hooks on the usage rows, the synth usage
/// list, per-lane cache-leg aggregates, the `budget_preset`
/// echo, and the denormalised PR/head/merge-base trio (all
/// serde-defaulted, visibility only); v14 adds the #682
/// per-stage usage/USD legs on the run meta (finder pooled /
/// verifier / synth token aggregates plus per-stage judged
/// micro, serde-defaulted, visibility only); v15 adds the
/// H0-ECHO timing/retry echoes (CAD-191, visibility only):
/// per-lane `tool_exec_ms`/`model_send_ms`/`batch_saving_ms`
/// (`Option`, `Some(0)` = echoed measured zero on launched
/// lanes, absent = pre-bump) plus `tool_rounds` on the stats
/// rows, per-run `prep_ms`/`prep_listing_ms`/`prep_fetch_ms`/
/// `verifier_ms`/`synth_ms` stage walls (`Option`: absent =
/// stage never entered or unmeasured) and the closed-set
/// `route_class` echo on the record, and per-response
/// `http_attempts`/`retry_sleep_ms` on the usage rows
/// (serde-defaulted, skip-at-default); v15 also carries
/// the J-7d two-hash template stamps (`system_template_sha256`
/// on the record, `system_message_sha256` on each stats row;
/// serde-defaulted, skip-at-empty — empty = pre-stamp
/// cohort, read as `hash_unavailable` by the aggregator);
/// v15 also carries the minimal PR-H5a provenance stamps
/// (`worker_binary_sha256` stamped at assembly from the
/// assembling process's own exe, `image_digest` host-stamped
/// under OCI at envelope persist; both serde-defaulted
/// `Option`, absent = unstamped / no image in regime);
/// the current assignment is 15.
pub const CAPTURE_SCHEMA_VERSION: u32 = 15;
/// Capture directory name under the daemon state dir.
/// The store and the retention prune leg consume this
/// const; the snapshot exclusion pins the same literal
/// via the H6 test.
pub const CAPTURE_DIR_NAME: &str = "capture";
/// Schema stamp file inside the capture dir: its content is
/// the decimal [`CAPTURE_SCHEMA_VERSION`] this directory was
/// last scanned clean at. The name is deliberately not
/// `run-*.json`, so the retention prune (regular
/// `run-*.json` files only) never removes it and the
/// forward-schema scan never parses it as a record. The
/// single `dir.join` site validates this name as one
/// relative component (no separator, no `.`/`..`, no NUL,
/// no whitespace, never a `run-*.json` name) before use.
pub const CAPTURE_SCHEMA_FILE_NAME: &str = "SCHEMA";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureRecord {
    pub capture_schema_version: u32,
    /// ULID; also the persisted file's name stem.
    pub run_id: String,
    /// Queue-claim ULID (history's `review_run_id`), stamped
    /// by `persist_capture` at the write seam so captures join
    /// deterministically to their history row (GT2); empty on
    /// pre-v8 rows read back and on records never persisted
    /// through the seam. `run_id` above stays the file stem.
    #[serde(default)]
    pub review_run_id: String,
    /// Provenance echo of the run meta (never a stratum input).
    pub engine_version: String,
    /// Rubric stamp as written to the blob (echo).
    pub rubric_version: Option<u32>,
    pub gate_ran: bool,
    pub degraded: bool,
    /// Scrubbed degraded-driver reason echo (CP4 P2/F-D1):
    /// the same note the published summary carries; `None`
    /// when the run did not degrade and on the partial path.
    #[serde(default)]
    pub degraded_reason: Option<String>,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    /// Per-stage usage kept separate, never merged (DV-8).
    pub finder_usage_responses: Vec<Option<TokenUsage>>,
    /// Per-finding concat in cluster order.
    pub verifier_usage_responses: Vec<Option<TokenUsage>>,
    /// Per-item finder decode failures (R-G4 sink). Presence
    /// and type land here; the finder seam counter is wired
    /// by slice 6.
    pub suspect_decode_failures: u32,
    pub truncated_clusters: CaptureTruncated,
    /// Persisted clusters, in run order.
    pub clusters: Vec<CaptureCluster>,
    /// Gate-dropped rows, full minus body text.
    pub dropped: Vec<CaptureRow>,
    /// Finder conversion drops: reason + scrubbed label.
    pub finder_drops: Vec<CaptureFinderDrop>,
    /// Per-lane finder usage splits in lane order; the
    /// concatenation equals `finder_usage_responses`.
    pub finder_lane_usage_responses: Vec<CaptureLaneUsage>,
    /// Per-lane loop aggregates (#581), aligned 1:1 with
    /// `finder_lane_usage_responses` (same lane order).
    pub finder_lane_loop_stats: Vec<CaptureLaneLoopStats>,
    /// Verbatim echo of the published wire records.
    pub lane_failures: Vec<LaneFailureRecord>,
    /// Lanes that never launched, in lane order.
    pub lane_skips: Vec<CaptureLaneSkip>,
    /// L4-S1 pooled finder-spend attribution over the
    /// completed-lane usage splits above (visibility
    /// only; nothing enforces against these fields):
    /// summed countable finder tokens, the dominant
    /// (argmax) lane, and the resolved review ceiling /
    /// bucket token wall echoes (`0` = uncapped ceiling /
    /// unlimited wall).
    pub pooled_finder_tokens: u64,
    pub dominant_finder_lane: Option<String>,
    pub review_token_ceiling: u64,
    pub bucket_token_wall: u64,
    /// Synth-stage outcome discriminant (`accepted` /
    /// `fallback:f*`); `None` on partial captures where the
    /// synth stage never ran (#562 slice 6).
    pub synth_outcome: Option<String>,
    /// Synth attempts actually sent (0 = stage never launched).
    pub synth_attempts: u32,
    /// A token/USD ceiling kept the verifier gate off at the
    /// pre-gate launch check (#562 slice 6).
    pub ceiling_pre_gate: bool,
    /// Resolved USD ceiling echo in micro-USD (`0` = unset);
    /// visibility only, mirrors `review_token_ceiling`.
    pub review_usd_ceiling_micro: u64,
    /// Pooled judged USD spend across stages at capture time
    /// (visibility only; nothing enforces against it).
    pub pooled_judged_micro_usd: u64,
    /// L2-S5 prep facts (v12, visibility only): raw changed
    /// file count (reviewable + prep-skipped), so admission
    /// volume is measurable from captures alone.
    #[serde(default)]
    pub changed_files: u32,
    /// Reviewable file count (v12): the bucket-derivation
    /// input (`prep.changed_files.len()`), kept distinct
    /// from `changed_files` above so skip volume stays
    /// visible as the difference.
    #[serde(default)]
    pub reviewable_files: u32,
    /// Total reviewable churn (v12): added plus deleted
    /// lines across included files (the bucket-derivation
    /// `C` companion to `reviewable_files`).
    #[serde(default)]
    pub total_churn: u32,
    /// Priority-set size (v12): the L2 sampled-set cap the
    /// coverage report judged against
    /// (`min(reviewable, ceil(0.4 x calls))`).
    #[serde(default)]
    pub priority_set_size: u32,
    /// Sampling engaged (v12): the priority set was smaller
    /// than the reviewable set; a sampled posting is
    /// partial by the CAD-94 precedence, never clean.
    #[serde(default)]
    pub sampled: bool,
    /// Leg-weight stage in force for the run's reporting
    /// (`reporting` until the enforcement slice lands; empty
    /// on captures predating the stamp). Paired replay joins
    /// on this plus `leg_weight_stamp` to reconstruct the arm
    /// (base-card ratios; limits on the stamp type);
    /// visibility only.
    #[serde(default)]
    pub leg_weight_stage: String,
    /// Exact leg-weight arm parameters in force (milli =
    /// per-mille of the stage model's input rate), echoed at
    /// assembly. Visibility only — nothing enforces against
    /// these fields.
    #[serde(default)]
    pub leg_weight_stamp: LegWeightStamp,
    /// Synth-stage usage rows (T5c remainder, #737): the
    /// completed call's row when a launched send produced a
    /// response, a `None` placeholder when no launched send
    /// produced a usable usage row (every send failed before
    /// a response, or the response carried no usage). Empty
    /// when synth never launched and on pre-v13 rows.
    /// Visibility only: the meta billed figure
    /// keeps pooling the single retained synth row exactly as
    /// before.
    #[serde(default)]
    pub synth_usage_responses: Vec<Option<TokenUsage>>,
    /// Resolved `budget_preset` echo (snake_case wire name;
    /// empty on pre-v13/partial rows). Visibility only.
    #[serde(default)]
    pub budget_preset: String,
    /// Denormalised review identity (F8, #737): PR number
    /// (`0` = unstamped), head SHA and merge-base SHA (empty =
    /// unstamped), echoed from the prep target so captures
    /// join to history even after history rows prune.
    /// Visibility only.
    #[serde(default)]
    pub pull_request: u64,
    #[serde(default)]
    pub head_sha: String,
    #[serde(default)]
    pub merge_base_sha: String,
    /// Prep stage wall (ms) and its listing-vs-fetch split
    /// (H0-ECHO estimators; fetch = per-file `diff_file` awaits
    /// plus in-loop cap classification/parsing). `None` =
    /// unmeasured (pre-bump row, or prep timings never threaded
    /// — e.g. a container capture the host did not stamp).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prep_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prep_listing_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prep_fetch_ms: Option<u64>,
    /// Verifier stage wall (ms) around the whole
    /// `verify_clusters` call. `None` = stage never entered
    /// (gate off, empty verifiable set, pre-entry deadline).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verifier_ms: Option<u64>,
    /// Synth stage wall (ms) around `run_synth` (includes its
    /// post-response scrub/gates). `None` = synth never
    /// launched (`no_call` F5/F6 fallbacks).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synth_ms: Option<u64>,
    /// Endpoint-class route echo: closed classifier over the
    /// configured gateway base URL (`"local"` | `"private"` |
    /// `"public"`); empty = unstamped (no base URL in scope).
    /// Never the raw URL/host.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub route_class: String,
    /// Run-level template stamp (J-7d, v15): sha256 hex over
    /// the lane-invariant template bytes (core pack ‖ schema
    /// section, exactly as assembled in `build_messages`) —
    /// the H0-AGG no-pooling cell axis. Empty = unstamped
    /// (pre-stamp cohort; the aggregator reads it as
    /// `hash_unavailable`, never pooled with stamped rows).
    /// Lane focus and the operator instruction are excluded
    /// by construction. Stamped by both assemblies (the
    /// bytes are compile-time constants of this binary, so
    /// assembly-time stamping equals prime-build stamping).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub system_template_sha256: String,
    /// Provenance stamp (PR-H5a minimal, v15): sha256 hex of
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
    /// Acquired OCI image identity (PR-H5a minimal, v15):
    /// the runtime-inspection image id of the image the
    /// worker ran in, host-stamped at envelope persist from
    /// the executor's acquisition facts. Distinct from the
    /// configured image pin (never guessed from config).
    /// `None` in-process (no image in regime), on
    /// pre-stamp rows, and whenever no acquired digest was
    /// threaded to the persist seam.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_digest: Option<String>,
}

/// Process-lifetime cache for [`worker_binary_sha256`]: the
/// running binary cannot change identity under a live
/// process, so the exe is hashed once per process.
fn worker_binary_sha256_cached() -> Option<String> {
    use std::sync::OnceLock;
    static CACHE: OnceLock<Option<String>> = OnceLock::new();
    CACHE.get_or_init(worker_binary_sha256_uncached).clone()
}

/// Streaming sha256 hex of the current executable, `None`
/// on any IO failure (stamp degrades to unstamped, never
/// fails the capture).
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

/// Leg-weight reporting stage in force until the enforcement
/// slice lands (its stages bump this stamp; replay treats an
/// unknown stage as non-reconstructable rather than guessing).
pub const LEG_WEIGHT_STAGE_REPORTING: &str = "reporting";

/// Exact leg-weight arm parameters in force, echoed into
/// every capture so paired replay reconstructs each arm
/// byte-exactly. Milli = per-mille of the stage model's
/// catalogue input rate, from the base rate card only (the
/// long-context tier is config, not stamped — a known
/// reconstruction limit). `None` = no rate card in force for
/// that stage (or a declared-free model).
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

/// Stamp the leg-weight arm in force from the stage rate
/// cards (cache-write defaults to the input rate, mirroring
/// the pricing engine's `effective_rates` base tier).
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

/// One lane's finder usage split.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureLaneUsage {
    pub lane: String,
    pub model_used: String,
    pub usage_responses: Vec<Option<TokenUsage>>,
}

/// One lane that never launched, with the pinned skip
/// reason string.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureLaneSkip {
    pub lane: String,
    pub reason: String,
}

/// Wire form of [`LoopBreakReason`] (snake_case); mirrored
/// exhaustively in `from_tap` so the two enums cannot drift.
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
}

/// Wire form of [`StallNudgeOutcome`]; see above.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureStallNudgeOutcome {
    NotFired,
    CompliedNewEvidence,
    RepeatedAgain,
    FindingsEmitted,
    LaneEndedOther,
}

/// One launched lane's loop aggregates (#581): counts, bools,
/// closed enums, and round indices only — no model-supplied
/// text (no arguments, patterns, pair keys, or results), so
/// the stats need no scrubbing at write.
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
    /// v9 (L4-S2); serde-defaulted so pre-v9 rows decode (E1).
    #[serde(default)]
    pub pool_nudge_fired: bool,
    pub final_pass_ran: bool,
    pub final_pass_completion_tokens: Option<u32>,
    /// Countable finder tokens for this lane, filled by
    /// assembly from the matching lane's usage row
    /// (`from_tap` leaves 0: taps carry no usage).
    pub finder_tokens: u64,
    /// Distinct priority-set paths this lane examined
    /// (v12, L2-S5), filled by the engine reap from the
    /// tap's read set (`from_tap` leaves 0: taps carry no
    /// priority order).
    #[serde(default)]
    pub examined_priority_count: u32,
    /// Per-lane cache-leg aggregates (T5e, #737), filled by
    /// assembly like `finder_tokens`: summed reported
    /// `cache_read` over the lane's responses, and the summed
    /// reported input legs (`input_uncached + cache_read +
    /// cache_write`, present legs only). The lane hit rate is
    /// `cache_read_tokens / input_leg_tokens` when the
    /// denominator is positive. `0` on tap rows and pre-v13
    /// payloads.
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub input_leg_tokens: u64,
    /// Summed wall time of executed `execute_tool` awaits in
    /// this lane (ms; malformed-args and stubbed calls
    /// excluded). `Some(_)` on every launched Ok lane
    /// (`Some(0)` when nothing was timed — single-shot lanes);
    /// absent/`None` = pre-bump/not-echoed, never measured 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_exec_ms: Option<u64>,
    /// Summed wall time of `client.complete()` awaits in this
    /// lane (ms), loop rounds + forced-final pass; includes
    /// in-client HTTP retries/backoff sleeps (the sleep share
    /// is disclosed per response by `retry_sleep_ms`). Same
    /// presence rule as `tool_exec_ms`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_send_ms: Option<u64>,
    /// Exact-path batch-saving numerator (H0-AGG E2): Σ over
    /// tool-bearing rounds of (Σ executed durations − max
    /// executed duration) in this lane (ms), computed from the
    /// real measured per-call durations of each serially
    /// executed round — the wall the round would have saved
    /// under execution-only batching. A one-call round saves
    /// exactly 0 at any tool share. `Some(0)` = echoed, zero
    /// saving (all batches size 1, or no call ever executed);
    /// absent/`None` = not echoed (pre-bump row).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_saving_ms: Option<u64>,
    /// Rounds in this lane that executed ≥1 tool call (E2
    /// denominator companion; batch-1 rounds count). `0` =
    /// none executed (single-shot lanes, pre-bump rows).
    #[serde(default, skip_serializing_if = "u32_is_zero")]
    pub tool_rounds: u32,
    /// Per-lane system-message stamp (J-7d, v15): sha256 hex
    /// over core pack + lane-focus segment + schema section
    /// for this lane, stamped at prime-build (operator
    /// instruction excluded by construction). Empty =
    /// unstamped (pre-stamp cohort / tap default; the
    /// aggregator reads it as `hash_unavailable`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub system_message_sha256: String,
}

/// `skip_serializing_if` predicate for the v15 `tool_rounds`
/// field (mirror of the `review/mod.rs` T5 predicates).
fn u32_is_zero(value: &u32) -> bool {
    *value == 0
}

impl CaptureLaneLoopStats {
    /// Map one lane's tapped stats to its capture row.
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
            pool_nudge_fired: stats.pool_nudge_fired,
            final_pass_ran: stats.final_pass_ran,
            final_pass_completion_tokens: stats.final_pass_completion_tokens,
            finder_tokens: 0,
            examined_priority_count: 0,
            cache_read_tokens: 0,
            input_leg_tokens: 0,
            tool_exec_ms: stats.tool_exec_ms,
            model_send_ms: stats.model_send_ms,
            batch_saving_ms: stats.batch_saving_ms,
            tool_rounds: stats.tool_rounds,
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

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureFinderDrop {
    pub reason: String,
    /// Scrubbed and capped at 80 B at capture write.
    pub label: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureCluster {
    pub representative: CaptureRow,
    pub members: Vec<CaptureMember>,
    /// "A" | "B" | null, from the slice-2 cluster tier.
    pub static_tier: Option<String>,
    pub representative_evidence_resolved: bool,
    /// Cap-bounded like `CaptureRow::union_n` (dedupe's
    /// evidence cap, non-exempt representatives only); see
    /// that field.
    pub evidence_union_n: usize,
}

/// Provenance-only member record (no gate fields).
#[derive(Clone, Debug, Serialize, Deserialize)]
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
    /// Title retained; body text is never carried (N1).
    pub title: String,
    pub path: Option<String>,
    pub line: Option<u32>,
    pub line_end: Option<u32>,
    pub symbol: Option<String>,
    /// Daemon-resolved evidence snippets (redacted at minting).
    pub evidence: Vec<Evidence>,
    /// Finder proposal, always present (resolved at assembly
    /// from the capture join or the finding's own stamp).
    pub proposed_severity: Severity,
    /// Post-stage-2 effective severity.
    pub effective_severity: Severity,
    pub finder_confidence: u8,
    pub evidence_resolved: bool,
    /// Post-dedupe representative evidence count. Non-exempt
    /// representatives keep their own entries first, then
    /// each absorbed member in priority order (that member's
    /// entries in their existing order), skipping an entry
    /// already present, and stop appending at
    /// `MAX_EVIDENCE_PER_FINDING`: past that cap the recorded
    /// count is the cap, not the uncapped count of distinct
    /// entries. Exempt representatives record only their own
    /// evidence length; member evidence is not appended.
    pub union_n: usize,
    /// Decoded verifier outcome (outcome rows only).
    pub verifier: Option<CaptureVerifier>,
    /// `verifier_error:<class>` snake_case, single-sourced
    /// from `GateErrorClass::as_str()` (§4 ruling); error
    /// rows only, and never on static-exempt rows.
    pub verifier_error: Option<String>,
    /// Verifier cited-span re-read outcome (closed enum,
    /// externally tagged); threaded from the cluster's
    /// `VerifiedCluster`, dropped rows included.
    /// `NotAttempted` when the read never ran.
    pub span_read: SpanReadOutcome,
    /// Decode tries entered: the initial send counts as
    /// attempt 1 even when transport fails before any decode
    /// runs; a repair-send failure leaves attempts at 1 (one
    /// decode ran) while sends reaches 2. Rows stopped by
    /// the deadline before any send record 0.
    pub verify_attempts: u8,
    /// `complete()` calls at the verifier layer.
    pub verify_sends: u32,
    pub verifier_model_reported: Option<String>,
    /// Lowercase wire name of the effort the producing
    /// constructor recorded; `None` before the first send
    /// and on static rows.
    pub verifier_effort: Option<String>,
    /// "persist" | "drop".
    pub gate_action: String,
    /// `GateReason::as_str()` verbatim. Guarded
    /// merge-conflict-marker rows carry `static_path_guard`
    /// because wiring marks their decision with
    /// `GateReason::StaticPathGuard` at the producer (the
    /// former capture-side heuristic lives there now).
    pub gate_reason: String,
    pub gate_secondary_reason: Option<String>,
    pub gate_stratum: Option<GateStratum>,
    pub persisted_severity: Option<Severity>,
    pub persisted_confidence: Option<u8>,
    /// None on error and pass-through rows (C1).
    pub final_confidence: Option<u8>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureVerifier {
    pub verdict: Verification,
    pub confidence: u8,
    /// Re-scrubbed at capture write (N2), capped 2048 B.
    pub rationale: String,
    pub category_agrees: bool,
}

/// L2-S5 prep facts threaded into assembly (v12): the
/// admission-volume and sampling-engagement echoes recorded
/// on every capture record. Computed by the engine from the
/// prep bundle and coverage report; the partial assembly
/// writes all-zero facts by construction (it takes none).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CapturePrepFacts {
    /// Raw changed files (reviewable + prep-skipped).
    pub changed_files: u32,
    /// Reviewable files (bucket-derivation input).
    pub reviewable_files: u32,
    /// Total reviewable churn (added + deleted lines).
    pub total_churn: u32,
    /// Priority-set cap the coverage report judged against.
    pub priority_set_size: u32,
    /// Sampling engaged (priority set < reviewable set).
    pub sampled: bool,
}

/// Count of a lane's distinct read paths that fall inside
/// the priority set (L2-S5 per-lane examined-priority echo).
/// `paths_read` is distinct-sorted by tap construction, so
/// a plain filter count is exact.
pub fn examined_priority_count(
    paths_read: &[String],
    priority_paths: &std::collections::HashSet<&str>,
) -> u32 {
    paths_read
        .iter()
        .filter(|path| priority_paths.contains(path.as_str()))
        .count() as u32
}

/// Assembly inputs. `clusters`, `verified`, and `decisions`
/// are aligned per cluster in run order (caller-owned
/// precondition, mirroring `GateInput`'s); assembly zips
/// them. Static-exempt clusters carry a zero verifier row
/// (attempts/sends 0) which assembly records as no verifier
/// outcome and no error string.
pub struct CaptureAssembly<'a> {
    pub run_id: String,
    /// Stamp echo source (`engine_version`, `rubric_version`,
    /// `gate_ran`, run timestamps).
    pub meta_stamp: &'a RunMetaV3,
    pub degraded: bool,
    /// Scrubbed degraded-driver reason (CP4 P2); echoed
    /// onto the record beside `degraded`.
    pub degraded_reason: Option<String>,
    pub finder_outcome: &'a FinderOutcome,
    pub clusters: &'a [Cluster],
    pub verified: &'a [VerifiedCluster],
    pub decisions: &'a [GateDecision],
    pub truncated: &'a TruncatedClusters,
    pub suspect_decode_failures: u32,
    /// Egress secret for the write-side re-scrubs (rationale,
    /// finder-drop labels).
    pub secret: Option<&'a str>,
    /// Per-lane usage splits in lane order.
    pub lane_usage: &'a [CaptureLaneUsage],
    /// Lane-failure echo source (the wire records verbatim).
    pub lane_failures: &'a [LaneFailureRecord],
    /// Lanes that never launched, in lane order.
    pub lane_skips: &'a [CaptureLaneSkip],
    /// Per-lane loop stats aligned 1:1 with `lane_usage`
    /// (same lane order; skipped lanes have no row).
    pub lane_loop_stats: &'a [CaptureLaneLoopStats],
    /// Resolved review token ceiling echo (`0` = uncapped);
    /// recorded for pooled-attribution visibility only.
    pub review_token_ceiling: u64,
    /// Bucket token wall echo (`0` = unlimited); same.
    pub bucket_token_wall: u64,
    /// Synth outcome discriminant echo (slice 6); see
    /// [`CaptureRecord::synth_outcome`].
    pub synth_outcome: Option<String>,
    /// Synth attempts sent (slice 6).
    pub synth_attempts: u32,
    /// Ceiling pre-gate fact (slice 6).
    pub ceiling_pre_gate: bool,
    /// Resolved USD ceiling echo, micro-USD (`0` = unset).
    pub review_usd_ceiling_micro: u64,
    /// Pooled judged USD spend echo, micro-USD.
    pub pooled_judged_micro_usd: u64,
    /// L2-S5 prep facts echo (v12).
    pub prep_facts: CapturePrepFacts,
    /// Leg-weight stamp echo inputs (reporting slice);
    /// recorded verbatim onto the record.
    pub leg_weight_stage: String,
    pub leg_weight_stamp: LegWeightStamp,
    /// Synth usage rows echo (T5c remainder, #737); recorded
    /// verbatim onto the record.
    pub synth_usage_responses: Vec<Option<TokenUsage>>,
    /// Resolved `budget_preset` echo (snake_case wire name);
    /// recorded verbatim onto the record.
    pub budget_preset: String,
    /// Denormalised PR/head/merge-base trio echo (F8, #737)
    /// from the prep target; recorded verbatim onto the record.
    pub pull_request: u64,
    pub head_sha: String,
    pub merge_base_sha: String,
    /// H0-ECHO prep timings sidecar (threaded from the
    /// daemon-side `build_prep_timed` call; never on the prep
    /// bundle itself). `None` = unmeasured.
    pub prep_timings: Option<super::prep::PrepTimings>,
    /// H0-ECHO verifier stage wall (ms); `None` = the stage
    /// never entered.
    pub verifier_ms: Option<u64>,
    /// H0-ECHO synth stage wall (ms); `None` = synth never
    /// launched.
    pub synth_ms: Option<u64>,
    /// H0-ECHO closed-set route echo (host value authoritative
    /// under OCI; see `llm::client::route_class`).
    pub route_class: String,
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

/// Countable finder tokens in one lane's usage split
/// (blind `None` responses count zero).
fn lane_finder_tokens(usage: &CaptureLaneUsage) -> u64 {
    usage
        .usage_responses
        .iter()
        .filter_map(|entry| entry.as_ref())
        .map(countable_tokens)
        .fold(0u64, u64::saturating_add)
}

/// T5e per-lane cache-leg sums over one lane's usage split
/// (visibility only): reported `cache_read`, and the reported
/// input legs present (`input_uncached + cache_read +
/// cache_write`). Blind `None` responses contribute zero.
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

/// L4-S1 pooled finder-spend attribution over the lane
/// strata (visibility only): pair usage and stats rows by
/// lane id — never position, so a stats-less lane (e.g. a
/// single-pass outcome) cannot misattribute its tokens to
/// a neighbour in release builds either. Each paired stats
/// row's `finder_tokens` is filled, and `(pooled,
/// dominant)` are computed over ALL usage rows (pooled is
/// the saturating sum; dominant the argmax lane, first in
/// lane order wins ties, `None` when no row spent).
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
            // T5e (#737): the lane's cache-leg aggregates ride
            // the same by-lane pairing.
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

/// Pure assembly: one run's outputs → the capture record.
/// No I/O. Pre-gate fields join the finder's
/// `CandidateCapture` by finding id when one exists (LLM
/// rows); static rows have no capture join and resolve
/// proposed/finder-confidence/evidence-resolved from the
/// finding's own stamps.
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
        let joined = input
            .finder_outcome
            .captures
            .iter()
            .find(|c| c.finding.id == rep.id);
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
        // Threaded from the producing constructor; the
        // exhaustive match spells the lowercase wire names
        // so a future effort variant can never silently
        // misrecord (and never `Debug`'s CamelCase).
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

        let row = CaptureRow {
            finding_id: rep.id.clone(),
            source_finder: rep.source_finder.clone(),
            category: category_wire_name(rep.category).to_string(),
            title: rep.title.clone(),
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
        };

        match decision.action {
            GateAction::Persist => persisted_clusters.push(CaptureCluster {
                representative: row,
                members: cluster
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
                    .collect(),
                static_tier: cluster.static_tier.map(tier_name),
                representative_evidence_resolved: evidence_resolved,
                evidence_union_n: rep.evidence.len(),
            }),
            GateAction::Drop => dropped_rows.push(row),
        }
    }
    clusters_out.append(&mut persisted_clusters);
    dropped.append(&mut dropped_rows);

    let finder_drops = input
        .finder_outcome
        .drops
        .iter()
        .map(|drop| CaptureFinderDrop {
            reason: drop.reason.to_string(),
            label: scrub_blob_field_capped(&drop.label, secret, 80),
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
        // J-7d template stamp: pure function of this
        // binary's template constants (see the field doc).
        system_template_sha256: super::finder::system_template_sha256(),
        // PR-H5a minimal provenance: this process ran the
        // engine (daemon in-process, worker under OCI), so
        // its own exe is the worker binary. The image
        // digest is host-known and stamped at envelope
        // persist; assembly never guesses it.
        worker_binary_sha256: worker_binary_sha256_cached(),
        image_digest: None,
    }
}

/// Partial assembly inputs: the strata gathered before a
/// fatal lane error refused publication. No completed-run
/// fields exist here by construction.
pub struct PartialCaptureAssembly<'a> {
    pub run_id: String,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    /// Completed-lane usage splits in lane order.
    pub lane_usage: &'a [CaptureLaneUsage],
    /// Lanes that never launched, in lane order.
    pub lane_skips: &'a [CaptureLaneSkip],
    /// Lane-failure echo source (the wire records verbatim).
    pub lane_failures: &'a [LaneFailureRecord],
    /// Finder drops from completed lanes.
    pub finder_drops: &'a [CapturedDrop],
    /// Per-lane loop stats aligned 1:1 with `lane_usage`.
    pub lane_loop_stats: &'a [CaptureLaneLoopStats],
    pub truncated: &'a TruncatedClusters,
    pub suspect_decode_failures: u32,
    /// Egress secret for the finder-drop label re-scrub.
    pub secret: Option<&'a str>,
    /// Resolved review token ceiling echo (`0` = uncapped);
    /// recorded for pooled-attribution visibility only.
    pub review_token_ceiling: u64,
    /// Bucket token wall echo (`0` = unlimited); same.
    pub bucket_token_wall: u64,
    /// Resolved USD ceiling echo, micro-USD (`0` = unset).
    pub review_usd_ceiling_micro: u64,
    /// Pooled judged USD spend over the lane splits,
    /// micro-USD (synth never ran on this path).
    pub pooled_judged_micro_usd: u64,
    /// Leg-weight stamp echo inputs (reporting slice);
    /// recorded verbatim onto the record.
    pub leg_weight_stage: String,
    pub leg_weight_stamp: LegWeightStamp,
    /// H0-ECHO prep timings sidecar; `None` = unmeasured.
    /// Verifier/synth walls are `None` by construction on the
    /// partial path (the stages never ran) and are not threaded.
    pub prep_timings: Option<super::prep::PrepTimings>,
    /// H0-ECHO closed-set route echo, when derivable.
    pub route_class: String,
}

impl std::fmt::Debug for PartialCaptureAssembly<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PartialCaptureAssembly")
            .field("secret", &self.secret.map(|_| "<redacted>"))
            .field("lane_usage", &self.lane_usage.len())
            .field("lane_skips", &self.lane_skips.len())
            .field("lane_loop_stats", &self.lane_loop_stats.len())
            .field("finder_drops", &self.finder_drops.len())
            .field("suspect_decode_failures", &self.suspect_decode_failures)
            .field("review_token_ceiling", &self.review_token_ceiling)
            .field("bucket_token_wall", &self.bucket_token_wall)
            .finish_non_exhaustive()
    }
}

/// Pure partial assembly: pre-failure strata → a record
/// that never reads as a completed run (`degraded` true,
/// no gate, no rubric, no verifier or cluster rows). The
/// whole-run finder usage is the lane-split concatenation.
pub fn assemble_partial_capture(input: PartialCaptureAssembly<'_>) -> CaptureRecord {
    debug_assert_eq!(
        input.lane_loop_stats.len(),
        input.lane_usage.len(),
        "loop stats align 1:1 with lane usage splits"
    );
    let finder_usage_responses: Vec<Option<TokenUsage>> = input
        .lane_usage
        .iter()
        .flat_map(|entry| entry.usage_responses.iter().cloned())
        .collect();
    let finder_drops = input
        .finder_drops
        .iter()
        .map(|drop| CaptureFinderDrop {
            reason: drop.reason.to_string(),
            label: scrub_blob_field_capped(&drop.label, input.secret, 80),
        })
        .collect();
    let mut lane_loop_stats = input.lane_loop_stats.to_vec();
    let (pooled_finder_tokens, dominant_finder_lane) =
        attribute_finder_pool(input.lane_usage, &mut lane_loop_stats);
    CaptureRecord {
        capture_schema_version: CAPTURE_SCHEMA_VERSION,
        run_id: input.run_id,
        review_run_id: String::new(),
        engine_version: super::synth::ENGINE_VERSION.to_string(),
        rubric_version: None,
        gate_ran: false,
        degraded: true,
        degraded_reason: None,
        started_at: input.started_at,
        finished_at: input.finished_at,
        finder_usage_responses,
        verifier_usage_responses: Vec::new(),
        suspect_decode_failures: input.suspect_decode_failures,
        truncated_clusters: CaptureTruncated {
            count: input.truncated.count,
            reason: input.truncated.reason.to_string(),
        },
        clusters: Vec::new(),
        dropped: Vec::new(),
        finder_drops,
        finder_lane_usage_responses: input.lane_usage.to_vec(),
        finder_lane_loop_stats: lane_loop_stats,
        lane_failures: input
            .lane_failures
            .iter()
            .map(|record| LaneFailureRecord {
                message: scrub_blob_field_capped(&record.message, input.secret, 80),
                ..record.clone()
            })
            .collect(),
        lane_skips: input.lane_skips.to_vec(),
        pooled_finder_tokens,
        dominant_finder_lane,
        review_token_ceiling: input.review_token_ceiling,
        bucket_token_wall: input.bucket_token_wall,
        // Pre-failure path: synth never ran, gate never
        // reached; USD echoes price the lane splits only.
        synth_outcome: None,
        synth_attempts: 0,
        ceiling_pre_gate: false,
        review_usd_ceiling_micro: input.review_usd_ceiling_micro,
        pooled_judged_micro_usd: input.pooled_judged_micro_usd,
        // Partial path: no prep facts exist pre-publication;
        // the v12 fields read as their zero defaults.
        changed_files: 0,
        reviewable_files: 0,
        total_churn: 0,
        priority_set_size: 0,
        sampled: false,
        leg_weight_stage: input.leg_weight_stage,
        leg_weight_stamp: input.leg_weight_stamp,
        // T5 echoes (#737): unstamped on the partial path by
        // construction (no synth, no prep target in scope).
        synth_usage_responses: Vec::new(),
        budget_preset: String::new(),
        pull_request: 0,
        head_sha: String::new(),
        merge_base_sha: String::new(),
        prep_ms: input.prep_timings.map(|timings| timings.prep_ms),
        prep_listing_ms: input.prep_timings.map(|timings| timings.prep_listing_ms),
        prep_fetch_ms: input.prep_timings.map(|timings| timings.prep_fetch_ms),
        verifier_ms: None,
        synth_ms: None,
        route_class: input.route_class,
        // J-7d template stamp: same binary-constant stamp
        // as the completed path (completed lanes built
        // their prime from these bytes); per-lane message
        // stamps ride the tapped stats rows.
        system_template_sha256: super::finder::system_template_sha256(),
        // PR-H5a partial rule: the assembling process ran
        // the completed lanes, so it stamps its own exe
        // (worker-side partial = worker hash, never a
        // surviving host's); unreadable exe = unstamped.
        worker_binary_sha256: worker_binary_sha256_cached(),
        image_digest: None,
    }
}

/// The single capture error-string site: snake_case class
/// via the slice-0 `as_str()` table, one hop (§4 ruling).
fn verifier_error_string(class: GateErrorClass) -> String {
    format!("verifier_error:{}", class.as_str())
}

/// Persist outcome. The store never returns `Err`: callers
/// warn on `Skipped` and continue on the blob alone (H4).
#[derive(Clone, Debug)]
pub enum CapturePersist {
    Written(PathBuf),
    Skipped(&'static str),
}

/// The one stamp join site: validates
/// [`CAPTURE_SCHEMA_FILE_NAME`] as a single relative
/// component (no separator, no `.`/`..`, no NUL, no
/// whitespace, never a `run-*.json` name) so the stamp can
/// never escape the capture dir or masquerade as a record.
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

/// Stamp content: trimmed decimal digits only. Empty,
/// non-digit, or overflowing content is malformed and
/// yields `None` (scan fallback — fail toward scanning,
/// never toward skipping). A symlink at the stamp path is
/// never followed for the read, and neither is a
/// non-regular file (FIFO/device/socket): both yield
/// `None` (scan fallback) instead of following the link
/// or blocking in `open`.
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

/// Forward-schema scan (H3): true when any existing
/// `run-*.json` record carries a version newer than this
/// binary's const. Unparseable files are ignored, exactly
/// as before the stamp existed.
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

/// Fail-soft store write:
/// `<state_dir>/capture/run-<run_id>.json` via the shared
/// `atomic_write_0600` primitive (0600 by construction).
///
/// Forward-schema guard (H3), stamp-accelerated: the SCHEMA
/// stamp records the version this dir was last scanned
/// clean at. A stamp newer than the const refuses the
/// persist without scanning; a stamp equal to the const
/// skips the scan; an absent, malformed, or older stamp
/// falls back to the full scan and, on a clean scan,
/// upserts the stamp to the current const (best-effort —
/// a stamp-write error never fails a persist that already
/// scanned clean; the next persist simply rescans). The
/// upsert-on-older branch is load-bearing: without it a
/// future bump would leave an older stamp silently
/// disabling the scan while newer records accumulate.
pub fn persist_capture(
    state_dir: &Path,
    record: &CaptureRecord,
    review_run_id: &str,
) -> CapturePersist {
    // GT2 join stamp: the claim ULID is written onto a clone
    // at this one seam (both complete and partial paths); the
    // caller's record is never mutated, and the file stem
    // keeps the capture's own `run_id`.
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
