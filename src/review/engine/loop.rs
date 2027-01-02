//! Budgeted finder tool loop.
//!
//! Rounds, calls, tool bytes, total tokens, and wall-clock
//! all bound the loop (bucketed by diff size; see below);
//! tool results are diet-shaped append-only at ingest
//! — newly appended results may be truncated
//! before their first send, but already-sent history is
//! never rewritten. Cancellation is checked between rounds
//! and calls.
//! Enforcement is cooperative: finder, verifier, and
//! synth sends race the wall-clock deadline (in-flight
//! futures drop at the deadline), but an in-flight request is not
//! selected against the cancel token, so one request can
//! still overshoot a cancel by up to the per-request
//! timeout (300 s). Outcomes stay correct (a merge cancel
//! routes to skip once the engine returns).
//! Tool results are untrusted data on every round. Malformed
//! tool-call arguments become a per-call tool error
//! (`Rejected(InvalidArgs)`), never a whole-response failure.
//! A semantic no-progress detector breaks straight to
//! the final pass only when the same action+observation pair
//! repeats with zero evidence growth across multiple strikes:
//! a re-read recovering a diet-truncated result, or
//! any round that grows the evidence set, never trips it.
//! Convergence nudges key off token spend and detector
//! stalls — never rounds-left, since rounds are a backstop
//! — and carry a daemon-side inventory of the lane's
//! evidence so far. (The lab-gated coverage
//! prototype is the sole rounds-keyed exception; see
//! `coverage_nudge_should_fire`.) Termination is otherwise
//! purely model-volunteered and exhaustion becomes the
//! common path at quadratic resend cost. On exhaustion a
//! two-tier forced-final pass asks for findings from
//! gathered evidence: Tier 1 keeps the tool-round prefix
//! with `tool_choice: "none"` (retried once on transient
//! failure), and an optional single Tier 2 strict fallback
//! runs on HTTP 400, spurious tool calls, empty content, or
//! decode failure. If decoding still fails, the finder
//! degrades to an empty, explicitly-incomplete outcome — the
//! run never hangs and never silently drops the review. Only
//! cancellation propagates.

use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hasher};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde_json::Value;

use super::finder::{
    build_messages_with_prime_budget, drop_from_capture, effective_diet_retain_bytes,
    effective_prime_trim_budget_bytes, heading_safe_path, parse_candidates, resolve_candidates,
    system_message_sha256, untrusted_block, CandidateCapture, CapturedDrop, FinderInputs,
    FinderLoopStats, FinderOutcome, LoopBreakReason, StallNudgeOutcome, DEFAULT_MAX_PROMPT_TOKENS,
    DROP_OVER_CAP, PROMPT_BYTES_PER_TOKEN,
};
use super::lanes::{LaneDef, MAX_FINDINGS_PER_LANE};
use super::prep::PrepBundle;
use super::synth::truncate_bytes;
use super::tool_exec::{
    canonical_arguments, elapsed_ms, execute_reply_batch, invalid_args, string_arg, BatchContext,
    CallOutcome, FreezeKind, LaunchGate, ToolExecutor,
};
use super::tools::{RepoTools, ToolResult};
use crate::infra::config::{BudgetPreset, ExpertLimits};
use crate::infra::error::{scrub, CaduceusError};
use crate::llm::client::{redact_secret_value, ChatClient};
use crate::llm::types::{ChatMessage, ChatRequest, ChatResponse, ReasoningEffort, ToolCall};
use crate::review::{TokenUsage, MAX_MODEL_NAME_BYTES};

/// Bucketed loop budgets by diff size: (rounds, calls, tool
/// bytes, total tokens, diet retention keys) per bucket.
/// Rounds and token walls land together because, at
/// measured burn rates, token walls bound lanes before
/// the rounds budgets (the verifier/gate threshold reads
/// the same bucket token wall via `budgets.max_tokens`).
///
/// Derivation (2026-12-18 v4 captures, 27 runs/81 lanes;
/// re-rated 2026-12-19 on the v8 refresh, 31 captures/93
/// lanes): pooled Kaplan–Meier rounds-to-clean t95=30 at
/// v4 and S(40)=0 at v8 (t50=21, t95=34), giving rounds
/// 40/56/72/96; token walls = rounds x tok/round p95 +
/// final-pass p95 (~32k). The measured rate drifted with
/// the model (v4 p95 31.1k -> v8 p95 54,472 tok/round
/// excluding the final pass; p50 34.1k; 17:21-19:41 GMT
/// 18 Dec 2026, current model and caps), giving walls
/// 1.3M/1.8M/2.6M/3.4M (rate 31.1k for B0/B1, 35k planning
/// for B2/B3) -> 2.2M/3.1M/4.0M/5.3M at the v8 pooled p95
/// for every bucket (derived-exact 2,211,033 / 3,082,585 /
/// 3,954,137 / 5,261,465, rounded to the nearest 100k).
/// B2/B3 remain provisional: v8 B2 lanes n=14, B3 n=0
/// (censored by design), so no bucket-stratified rate
/// exists yet — revisit at >=20-lane refreshes.
/// Sensitivity: at a 35k rate the derived
/// walls would be 1.43M/1.99M/2.55M/3.39M, binding first
/// on B0/B1 only.
/// The walls are per-lane. The pooled review ceiling
/// (default 20M; pool cap = min(ceiling - verifier carve,
/// wall x lanes)) sits above the B3 worst-case pool so
/// normal reviews never hit a ceiling-bound pool inversion.
/// Typical pooled spend (v8 p50 1.82M, p95 3.81M) stays
/// well under the cap.
/// Calls = rounds x4 planning factor.
///
/// Bucket edges (reviewable files F, churn C): B0
/// F<=5/<=250, B1 F<=15/<=1500, B2 F<=60/<=6000, else B3.
/// Edges are anchored to researched PR-size percentiles,
/// NOT calibratable from dogfood captures (captures log
/// no F/C) — do not present them as measured. Settling
/// evidence: admission-time F/C logging plus v5 soak
/// distributions.
///
/// Diet retention keys scale with the bucket (5/8/10/12
/// distinct coverage keys retained verbatim per lane;
/// design values pending soak diet-excuse rates — not
/// measured). The cumulative verbatim-byte bound also scales
/// by bucket (128/192/256/256 KiB; see `DIET_RETAIN_BYTES_B*`).
/// Micro bucket (≤5 files, ≤250 churn).
pub const BUCKET_B0: (usize, usize, usize, u64, usize) = (40, 160, 2 * 1024 * 1024, 2_200_000, 5);
/// Standard bucket (≤15 files, ≤1500 churn).
pub const BUCKET_B1: (usize, usize, usize, u64, usize) = (56, 224, 3 * 1024 * 1024, 3_100_000, 8);
/// Large bucket (≤60 files, ≤6000 churn).
pub const BUCKET_B2: (usize, usize, usize, u64, usize) = (72, 288, 4 * 1024 * 1024, 4_000_000, 10);
/// Heavy bucket (above B2 bounds; sampling governs coverage).
pub const BUCKET_B3: (usize, usize, usize, u64, usize) = (96, 384, 4 * 1024 * 1024, 5_300_000, 12);

/// Cumulative verbatim tool-result byte budgets by bucket
/// (`diet_history` charges locked messages before `shape_from`
/// against this cap before allowing new verbatim appends).
pub const DIET_RETAIN_BYTES_B0: usize = 128 * 1024;
pub const DIET_RETAIN_BYTES_B1: usize = 192 * 1024;
pub const DIET_RETAIN_BYTES_B2: usize = 256 * 1024;
pub const DIET_RETAIN_BYTES_B3: usize = 256 * 1024;

/// Default cumulative verbatim tool-result byte budget matching a
/// bucket's `diet_retain_keys` tier.
pub const fn diet_retain_bytes_for_keys(diet_retain_keys: usize) -> usize {
    if diet_retain_keys <= 5 {
        DIET_RETAIN_BYTES_B0
    } else if diet_retain_keys <= 8 {
        DIET_RETAIN_BYTES_B1
    } else if diet_retain_keys <= 10 {
        DIET_RETAIN_BYTES_B2
    } else {
        DIET_RETAIN_BYTES_B3
    }
}

/// Loop limits plus the wall-clock deadline.
#[derive(Clone, Copy, Debug)]
pub struct LoopBudgets {
    pub max_rounds: usize,
    pub max_calls: usize,
    pub max_tool_bytes: usize,
    /// Total-token ceiling per finder run, counted per
    /// response (prompt+completion; see `countable_tokens`).
    /// `0` disables the ceiling (tests/back-compat).
    pub max_tokens: u64,
    /// Per-send prompt-token limit for the active model
    /// (`context_window - output_cap - safety_margin`). `0`
    /// disables the context-window guard and proportional
    /// prime/diet byte clamping.
    pub max_prompt_tokens: u64,
    /// Distinct coverage keys whose newest tool result
    /// stays verbatim in the resent-history diet
    /// (`diet_history`); bucket-scaled (5/8/10/12).
    pub diet_retain_keys: usize,
    /// Cumulative byte budget across locked verbatim tool
    /// results plus newly kept winners in `diet_history`;
    /// bucket-scaled (128/192/256/256 KiB).
    pub diet_retain_bytes: usize,
    /// Token-keyed coverage inventory nudges (production
    /// posture via `review.coverage_token_nudge`
    /// at engine entry): one-shot changed-files inventory at
    /// 35% and 65% of the lane token ceiling while under half
    /// the changed set is examined. Firing is capture-recorded
    /// in the lane tap row. Default `false`.
    pub coverage_token_nudge: bool,
    /// Saturation-aware clean-exit guard (production
    /// posture via `review.saturation_clean_exit_guard`):
    /// a first model-volunteered final answer at under half
    /// coverage with evidence still growing is refused once —
    /// one coverage inventory nudge, then the loop continues.
    /// Saturated evidence (consecutive zero-growth rounds)
    /// exits clean immediately. Firing is capture-recorded.
    /// Default `false`.
    pub saturation_clean_exit_guard: bool,
    /// Execution-only batching switch: when true, one
    /// reply's independent calls launch through the batched
    /// path behind the run-owned semaphore and serve in call
    /// order (byte-identical to serial given same results).
    /// Struct default `false`; production ORs this with
    /// `review.tool_batching` (default `true`) at engine entry.
    /// Rollback = flip the config off.
    pub tool_batching: bool,
    pub deadline: Option<Instant>,
}

impl Default for LoopBudgets {
    fn default() -> Self {
        Self::tiered(0, 0)
    }
}

impl LoopBudgets {
    /// Budgets for a diff with `changed_files` reviewable
    /// files and `churn` reviewable added+deleted lines
    /// (both from prep at the loop seam): the smallest
    /// bucket whose both bounds hold, else B3.
    pub fn tiered(changed_files: usize, churn: usize) -> Self {
        Self::bucketed(
            changed_files,
            churn,
            BudgetPreset::Recommended,
            &ExpertLimits::default(),
        )
    }

    /// Budgets for a diff under an explicit budget preset
    /// (bucket selection as [`Self::tiered`]). `Frugal` scales
    /// geometry-preserving: rounds
    /// ×0.6 floored at 30 — the measured pooled t90
    /// rounds-to-clean — with tokens/calls scaled by the same
    /// effective ratio, so token walls still bind after rounds
    /// at measured burn rates; tool bytes unchanged. `Expert`
    /// keeps recommended walls with `limits` replacing single
    /// fields. `diet_retain_keys` is bucket-scaled and
    /// preset-independent.
    pub fn bucketed(
        changed_files: usize,
        churn: usize,
        preset: BudgetPreset,
        limits: &ExpertLimits,
    ) -> Self {
        let (
            (bucket_rounds, bucket_calls, bucket_tool_bytes, bucket_tokens, diet_retain_keys),
            diet_retain_bytes,
        ) = if changed_files <= 5 && churn <= 250 {
            (BUCKET_B0, DIET_RETAIN_BYTES_B0)
        } else if changed_files <= 15 && churn <= 1500 {
            (BUCKET_B1, DIET_RETAIN_BYTES_B1)
        } else if changed_files <= 60 && churn <= 6000 {
            (BUCKET_B2, DIET_RETAIN_BYTES_B2)
        } else {
            (BUCKET_B3, DIET_RETAIN_BYTES_B3)
        };
        let (max_rounds, max_calls, max_tokens) = match preset {
            BudgetPreset::Recommended | BudgetPreset::Expert => {
                (bucket_rounds, bucket_calls, bucket_tokens)
            }
            BudgetPreset::Frugal => {
                // (3, 5) nominal; (3, 4) where the 30-round floor
                // binds (B0), keeping tokens/calls on the same
                // effective ratio as rounds.
                let (num, den): (usize, usize) = if (bucket_rounds * 3) / 5 < 30 {
                    (3, 4)
                } else {
                    (3, 5)
                };
                (
                    (bucket_rounds * num) / den,
                    (bucket_calls * num) / den,
                    (bucket_tokens * num as u64) / den as u64,
                )
            }
        };
        let mut budgets = Self {
            max_rounds,
            max_calls,
            max_tool_bytes: bucket_tool_bytes,
            max_tokens,
            max_prompt_tokens: DEFAULT_MAX_PROMPT_TOKENS,
            diet_retain_keys,
            diet_retain_bytes,
            coverage_token_nudge: false,
            saturation_clean_exit_guard: false,
            tool_batching: false,
            deadline: None,
        };
        if preset == BudgetPreset::Expert {
            if let Some(rounds) = limits.rounds {
                budgets.max_rounds = rounds;
            }
            if let Some(calls) = limits.calls {
                budgets.max_calls = calls;
            }
            if let Some(tokens) = limits.tokens {
                budgets.max_tokens = tokens;
            }
            if let Some(tool_bytes) = limits.tool_bytes {
                budgets.max_tool_bytes = tool_bytes;
            }
        }
        // Buckets stay face-value: run_engine converts the
        // wall once at the resolved effective factor (the
        // nominal stage factor would skew scales whenever a
        // rate card resolves off-nominal).
        budgets
    }
}

fn assistant_message(response: &ChatResponse) -> ChatMessage {
    match &response.raw_message {
        Some(serde_json::Value::Object(map)) => {
            let extra: serde_json::Map<String, serde_json::Value> = map
                .iter()
                .filter(|(k, _)| !matches!(k.as_str(), "role" | "content" | "tool_calls"))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            ChatMessage::assistant_tool_calls_with_extra(response.tool_calls.clone(), extra)
        }
        _ => ChatMessage::assistant_tool_calls(response.tool_calls.clone()),
    }
}

fn tool_result_message(result: &Result<ToolResult, String>, secret: Option<&str>) -> String {
    match result {
        Ok(out) => {
            let redacted = redact_secret_value(&out.text, secret);
            let fenced = crate::worker::prompt::sanitise_fences(&scrub(&redacted));
            let mut text = format!("[untrusted tool result]\n```\n{fenced}\n```");
            if out.truncated {
                text.push_str("\n[result truncated by the tool]");
            }
            text
        }
        Err(e) => {
            let redacted = redact_secret_value(e, secret);
            let fenced = crate::worker::prompt::sanitise_fences(&scrub(&redacted));
            format!("[tool error] {fenced}")
        }
    }
}

fn cancelled(inputs: &FinderInputs<'_>) -> bool {
    inputs.cancel.as_ref().is_some_and(|t| t.is_cancelled())
}

fn past_deadline(budgets: &LoopBudgets) -> bool {
    budgets.deadline.is_some_and(|d| Instant::now() >= d)
}

/// Countable tokens for one response (total-preferred):
/// reported `total_tokens` when present,
/// else the prompt+completion parts sum as a lower bound.
/// Missing parts count zero (blind gateways never fire).
/// The single counting implementation, shared by every
/// per-stage launch check — called, never copied.
pub(crate) fn countable_tokens(usage: &TokenUsage) -> u64 {
    if let Some(total) = usage.total_tokens {
        return total;
    }
    usage
        .prompt_tokens
        .unwrap_or(0)
        .saturating_add(usage.completion_tokens.unwrap_or(0))
}

/// Leg-weight enforcement stage in force.
/// Default `Reporting`: pool and walls charge face-value
/// totals exactly (all weights 1000, wall
/// factor 1_000_000 — identity). Flipping to S1/S2/S3 is
/// Tier-R/paired-replay gated; the flip is a one-const change
/// here plus pin updates, never a config knob.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LegWeightStage {
    #[default]
    Reporting,
    S1K500,
    S2K250,
    S3Price,
}

pub const LEG_WEIGHT_STAGE: LegWeightStage = LegWeightStage::Reporting;

impl LegWeightStage {
    /// Capture stamp string (`leg_weight_stage`).
    pub fn stamp(self) -> &'static str {
        match self {
            Self::Reporting => "reporting",
            Self::S1K500 => "s1-k500",
            Self::S2K250 => "s2-k250",
            Self::S3Price => "s3-price",
        }
    }

    /// Conservative cushion over the billed cache-read price
    /// ratio, in milli (per-mille of input rate).
    pub fn cushion_milli(self) -> u32 {
        match self {
            Self::Reporting | Self::S3Price => 0,
            Self::S1K500 => 480,
            Self::S2K250 => 230,
        }
    }

    /// Nominal finder read weight for the stage in force
    /// (S3: the catalogue ratio 20‰; reporting: face 1000‰).
    /// Reference/fixture only — production walls convert at
    /// the resolved effective factor in run_engine.
    fn nominal_finder_read_milli(self) -> u64 {
        match self {
            Self::Reporting => 1000,
            Self::S1K500 => 500,
            Self::S2K250 => 250,
            Self::S3Price => 20,
        }
    }
}

/// Per-leg milli weights (per-mille of the stage model's
/// catalogue input rate) resolved once per run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LegWeights {
    pub finder_read_milli: u32,
    pub finder_write_milli: u32,
    pub verifier_read_milli: u32,
    pub verifier_write_milli: u32,
}

impl LegWeights {
    /// Face-value weights (reporting stage identity).
    pub const FACE: Self = Self {
        finder_read_milli: 1000,
        finder_write_milli: 1000,
        verifier_read_milli: 1000,
        verifier_write_milli: 1000,
    };
}

/// Finder hit-rate reference for wall conversion: measured
/// median cached share h=0.841 over dogfood captures.
pub const LEG_H_REF_MILLI: u64 = 841;

/// Per-million wall-conversion factor for a finder read
/// weight: `f = (1 - h_ref) + h_ref * k` at h_ref=0.841.
pub fn leg_weight_factor_milli(finder_read_milli: u64) -> u64 {
    159_000 + LEG_H_REF_MILLI * finder_read_milli
}

/// Nominal factor for the stage in force. Reference only:
/// production walls convert at the resolved effective
/// factor in run_engine, never this nominal factor.
#[doc(hidden)]
pub fn leg_stage_factor_milli() -> u64 {
    leg_weight_factor_milli(LEG_WEIGHT_STAGE.nominal_finder_read_milli())
}

/// Convert a raw face-value quantity into leg-weighted units
/// at a per-million factor (truncating).
pub fn convert_leg_weighted(raw: u64, factor_milli: u64) -> u64 {
    u64::try_from((raw as u128 * factor_milli as u128) / 1_000_000).unwrap_or(u64::MAX)
}

/// Leg-weighted countable tokens for one response: the
/// enforcement counting behind walls, pool and stage caps.
/// Face weights return [`countable_tokens`] exactly
/// (reporting-stage identity — zero behaviour change).
/// Otherwise the fallback ladder: reconciled legs weight
/// per leg; a present read leg with incomplete legs leaves
/// the unattributed prompt at full weight and discounts
/// only the read; no read leg counts at face value.
pub fn weighted_countable_tokens(usage: &TokenUsage, read_milli: u32, write_milli: u32) -> u64 {
    if read_milli == 1000 && write_milli == 1000 {
        return countable_tokens(usage);
    }
    let output = usage
        .output_visible
        .or(usage.completion_tokens)
        .unwrap_or(0);
    let reasoning = usage.reasoning.unwrap_or(0);
    let completions = (output.saturating_add(reasoning) as u128) * 1000;
    let Some(read) = usage.cache_read else {
        return countable_tokens(usage);
    };
    let write = usage.cache_write.unwrap_or(0);
    let legs_sum = usage
        .input_uncached
        .unwrap_or(0)
        .saturating_add(read)
        .saturating_add(write);
    let reconciled = match usage.prompt_tokens {
        Some(prompt) => legs_sum == prompt,
        None => usage.input_uncached.is_some() && usage.cache_write.is_some(),
    };
    let milli: u128 = if reconciled {
        let uncached = usage.input_uncached.unwrap_or(0);
        uncached as u128 * 1000
            + read as u128 * read_milli as u128
            + write as u128 * write_milli as u128
            + completions
    } else {
        let unattributed = usage.prompt_tokens.unwrap_or(legs_sum).saturating_sub(read);
        unattributed as u128 * 1000 + read as u128 * read_milli as u128 + completions
    };
    u64::try_from((milli + 500) / 1000).unwrap_or(u64::MAX)
}

/// Verifier minimum carve-out: the finder
/// pool never claims the last this-many tokens of the review
/// ceiling, so the verifier stage always launches with
/// headroom even when every lane drains early. Sized from
/// visibility data: pooled finder spend under
/// per-lane caps never threatened a 100k reserve and
/// the gate-on verifier-spend distribution does not exist
/// yet, so the 100k figure stands as v1; revisit
/// once soak captures show actual verifier spend. Zero
/// headroom would starve the stage the ceiling protects.
pub const VERIFIER_MINIMUM_TOKENS: u64 = 100_000;

/// Returns the shared token cap after reserving the verifier minimum.
/// `wall` is the ceiling-clamped lane wall, with zero meaning unlimited.
/// A zero cap disables token enforcement while pooled USD checks remain independent.
pub fn pool_cap_tokens(ceiling: u64, wall: u64, lanes: usize, verifier_minimum: u64) -> u64 {
    if ceiling == 0 {
        return 0;
    }
    let carve = ceiling.saturating_sub(verifier_minimum);
    if wall == 0 {
        return carve;
    }
    carve.min(wall.saturating_mul(lanes as u64))
}

/// Shared finder token pool: one counter
/// per review, fed by every lane's per-response countable
/// tokens, plus floor bookkeeping. Each running lane
/// holds a floor of 25% of its effective wall (bounded by
/// its cap share) that other lanes cannot borrow against; a
/// lane's own floor is always borrowable
/// by itself, and the floor releases when the lane exits
/// (deadline-skipped or cancelled-while-queued lanes never
/// register). The counter serves the 75% nudge and
/// the register/release bookkeeping; the
/// floors-aware drain-stop (`drained_for`, consuming
/// `borrowable_for`) completes it. The pool is observed at
/// round boundaries and never waited on — lanes acquire
/// nothing here.
#[derive(Debug)]
pub struct FinderPool {
    cap: u64,
    spent: AtomicU64,
    floor_per_lane: u64,
    floor_held: Vec<AtomicBool>,
    usd_ceiling_micro: Option<u64>,
    usd_spent_micro: AtomicU64,
}

impl FinderPool {
    /// Build a pool of `cap` tokens for `lanes` lanes with
    /// effective (ceiling-clamped) lane token wall `wall`.
    /// The per-lane floor is `min(wall / 4, cap / lanes)`
    /// (integer division; an unlimited wall holds no floor):
    /// 25% of the effective wall, but
    /// never more than an equal cap share, so at zero spend
    /// `borrowable_for` can never drop below a lane's own
    /// floor — with a ceiling below the bucket wall an
    /// unbounded wall/4 floor can exceed the whole cap when
    /// summed over lanes.
    pub fn new(cap: u64, wall: u64, lanes: usize) -> Self {
        let cap_share = if lanes == 0 { 0 } else { cap / lanes as u64 };
        Self {
            cap,
            spent: AtomicU64::new(0),
            floor_per_lane: (wall / 4).min(cap_share),
            floor_held: (0..lanes).map(|_| AtomicBool::new(false)).collect(),
            usd_ceiling_micro: None,
            usd_spent_micro: AtomicU64::new(0),
        }
    }

    pub fn with_usd_ceiling(mut self, ceiling_micro: Option<u64>) -> Self {
        self.usd_ceiling_micro = ceiling_micro;
        self
    }

    pub fn cap(&self) -> u64 {
        self.cap
    }

    pub fn spent(&self) -> u64 {
        self.spent.load(Ordering::Relaxed)
    }

    pub fn spent_usd(&self) -> u64 {
        self.usd_spent_micro.load(Ordering::Relaxed)
    }

    pub fn add_spent_usd(&self, micro_usd: u64) {
        if micro_usd == 0 {
            return;
        }
        let mut current = self.usd_spent_micro.load(Ordering::Relaxed);
        loop {
            let next = current.saturating_add(micro_usd);
            match self.usd_spent_micro.compare_exchange_weak(
                current,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(observed) => current = observed,
            }
        }
    }

    pub fn usd_ceiling_exhausted(&self) -> bool {
        self.usd_ceiling_micro.is_some_and(|ceiling| {
            let spent = self.spent_usd();
            spent > 0 && spent >= ceiling
        })
    }

    pub fn usd_ceiling_near(&self) -> bool {
        self.usd_ceiling_micro.is_some_and(|ceiling| {
            let spent = self.spent_usd();
            spent > 0 && spent as u128 * 4 >= ceiling as u128 * 3
        })
    }

    /// Feed one response's countable tokens into the shared
    /// counter. Saturating like the lane-local totals: the
    /// counted values are provider-reported and untrusted,
    /// so a wrapping add could roll pooled spend back near
    /// zero and silently disable the pool checks.
    pub fn add_spent(&self, tokens: u64) {
        let mut current = self.spent.load(Ordering::Relaxed);
        loop {
            let next = current.saturating_add(tokens);
            match self.spent.compare_exchange_weak(
                current,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(observed) => current = observed,
            }
        }
    }

    /// Hold `lane`'s floor (called when the lane launches).
    pub fn register_lane(&self, lane: usize) {
        if let Some(held) = self.floor_held.get(lane) {
            held.store(true, Ordering::Relaxed);
        }
    }

    /// Release `lane`'s floor (called on every lane exit).
    /// Idempotent: held floors are derived from the flags,
    /// so a second release frees the same floor once.
    pub fn release_lane(&self, lane: usize) {
        if let Some(held) = self.floor_held.get(lane) {
            held.store(false, Ordering::Relaxed);
        }
    }

    /// Sum of floors currently held back from borrowing.
    #[doc(hidden)]
    pub fn floors_held(&self) -> u64 {
        self.floor_held
            .iter()
            .filter(|held| held.load(Ordering::Relaxed))
            .count() as u64
            * self.floor_per_lane
    }

    /// Tokens `lane` may still spend: the pool cap less
    /// everything already spent and every *other* lane's
    /// held floor. Saturates at zero. The lane's own floor
    /// is included (it can always borrow against itself).
    pub fn borrowable_for(&self, lane: usize) -> u64 {
        let others_held = self
            .floor_held
            .iter()
            .enumerate()
            .filter(|(idx, held)| *idx != lane && held.load(Ordering::Relaxed))
            .count() as u64
            * self.floor_per_lane;
        self.cap
            .saturating_sub(self.spent())
            .saturating_sub(others_held)
    }

    /// Drain-stop line: `lane` stops starting rounds
    /// once nothing borrowable remains to it — pooled spend
    /// has drawn the pool's remaining headroom down to the
    /// other undrained lanes' unreleased floors. Undrained
    /// siblings' floors are therefore never borrowed: each
    /// sibling's own drain-stop fires with those floors
    /// still inside the remaining headroom, and exits
    /// (clean, drain, failure, deadline) release floors
    /// back to lanes still running. The lane's own floor
    /// stays spendable to the last token — at zero pooled
    /// spend `borrowable_for` never drops below it (`new`)
    /// — but that is an accounting invariant, not a rounds
    /// guarantee: siblings landing in-flight responses
    /// before this lane's first check can still draw
    /// borrowable to zero, so a lane can pool-break at
    /// round 0 (overshoot past the line is bounded by one
    /// in-flight response plus the two-tier forced-final
    /// pass per lane — Tier 1, plus optional single Tier 2
    /// fallback).
    pub fn drained_for(&self, lane: usize) -> bool {
        self.cap > 0 && self.borrowable_for(lane) == 0
    }
}

/// RAII floor hold: constructing registers
/// the lane's floor; dropping releases it. Every lane exit
/// — clean return, failure return, and catch-unwind panic —
/// passes through drop, so the release cannot be missed on
/// any path. The guard is created
/// after the deadline skip in `run_engine`, so skipped or
/// cancelled-while-queued lanes never register.
#[derive(Debug)]
pub struct FloorGuard<'a> {
    pool: &'a FinderPool,
    lane: usize,
}

impl<'a> FloorGuard<'a> {
    pub fn new(pool: &'a FinderPool, lane: usize) -> Self {
        pool.register_lane(lane);
        Self { pool, lane }
    }
}

impl Drop for FloorGuard<'_> {
    fn drop(&mut self) {
        self.pool.release_lane(self.lane);
    }
}

/// History-diet retention: distinct coverage keys whose newest
/// tool result stays verbatim in the resent history, capped by
/// both `LoopBudgets::diet_retain_keys` (5/8/10/12 by bucket)
/// and `LoopBudgets::diet_retain_bytes` (128/192/256/256 KiB).
/// Already-sent verbatim tool messages before `shape_from` are
/// immutable for prefix caching, so their bytes count against
/// the cumulative byte cap before new appends are admitted.
/// When locked verbatim bytes already meet or exceed the cap,
/// new large results diet to the compact fenced stub rather
/// than being dropped empty.
/// Byte cap for a dieted tool-result body, marker included.
const DIET_TRUNCATE_TO: usize = 256;
/// Upper bound on the rendered marker (`… {DIET_MARKER} {n}
/// bytes omitted …]`, `n` up to 20 digits). The kept prefix
/// budget is the cap minus this overhead, so a dieted body
/// always fits the cap and a second pass no-ops by length
/// alone — idempotency never reads the marker back.
const DIET_MARKER_OVERHEAD: usize = 96;
const DIET_MARKER: &str = "[... earlier tool result truncated for token budget";

/// Wrapper `tool_result_message` emits for successful
/// results: label, opening fence, body, closing fence. The
/// body cannot contain a closing fence (`sanitise_fences`
/// rewrites backtick runs of length ≥ 3), so stripping the
/// suffix is unambiguous.
const TOOL_RESULT_PREFIX: &str = "[untrusted tool result]\n```\n";
const TOOL_RESULT_CLOSING: &str = "\n```";
const TOOL_RESULT_TRUNCATED_NOTE: &str = "\n[result truncated by the tool]";

/// Diet one retained tool message: truncate
/// INSIDE the fenced body and write the wrapper back closed,
/// so everything after the tool result — nudges, the
/// forced-final instruction — sits outside the untrusted
/// body. The gate is size only: the marker is an output
/// annotation, never an input signal, so a body that merely
/// contains the marker text is still truncated. Non-fenced
/// messages (tool errors) diet as plain text.
fn diet_one_tool_message(content: &str) -> String {
    let (head, body, tail) = match content.strip_prefix(TOOL_RESULT_PREFIX) {
        Some(rest) => {
            let (rest, note) = match rest.strip_suffix(TOOL_RESULT_TRUNCATED_NOTE) {
                Some(r) => (r, TOOL_RESULT_TRUNCATED_NOTE),
                None => (rest, ""),
            };
            match rest.strip_suffix(TOOL_RESULT_CLOSING) {
                Some(b) => (
                    TOOL_RESULT_PREFIX,
                    b,
                    format!("{TOOL_RESULT_CLOSING}{note}"),
                ),
                // Not the shape `tool_result_message` emits
                // (unreachable while `sanitise_fences` holds);
                // diet the whole content as plain text.
                None => ("", content, String::new()),
            }
        }
        None => ("", content, String::new()),
    };
    if body.len() <= DIET_TRUNCATE_TO {
        return content.to_string();
    }
    let budget = DIET_TRUNCATE_TO.saturating_sub(DIET_MARKER_OVERHEAD);
    let mut end = budget.min(body.len());
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    let omitted = body.len() - end;
    format!(
        "{head}{}… {DIET_MARKER} {omitted} bytes omitted …]{tail}",
        &body[..end]
    )
}

/// Coverage key for diet retention. `search` keys
/// `(pattern, normalized path)` and `read_file` keys
/// `(path, start_line, end_line)` so batched scoped searches
/// and ranged windows of one file keep distinct slots.
/// Other tools keep name-plus-principal. The newest result
/// per key is the retention candidate; older same-key
/// results diet.
fn coverage_key(call: &ToolCall, args: Option<&Value>) -> String {
    let Some(args) = args else {
        return format!("{}:{}", call.name, call.arguments);
    };
    match call.name.as_str() {
        "search" => {
            let pattern = string_arg(args, "pattern").unwrap_or_default();
            let path = string_arg(args, "path")
                .map(|p| p.strip_suffix('/').unwrap_or(&p).to_string())
                .unwrap_or_default();
            format!("search:{pattern}:{path}")
        }
        "read_file" => {
            let path = string_arg(args, "path").unwrap_or_default();
            let start = arg_u32(args, "start_line").unwrap_or(1);
            let end = arg_u32(args, "end_line")
                .map(|end| end.to_string())
                .unwrap_or_default();
            format!("read_file:{path}:{start}-{end}")
        }
        "file_diff" => format!(
            "file_diff:{}",
            string_arg(args, "path").unwrap_or_else(|| call.arguments.clone())
        ),
        "list_files" => format!(
            "list_files:{}",
            string_arg(args, "prefix").unwrap_or_default()
        ),
        _ => {
            let principal = string_arg(args, "path")
                .or_else(|| string_arg(args, "pattern"))
                .or_else(|| string_arg(args, "prefix"))
                .unwrap_or_else(|| call.arguments.clone());
            format!("{}:{principal}", call.name)
        }
    }
}

fn arg_u32(args: &Value, key: &str) -> Option<u32> {
    args.get(key)
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
}

/// Prep-priority rank looks up a canonical file path, not the
/// whole coverage key (`read_file:src/main.rs:1-400` ranks as
/// `src/main.rs`; `search:foo:src/main.rs` ranks as the path).
fn coverage_rank_path(key: &str) -> Option<&str> {
    let (name, rest) = key.split_once(':')?;
    match name {
        "read_file" => {
            if let Some((path, suffix)) = rest.rsplit_once(':') {
                if is_line_range_suffix(suffix) {
                    return Some(path);
                }
            }
            Some(rest)
        }
        "search" => rest
            .rsplit_once(':')
            .map(|(_, path)| path)
            .filter(|path| !path.is_empty()),
        _ => Some(rest).filter(|path| !path.is_empty()),
    }
}

fn is_line_range_suffix(suffix: &str) -> bool {
    let Some((start, end)) = suffix.split_once('-') else {
        return false;
    };
    !start.is_empty()
        && start.bytes().all(|b| b.is_ascii_digit())
        && end.bytes().all(|b| b.is_ascii_digit())
}

/// History diet, shaped append-only: messages before
/// `shape_from` are never rewritten so prefix caching holds,
/// but every non-dieted, non-duplicate-stubbed tool message
/// locked before `shape_from` counts against `retain_bytes`.
/// Newly appended winners fill the remaining key and byte
/// budgets in prep priority order (recency tie-break); when
/// `locked_bytes == 0`, the first new winner stays whole so
/// the lane always sees at least one full observation.
/// Duplicate-read stubs are skipped so they neither consume
/// retain slots nor enter `dieted_ids`.
#[allow(clippy::too_many_arguments)]
fn diet_history(
    messages: &mut [ChatMessage],
    dieted_ids: &mut HashSet<String>,
    dup_stubbed_ids: &HashSet<String>,
    coverage_keys: &HashMap<String, String>,
    retain_keys: usize,
    retain_bytes: usize,
    priority_rank: &HashMap<String, usize>,
    shape_from: usize,
) {
    let mut tool_msgs: Vec<(usize, String, usize)> = Vec::new();
    for (i, m) in messages.iter().enumerate() {
        if matches!(m.role, crate::llm::types::Role::Tool) {
            if let Some(content) = &m.content {
                let key = m
                    .tool_call_id
                    .as_ref()
                    .and_then(|id| coverage_keys.get(id))
                    .cloned()
                    .unwrap_or_else(|| format!("call:{}", m.tool_call_id.as_deref().unwrap_or("")));
                tool_msgs.push((i, key, content.len()));
            }
        }
    }
    let is_id_in = |msg: &ChatMessage, set: &HashSet<String>| -> bool {
        msg.tool_call_id
            .as_deref()
            .is_some_and(|id| set.contains(id))
    };
    let mut locked_bytes: usize = 0;
    for (i, _, len) in &tool_msgs {
        if *i < shape_from
            && !is_id_in(&messages[*i], dieted_ids)
            && !is_id_in(&messages[*i], dup_stubbed_ids)
        {
            locked_bytes = locked_bytes.saturating_add(*len);
        }
    }
    // Skip dieted and duplicate-stubbed messages so stubs never
    // shadow a verbatim serve or consume a priority retain slot.
    let mut winners: Vec<(usize, String, usize)> = Vec::new();
    let mut seen_keys: HashSet<String> = HashSet::new();
    for (idx, key, len) in tool_msgs.iter().rev() {
        if is_id_in(&messages[*idx], dieted_ids) || is_id_in(&messages[*idx], dup_stubbed_ids) {
            continue;
        }
        if seen_keys.insert(key.clone()) {
            winners.push((*idx, key.clone(), *len));
        }
    }
    let rank_of = |key: &str| -> usize {
        coverage_rank_path(key)
            .and_then(|path| priority_rank.get(path))
            .copied()
            .unwrap_or(usize::MAX)
    };
    winners.sort_by(|a, b| {
        rank_of(&a.1)
            .cmp(&rank_of(&b.1))
            .then_with(|| b.0.cmp(&a.0))
    });
    let mut keep: HashSet<usize> = HashSet::new();
    let mut retained_new_bytes: usize = 0;
    let mut kept_new_any = false;
    for (idx, _key, len) in &winners {
        if keep.len() >= retain_keys {
            continue;
        }
        if *idx < shape_from {
            // Already locked and counted in `locked_bytes`; still
            // occupies its key slot so lower-priority appends yield.
            keep.insert(*idx);
            continue;
        }
        let projected = locked_bytes
            .saturating_add(retained_new_bytes)
            .saturating_add(*len);
        if (locked_bytes > 0 || kept_new_any) && projected > retain_bytes {
            continue;
        }
        keep.insert(*idx);
        retained_new_bytes = retained_new_bytes.saturating_add(*len);
        kept_new_any = true;
    }
    for (i, _, _) in &tool_msgs {
        // Append-only: messages sent in earlier rounds are final
        // form already; duplicate-read stubs stay untouched.
        if *i < shape_from || keep.contains(i) || is_id_in(&messages[*i], dup_stubbed_ids) {
            continue;
        }
        if let Some(content) = messages[*i].content.as_deref() {
            let dieted = diet_one_tool_message(content);
            if dieted != content {
                if let Some(id) = messages[*i].tool_call_id.clone() {
                    dieted_ids.insert(id);
                }
            }
            messages[*i].content = Some(dieted);
        }
    }
}

/// Fenced stub replacing an exact duplicate of an earlier
/// verbatim successful tool result.
fn duplicate_read_stub(tool: &str, prior_call_id: &str) -> String {
    let safe_tool = crate::worker::prompt::sanitise_fences(&scrub(tool));
    let safe_id = crate::worker::prompt::sanitise_fences(&scrub(prior_call_id));
    format!(
        "{TOOL_RESULT_PREFIX}\
         [duplicate read: identical output for {safe_tool} was already served verbatim \
         earlier in this conversation (call {safe_id}); refer to that result]\
         {TOOL_RESULT_CLOSING}"
    )
}

/// Zero-growth repeats of one action+observation pair that
/// break the loop to the forced-final pass. Two is
/// stricter than OpenHands' same-pair threshold of four:
/// each of our rounds costs ~20k prompt tokens against an
/// unbounded-by-default step budget there, and the token
/// ceiling stays the hard outer wall either way. Provisional
/// pending per-lane repeat-run distributions from capture
/// aggregates; revisit when those land.
const NO_PROGRESS_STRIKE_LIMIT: u32 = 2;
/// Zero-growth repeats of one action+observation pair that
/// break the loop even when intervening evidence-free rounds
/// reset the strike count (the backstop behind the strike
/// limit): a lane must not be able to reset strikes forever
/// without ever covering new ground. Repeats that follow
/// evidence growth do not advance this counter — live
/// taps showed the previous total-occurrence cap
/// breaking lanes at rounds 6–10 that were still gathering
/// evidence; spinning stays bounded by strikes, the token
/// ceiling, rounds and calls.
const PAIR_OCCURRENCE_LIMIT: u32 = 4;
/// Lifetime non-excused occurrences of one action+observation
/// pair that break the loop regardless of intervening
/// evidence growth (safeguard): growth-farming a stuck
/// pair between trivial new reads cannot confer immunity —
/// the lane still breaks here, bounded-waste, with findings
/// preserved by the forced-final pass. Provisional pending
/// the same capture distributions as the strike limit.
const PAIR_LIFETIME_LIMIT: u32 = 8;
/// Consecutive rounds with no new evidence (evidence keys +
/// candidates emitted unchanged) that break the loop:
/// rotating distinct-argument farming never repeats a
/// pair, so strikes and occurrence caps cannot see it — this
/// bounds the shape they miss. A first (fully excused)
/// recovery resets the streak; a counted recovery serves no
/// new evidence and advances it like any zero-growth round.
/// Provisional: grounded on capture distributions
/// (2026-12-18: max 6 empty-or-error results per lane over
/// ≤49 rounds, median 16 evidence keys per lane; OpenHands
/// ping-pong pattern at 6) pending per-round streak data.
const EVIDENCE_STAGNATION_LIMIT: u32 = 6;

/// Consecutive zero-growth tool rounds at/above which
/// evidence counts as saturated for the clean-exit guard:
/// three equal snapshots (the round that last grew
/// evidence plus two flat rounds). Below it, growth is
/// recent enough that a low-coverage volunteer is sent back
/// for one more evidence pass.
const GUARD_SATURATION_STREAK: u32 = 2;

/// Extra tool rounds allowed after the 80% token warning round
/// before breaking cleanly to forced-final.
pub const POST_FINAL_NUDGE_GRACE_ROUNDS: usize = 2;

/// Consecutive rounds containing only `search` calls (no
/// `read_file` or `file_diff`) before stagnation stops resetting
/// and the lane is nudged to read located lines directly.
pub const MAX_SEARCH_ONLY_STREAK: u32 = 8;

/// Per-pair detector memory: evidence snapshot (distinct
/// evidence keys + candidates emitted) when the pair last
/// occurred, how many non-excused times it occurred in total
/// (capture stats), how many of those repeats earned no
/// evidence growth (the occurrence-cap counter), how many
/// diet-recovery excuses it has taken (recoveries
/// after the first count toward both occurrence counters),
/// and the tool-call ids of its most recent round (for the
/// diet-recovery excuse).
struct PairInfo {
    evidence_snapshot: usize,
    occurrences: u32,
    zero_growth_occurrences: u32,
    recoveries: u32,
    call_ids: HashSet<String>,
}

type PairSeenMap = HashMap<(Vec<(String, String)>, u64), PairInfo>;

/// Calibration accumulators for one lane: tapped at
/// the detector/budget sites in `run_finder_loop` and folded
/// into a [`FinderLoopStats`] at each return. Observation
/// only — nothing here feeds a detector decision.
#[derive(Default)]
struct LoopTaps {
    rounds_run: u32,
    stubbed_calls: u32,
    first_repeat_round: Option<u32>,
    first_strike_round: Option<u32>,
    repeat_events_total: u32,
    strikes_earned_total: u32,
    diet_excuses_taken: u32,
    results_empty_or_error: u32,
    results_truncated: u32,
    duplicate_reads_stubbed: u32,
    stall_nudge_fired: bool,
    stall_nudge_outcome: StallNudgeOutcome,
    nudge_pending: bool,
    // Timing accumulators (observation only): summed
    // executed-tool wall, summed model-send wall (rounds +
    // forced-final; includes in-client retries/backoff), the
    // exact-path batch-saving numerator, and the tool-bearing
    // round count. Wrapped to `Some` at `finish` so launched
    // lanes always echo (presence baseline).
    tool_exec_ms: u64,
    model_send_ms: u64,
    batch_saving_ms: u64,
    tool_rounds: u32,
    // Widest tool-call vector observed on a tool round
    // (`response.tool_calls.len()`), not semaphore occupancy.
    max_batch_width: u32,
    // Peak observed prompt tokens across sends in this lane.
    peak_prompt_tokens: u64,
    // Coverage posture, stamped at fire time so every
    // finish path (clean, exhaustion, forced-final) records
    // the same row.
    coverage_token_nudge_35_fired: bool,
    coverage_token_nudge_65_fired: bool,
    saturation_guard_fired: bool,
    context_window_nudge_fired: bool,
    forced_final_fallback_used: bool,
    // Per-lane system-message stamp, seeded once at
    // prime-build (right after `build_messages`) and folded
    // verbatim into every stats row this lane emits.
    system_message_sha256: String,
    prompt_visible_paths: Vec<String>,
}

/// Fold one round's executed tool durations into the
/// timing taps: `tool_rounds += 1` and
/// `batch_saving_ms += Σ − max` over this round's executed
/// calls only. Empty vec (no executed call this round —
/// stubbed tail, break before first execute) folds nothing
/// and does not count as a tool round. Batch-1 rounds count
/// with exactly 0 saving. The loop awaits calls one at a
/// time, so the saving is an exact-path counterfactual from
/// real measured per-call durations, not a model.
fn fold_tool_round(taps: &mut LoopTaps, round_durations: &mut Vec<u64>) {
    if round_durations.is_empty() {
        return;
    }
    let sum: u64 = round_durations
        .iter()
        .fold(0u64, |acc, value| acc.saturating_add(*value));
    let max = round_durations.iter().copied().max().unwrap_or(0);
    taps.tool_rounds = taps.tool_rounds.saturating_add(1);
    taps.batch_saving_ms = taps.batch_saving_ms.saturating_add(sum.saturating_sub(max));
    round_durations.clear();
}

impl LoopTaps {
    /// Judge a pending stall nudge on the first free round
    /// after it fired (the first judged outcome sticks).
    fn judge_nudge(&mut self, repeated_again: bool) {
        if self.nudge_pending {
            self.stall_nudge_outcome = if repeated_again {
                StallNudgeOutcome::RepeatedAgain
            } else {
                StallNudgeOutcome::CompliedNewEvidence
            };
            self.nudge_pending = false;
        }
    }

    /// Fold the accumulators plus final set-derived counts
    /// into the lane's stats row. A still-pending nudge at
    /// lane end reads as `lane_ended_other`.
    #[allow(clippy::too_many_arguments)]
    fn finish(
        &self,
        evidence: &HashSet<String>,
        pair_seen: &PairSeenMap,
        paths_read: &[String],
        executed_calls: u32,
        break_reason: LoopBreakReason,
        pending_outcome: StallNudgeOutcome,
        tokens_50: bool,
        tokens_80: bool,
        pool_nudged: bool,
        final_pass_ran: bool,
        final_pass_completion_tokens: Option<u32>,
    ) -> FinderLoopStats {
        FinderLoopStats {
            rounds_run: self.rounds_run,
            executed_calls,
            stubbed_calls: self.stubbed_calls,
            break_reason,
            first_repeat_round: self.first_repeat_round,
            first_strike_round: self.first_strike_round,
            repeat_pairs_distinct: pair_seen
                .values()
                .filter(|info| info.occurrences >= 2)
                .count() as u32,
            repeat_events_total: self.repeat_events_total,
            max_pair_occurrences: pair_seen
                .values()
                .map(|info| info.occurrences)
                .max()
                .unwrap_or(0),
            strikes_earned_total: self.strikes_earned_total,
            stall_nudge_fired: self.stall_nudge_fired,
            stall_nudge_outcome: if self.nudge_pending {
                pending_outcome
            } else {
                self.stall_nudge_outcome
            },
            diet_excuses_taken: self.diet_excuses_taken,
            evidence_keys_distinct: evidence.len() as u32,
            paths_read_distinct: paths_read.len() as u32,
            paths_read: {
                let mut sorted: Vec<String> = paths_read.to_vec();
                sorted.sort_unstable();
                sorted.dedup();
                sorted
            },
            searches_with_hits_distinct: evidence
                .iter()
                .filter(|key| key.starts_with("search:"))
                .count() as u32,
            results_empty_or_error: self.results_empty_or_error,
            results_truncated: self.results_truncated,
            duplicate_reads_stubbed: self.duplicate_reads_stubbed,
            token_nudge_50_fired: tokens_50,
            token_nudge_80_fired: tokens_80,
            context_window_nudge_fired: self.context_window_nudge_fired,
            pool_nudge_fired: pool_nudged,
            coverage_token_nudge_35_fired: self.coverage_token_nudge_35_fired,
            coverage_token_nudge_65_fired: self.coverage_token_nudge_65_fired,
            saturation_guard_fired: self.saturation_guard_fired,
            final_pass_ran,
            forced_final_fallback_used: self.forced_final_fallback_used,
            final_pass_completion_tokens,
            tool_exec_ms: Some(self.tool_exec_ms),
            model_send_ms: Some(self.model_send_ms),
            batch_saving_ms: Some(self.batch_saving_ms),
            tool_rounds: self.tool_rounds,
            max_batch_width: self.max_batch_width,
            peak_prompt_tokens: self.peak_prompt_tokens,
            system_message_sha256: self.system_message_sha256.clone(),
            prompt_visible_paths: self.prompt_visible_paths.clone(),
        }
    }
}

/// Completion tokens of a response usage, narrowed for the
/// capture stats field.
fn completion_tokens_u32(usage: &Option<TokenUsage>) -> Option<u32> {
    usage
        .as_ref()
        .and_then(|value| value.completion_tokens)
        .map(|tokens| u32::try_from(tokens).unwrap_or(u32::MAX))
}

/// Record one executed call's evidence: a served
/// read/diff path, or a search/list that returned content.
/// Errors evidence nothing. Keys are the tool name plus its
/// principal argument, so growth means *new* ground covered,
/// never the same ground re-served. Ranged `read_file` keys
/// the clamped served window so 1–400 then 401–800 is new
/// evidence; `search` keys `(pattern, path_prefix)` so a
/// directory-narrowed search does not collide with a repo-wide
/// one. Past-EOF reads credit nothing.
/// Returns whether an evidence key was recorded (the
/// serve-miss tap).
fn record_evidence(
    evidence: &mut HashSet<String>,
    call: &ToolCall,
    args: &Value,
    result: &Result<ToolResult, String>,
) -> bool {
    let Ok(out) = result else {
        return false;
    };
    let key = match call.name.as_str() {
        "read_file" if out.past_eof => None,
        "read_file" => string_arg(args, "path").map(|path| match out.served_span {
            Some((start, end)) => format!("read_file:{path}:{start}-{end}"),
            None => format!("read_file:{path}"),
        }),
        "file_diff" => string_arg(args, "path").map(|path| format!("file_diff:{path}")),
        "search" if !out.text.is_empty() => string_arg(args, "pattern").map(|pattern| {
            let prefix = string_arg(args, "path")
                .map(|p| p.strip_suffix('/').unwrap_or(&p).to_string())
                .unwrap_or_default();
            format!("search:{pattern}:{prefix}")
        }),
        "list_files" if !out.text.is_empty() => Some(format!(
            "list:{}",
            string_arg(args, "prefix").unwrap_or_default()
        )),
        _ => None,
    };
    if let Some(key) = key {
        evidence.insert(key);
        return true;
    }
    false
}

/// Mutable finder-loop state one served call updates. The
/// serial dispatch and the batched collect both funnel every
/// served call through [`apply_served`] so served bytes,
/// evidence, taps, and budget accounting cannot diverge
/// between the paths.
struct ServeState<'a> {
    evidence: &'a mut HashSet<String>,
    taps: &'a mut LoopTaps,
    searches_run: &'a mut usize,
    paths_read: &'a mut Vec<String>,
    prep: &'a PrepBundle,
    coverage_keys: &'a mut HashMap<String, String>,
    executed_calls: &'a mut u32,
    tool_bytes: &'a mut usize,
    observations: &'a mut Vec<(String, String, String)>,
    messages: &'a mut Vec<ChatMessage>,
    dieted_ids: &'a HashSet<String>,
    dup_stubbed_ids: &'a mut HashSet<String>,
    verbatim_serves: &'a mut HashMap<(String, String), (usize, String)>,
    pending_batch_dups: &'a mut Vec<(usize, String, usize)>,
    shape_from: usize,
    secret: Option<&'a str>,
    max_tool_bytes: usize,
}

/// Apply one served call's post-processing (evidence, taps,
/// paths, coverage, served message, tool-byte accounting) in
/// call order. Returns true iff the tool-byte budget is now
/// exhausted; the caller then stubs the remainder and breaks,
/// exactly as the serial dispatch always has.
/// `count_executed` is false only for single-flight
/// duplicates: they serve every other effect above but did
/// not execute, so only leaders increment `executed_calls`.
fn apply_served(
    state: &mut ServeState<'_>,
    call: &ToolCall,
    args_value: Option<&Value>,
    result: &Result<ToolResult, String>,
    count_executed: bool,
) -> bool {
    let served = match args_value {
        Some(args) => record_evidence(state.evidence, call, args, result),
        None => false,
    };
    if !served {
        state.taps.results_empty_or_error += 1;
    }
    if matches!(result, Ok(out) if out.truncated) {
        state.taps.results_truncated += 1;
    }
    if let Some(args) = args_value {
        if call.name == "search" {
            *state.searches_run += 1;
        }
        if result.is_ok() && matches!(call.name.as_str(), "read_file" | "file_diff") {
            let withheld = matches!(result, Ok(out) if out.withheld);
            let past_eof = matches!(result, Ok(out) if out.past_eof);
            if !withheld && !past_eof {
                if let Some(path) = string_arg(args, "path") {
                    let credited = state
                        .prep
                        .canonical_changed_path(&path)
                        .unwrap_or(path.as_str())
                        .to_string();
                    if !state.paths_read.contains(&credited) {
                        state.paths_read.push(credited);
                    }
                }
            }
        }
    }
    state
        .coverage_keys
        .insert(call.id.clone(), coverage_key(call, args_value));
    // Duplicates count every served effect above EXCEPT this
    // one: they did not execute (single-flight leaders only).
    if count_executed {
        *state.executed_calls += 1;
    }
    let text = tool_result_message(result, state.secret);
    let canonical = canonical_arguments(&call.arguments);
    let eligible_for_dup = matches!(result, Ok(out) if !out.withheld && !out.past_eof);
    let dup_key = (call.name.clone(), canonical.clone());
    let mut message_text = text.clone();
    let mut matched_prior: Option<(usize, String)> = None;
    if eligible_for_dup {
        if let Some((prev_idx, prev_call_id)) = state.verbatim_serves.get(&dup_key) {
            let prior_is_verbatim = !state.dieted_ids.contains(prev_call_id)
                && !state.dup_stubbed_ids.contains(prev_call_id)
                && state
                    .messages
                    .get(*prev_idx)
                    .and_then(|m| m.content.as_deref())
                    == Some(text.as_str());
            if prior_is_verbatim {
                matched_prior = Some((*prev_idx, prev_call_id.clone()));
            }
        }
    }
    let msg_idx = state.messages.len();
    if let Some((prev_idx, prev_call_id)) = matched_prior {
        message_text = duplicate_read_stub(&call.name, &prev_call_id);
        state.dup_stubbed_ids.insert(call.id.clone());
        state.taps.duplicate_reads_stubbed = state.taps.duplicate_reads_stubbed.saturating_add(1);
        if prev_idx >= state.shape_from {
            state
                .pending_batch_dups
                .push((msg_idx, call.id.clone(), prev_idx));
        }
    } else if eligible_for_dup {
        state
            .verbatim_serves
            .insert(dup_key, (msg_idx, call.id.clone()));
    }
    *state.tool_bytes = state.tool_bytes.saturating_add(message_text.len());
    // Keep the underlying served output in observations so repeat
    // detection still sees identical action+observation pairs.
    state
        .observations
        .push((call.name.clone(), canonical, text));
    state
        .messages
        .push(ChatMessage::tool_result(call.id.clone(), message_text));
    *state.tool_bytes >= state.max_tool_bytes
}

/// Coverage-nudge prototype fire condition (lab-soak
/// posture): enabled, not
/// yet fired, at least 75% through the round budget (keyed
/// on rounds elapsed, not rounds remaining), and under half
/// the changed set examined (full changed count, not
/// capture's sampled priority set). Pure predicate so
/// the soak runner can pin the boundary matrix without a
/// live model; the production landing reuses it verbatim.
/// `priority_size` here is the unseen-file count and
/// `examined_priority` counts unseen files credited by a tool read.
pub fn coverage_nudge_should_fire(
    enabled: bool,
    already_fired: bool,
    rounds_run: usize,
    max_rounds: usize,
    examined_priority: usize,
    priority_size: usize,
) -> bool {
    enabled
        && !already_fired
        && max_rounds > 0
        && priority_size > 0
        && (rounds_run as u128) * 100 >= (max_rounds as u128) * 75
        && (examined_priority as u128) * 100 < (priority_size as u128) * 50
}

/// Unseen reviewable files: not surviving in the turn-1
/// prompt and not yet credited by a non-withheld tool read.
fn unseen_changed_files<'a>(
    changed_files: &'a [super::prep::ChangedFile],
    prompt_visible: &HashSet<String>,
    paths_read: &[String],
) -> Vec<&'a super::prep::ChangedFile> {
    changed_files
        .iter()
        .filter(|file| !prompt_visible.contains(&file.path) && !paths_read.contains(&file.path))
        .collect()
}

fn unseen_tool_read_count(
    changed_files: &[super::prep::ChangedFile],
    prompt_visible: &HashSet<String>,
    paths_read: &[String],
) -> (usize, usize) {
    let unseen_total = changed_files
        .iter()
        .filter(|file| !prompt_visible.contains(&file.path))
        .count();
    let unseen_read = changed_files
        .iter()
        .filter(|file| !prompt_visible.contains(&file.path) && paths_read.contains(&file.path))
        .count();
    (unseen_read, unseen_total)
}

/// Under-half coverage test shared by the coverage nudges
/// and the clean-exit guard: strictly under 50% of the
/// changed set (a zero-size set never qualifies).
fn coverage_under_half(examined: usize, total: usize) -> bool {
    total > 0 && (examined as u128) * 100 < (total as u128) * 50
}

/// Changed-files coverage inventory message (the L2 shape):
/// the counts line plus a caller `note` sentence, then up to
/// ten highest-priority unexamined filenames fenced as
/// untrusted data (prep paths are attacker-controlled
/// prose, so they never travel as bare user-turn text).
fn coverage_inventory_text(
    changed_files: &[super::prep::ChangedFile],
    prompt_visible: &HashSet<String>,
    paths_read: &[String],
    secret: Option<&str>,
    note: &str,
) -> String {
    let remaining = unseen_changed_files(changed_files, prompt_visible, paths_read);
    let unseen_total = changed_files
        .iter()
        .filter(|file| !prompt_visible.contains(&file.path))
        .count();
    let examined_unseen = unseen_total.saturating_sub(remaining.len());
    let unexamined: Vec<String> = remaining
        .iter()
        .take(10)
        .map(|file| heading_safe_path(&file.path))
        .collect();
    let fenced = untrusted_block(
        "highest-priority unexamined filenames",
        &unexamined.join(", "),
        secret,
    );
    format!(
        "Coverage inventory: {examined_unseen} of {unseen_total} unseen files examined so far.{note}\n{fenced}"
    )
}

/// Lane-local evidence inventory for convergence nudges:
/// daemon-side state the model
/// reads instead of reconstructing progress from raw
/// history. Paths are distinct served read/diff paths in
/// first-read order (display-capped); searches and emitted
/// candidates are counts — model-supplied pattern text never
/// enters the inventory.
fn scaffold_inventory(
    paths_read: &[String],
    searches_run: usize,
    candidates_emitted: usize,
) -> String {
    let shown: &[String] = if paths_read.len() > 12 {
        &paths_read[..12]
    } else {
        paths_read
    };
    let files = if shown.is_empty() {
        "(none)".to_string()
    } else {
        shown.join(", ")
    };
    let more = if paths_read.len() > shown.len() {
        format!(" and {} more", paths_read.len() - shown.len())
    } else {
        String::new()
    };
    truncate_bytes(
        &format!(
            "Evidence gathered so far: files read: {files}{more}; \
             searches run: {searches_run}; findings emitted: {candidates_emitted}."
        ),
        1024,
    )
}

/// Short, secret-free cause label for a failed forced-final
/// send, threaded into the degraded reason so operators can
/// tell a transient outage from a terminal misconfiguration.
fn final_failure_cause(error: &CaduceusError) -> String {
    match error {
        CaduceusError::LlmApi { status, .. } => format!("status {status}"),
        CaduceusError::Http(_) => "transport error".to_string(),
        _ => "terminal error".to_string(),
    }
}

/// Answer every not-yet-executed call in a response with a
/// synthetic budget error: strict providers reject a
/// history whose `tool_calls` go unanswered, which would turn
/// the forced-final call into a 400 exactly when it matters.
fn answer_remaining(messages: &mut Vec<ChatMessage>, calls: &[ToolCall], from: usize) -> u32 {
    for call in calls.iter().skip(from) {
        messages.push(ChatMessage::tool_result(
            call.id.clone(),
            "[tool error] budget exhausted; call not executed",
        ));
    }
    calls.len().saturating_sub(from) as u32
}

/// Served-size proxy for one message (lab hooks):
/// content bytes plus tool-call id/name/arguments bytes, plus
/// any preserved extra fields serialised. Excludes JSON
/// framing — a decomposition share proxy, never a token count.
fn message_bytes(message: &ChatMessage) -> usize {
    let mut bytes = message.content.as_deref().map_or(0, str::len);
    if let Some(calls) = &message.tool_calls {
        for call in calls {
            bytes = bytes
                .saturating_add(call.id.len())
                .saturating_add(call.name.len())
                .saturating_add(call.arguments.len());
        }
    }
    if !message.extra.is_empty() {
        bytes = bytes.saturating_add(
            serde_json::to_string(&message.extra).map_or(0, |serialised| serialised.len()),
        );
    }
    bytes
}

/// (prime, history) byte sizes of the messages as sent: the
/// first `prime_len` messages are the once-built prime; every
/// later message (rounds, nudges, tool results as resent after
/// any diet pass) is history.
fn prompt_part_bytes(messages: &[ChatMessage], prime_len: usize) -> (u32, u32) {
    let split = prime_len.min(messages.len());
    let sum = |slice: &[ChatMessage]| -> u32 {
        slice.iter().fold(0u32, |acc, message| {
            acc.saturating_add(u32::try_from(message_bytes(message)).unwrap_or(u32::MAX))
        })
    };
    (sum(&messages[..split]), sum(&messages[split..]))
}

fn total_message_bytes(messages: &[ChatMessage]) -> usize {
    messages
        .iter()
        .fold(0usize, |acc, m| acc.saturating_add(message_bytes(m)))
}

fn is_standalone_user(group: &[ChatMessage]) -> bool {
    group.len() == 1 && group[0].role == crate::llm::types::Role::User
}

/// Pair-safe 3-stage compaction after context-window overflow:
/// 1) retroactively diet `Tool` bodies in history,
/// 2) drop oldest atomic `(Assistant(tool_calls), Tool+)` groups (all if `aggressive`),
/// 3) truncate `messages[1]` at a section/fence boundary while keeping `messages[0]`.
pub fn compact_messages_for_forced_final(
    messages: &mut Vec<ChatMessage>,
    prime_len: usize,
    max_prompt_tokens: u64,
    aggressive: bool,
) -> bool {
    use crate::llm::types::Role;

    let prime_end = prime_len.min(messages.len());
    let current_bytes = total_message_bytes(messages);
    let target_frac = if aggressive {
        current_bytes / 3
    } else {
        current_bytes / 2
    };
    let budget_cap = if max_prompt_tokens > 0 {
        ((max_prompt_tokens as u128) * (PROMPT_BYTES_PER_TOKEN as u128) * 60 / 100)
            .min(usize::MAX as u128) as usize
    } else {
        usize::MAX
    };
    let target_bytes = target_frac.min(budget_cap);
    let mut changed = false;

    // Stage 1: retroactively diet every tool-result body in history.
    for msg in &mut messages[prime_end..] {
        if msg.role == Role::Tool {
            if let Some(content) = msg.content.take() {
                let dieted = diet_one_tool_message(&content);
                if dieted.len() < content.len() {
                    changed = true;
                }
                msg.content = Some(dieted);
            }
        }
    }
    if !aggressive && total_message_bytes(messages) <= target_bytes {
        while messages.len() > prime_end && messages.last().is_some_and(|m| m.role == Role::User) {
            messages.pop();
            changed = true;
        }
        return changed;
    }

    // Stage 2: partition history into indivisible groups and drop oldest first.
    let prime: Vec<ChatMessage> = messages.drain(..prime_end).collect();
    let history: Vec<ChatMessage> = std::mem::take(messages);
    let mut groups: Vec<Vec<ChatMessage>> = Vec::new();
    let mut i = 0;
    while i < history.len() {
        let role = history[i].role;
        let has_tool_calls = history[i]
            .tool_calls
            .as_ref()
            .is_some_and(|c| !c.is_empty());
        if role == Role::Assistant && has_tool_calls {
            let start = i;
            i += 1;
            while i < history.len() && history[i].role == Role::Tool {
                i += 1;
            }
            groups.push(history[start..i].to_vec());
        } else if role == Role::Tool {
            // Orphan tool message: discard unconditionally.
            changed = true;
            i += 1;
        } else if role == Role::Assistant
            && i + 1 < history.len()
            && history[i + 1].role == Role::User
        {
            groups.push(history[i..i + 2].to_vec());
            i += 2;
        } else {
            groups.push(vec![history[i].clone()]);
            i += 1;
        }
    }

    let prime_bytes = total_message_bytes(&prime);
    let mut group_bytes: usize = groups.iter().map(|g| total_message_bytes(g)).sum();
    let mut drop_from = 0usize;
    if aggressive {
        if drop_from < groups.len() {
            changed = true;
        }
        drop_from = groups.len();
    } else {
        while drop_from < groups.len() && prime_bytes.saturating_add(group_bytes) > target_bytes {
            group_bytes = group_bytes.saturating_sub(total_message_bytes(&groups[drop_from]));
            drop_from += 1;
            changed = true;
        }
    }
    let mut surviving = &groups[drop_from..];
    while surviving.first().is_some_and(|g| is_standalone_user(g)) {
        surviving = &surviving[1..];
        changed = true;
    }
    *messages = prime;
    for group in surviving {
        messages.extend(group.iter().cloned());
    }
    while messages.len() > prime_end && messages.last().is_some_and(|m| m.role == Role::User) {
        messages.pop();
        changed = true;
    }

    // Stage 3: fence-safe prime truncation if still over target.
    if total_message_bytes(messages) > target_bytes && messages.len() >= 2 {
        let prime_cap = target_bytes
            .saturating_sub(message_bytes(&messages[0]))
            .max(4096);
        if let Some(content) = messages[1].content.as_deref() {
            if content.len() > prime_cap {
                let mut cut = prime_cap.min(content.len());
                while !content.is_char_boundary(cut) {
                    cut -= 1;
                }
                let marker = "\n\n## Untrusted data:";
                let mut trimmed = if let Some(pos) = content[..cut].rfind(marker) {
                    if pos > 0 {
                        content[..pos].to_string()
                    } else {
                        truncate_bytes(content, cut)
                    }
                } else {
                    let prefix = truncate_bytes(content, cut);
                    let fence_count = prefix.lines().filter(|l| l.starts_with("```")).count();
                    if fence_count % 2 == 1 {
                        format!("{prefix}\n```")
                    } else {
                        prefix
                    }
                };
                trimmed.push_str(
                    "\n\n[Prime diff truncated after context-window overflow; \
                     emit findings from visible sections only.]",
                );
                messages[1].content = Some(trimmed);
                changed = true;
            }
        }
    }
    changed
}

/// Stamp one send's telemetry onto its usage row (the
/// per-response tool-call count from the consumed response —
/// covering non-wire clients the parse seam cannot see — and
/// the prompt-part/diet hooks). Blind responses stay
/// `None`: there is no row to stamp.
#[allow(clippy::too_many_arguments)]
fn stamp_send_telemetry(
    usage: &Option<TokenUsage>,
    response_tool_calls: usize,
    messages: &[ChatMessage],
    prime_len: usize,
    schema_bytes: u32,
    diet_rewrote: bool,
    http_attempts: u32,
    retry_sleep_ms: u64,
) -> Option<TokenUsage> {
    let mut stamped = usage.clone()?;
    let (prime_bytes, history_bytes) = prompt_part_bytes(messages, prime_len);
    stamped.tool_calls = u32::try_from(response_tool_calls).unwrap_or(u32::MAX);
    stamped.prompt_prime_bytes = Some(prime_bytes);
    stamped.prompt_history_bytes = Some(history_bytes);
    stamped.prompt_schema_bytes = Some(schema_bytes);
    stamped.diet_rewrote_before_send = diet_rewrote;
    stamped.stamp_transport(http_attempts, retry_sleep_ms);
    Some(stamped)
}

/// One ordered lab tap row: a single executed
/// tool call in call (serve) order — never completion order.
/// `round` is the loop's 0-based round index (the aggregator's
/// `LabTapRow` grouping convention). `path_arg` is the call's
/// principal argument (`path` for `read_file`/`file_diff`,
/// `pattern` for `search`, `prefix` for `list_files`; `None`
/// when absent or non-string). Lab mechanics evidence only:
/// tap rows are never folded into [`FinderLoopStats`], never
/// persisted on the production capture record, and never feed
/// a production gate — only executed calls produce a row
/// (single-flight duplicates share their leader's execution,
/// inline errors and stubbed calls never execute), mirroring
/// the timing aggregates' executed-only set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LabCallTap {
    pub lane: String,
    pub round: u32,
    pub tool: String,
    pub path_arg: Option<String>,
    pub duration_ms: u64,
}

/// Shared ordered lab tap sink: append-only,
/// appended at each executed call's serve point, so rows land
/// in call order within a lane even when batched completions
/// reorder. Lab harnesses share one sink across lanes; the
/// cross-lane interleave is execution interleave, per-lane
/// order is preserved.
pub type LabTapSink = Arc<Mutex<Vec<LabCallTap>>>;

/// A fresh empty [`LabTapSink`] for one lab run.
#[doc(hidden)]
pub fn new_lab_tap_sink() -> LabTapSink {
    Arc::new(Mutex::new(Vec::new()))
}

fn lab_path_arg(tool: &str, args: &Value) -> Option<String> {
    let key = match tool {
        "read_file" | "file_diff" => "path",
        "search" => "pattern",
        "list_files" => "prefix",
        _ => return None,
    };
    string_arg(args, key)
}

fn record_lab_tap(
    sink: Option<&LabTapSink>,
    lane: &str,
    round: u32,
    tool: &str,
    path_arg: Option<String>,
    duration_ms: u64,
) {
    let Some(sink) = sink else {
        return;
    };
    let tap = LabCallTap {
        lane: lane.to_string(),
        round,
        tool: tool.to_string(),
        path_arg,
        duration_ms,
    };
    // Observation only: a poisoned sink must never fail the
    // lane; recover the vec and keep recording.
    let mut guard = sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.push(tap);
}

fn estimate_prompt_tokens(bytes: u64) -> u64 {
    bytes.div_ceil(PROMPT_BYTES_PER_TOKEN as u64)
}

const MAX_CALIBRATED_BYTES_PER_TOKEN: u64 = 4;
const MIN_CALIBRATED_BYTES_PER_TOKEN: u64 = 1;

/// Project prompt tokens for the next send from the prior observed
/// `(prompt_tokens, send_bytes)` pair, falling back to `PROMPT_BYTES_PER_TOKEN`
/// before the first observation. Clamps the extrapolated delta density to
/// `[1/MAX_CALIBRATED_BYTES_PER_TOKEN, 1/MIN_CALIBRATED_BYTES_PER_TOKEN]` tok/B.
pub fn project_prompt_tokens(
    send_bytes: u64,
    last_observed_prompt_tokens: u64,
    last_observed_prompt_bytes: u64,
) -> u64 {
    if last_observed_prompt_tokens == 0 || last_observed_prompt_bytes == 0 {
        return estimate_prompt_tokens(send_bytes);
    }
    let delta_bytes = send_bytes.saturating_sub(last_observed_prompt_bytes);
    if delta_bytes == 0 {
        return last_observed_prompt_tokens;
    }
    let calibrated = u64::try_from(
        (delta_bytes as u128 * last_observed_prompt_tokens as u128)
            .div_ceil(last_observed_prompt_bytes as u128),
    )
    .unwrap_or(u64::MAX);
    let min_delta = delta_bytes.div_ceil(MAX_CALIBRATED_BYTES_PER_TOKEN);
    let max_delta = delta_bytes.div_ceil(MIN_CALIBRATED_BYTES_PER_TOKEN);
    last_observed_prompt_tokens.saturating_add(calibrated.clamp(min_delta, max_delta))
}

fn observed_prompt_tokens(usage: &TokenUsage) -> Option<u64> {
    usage.prompt_tokens.or_else(|| {
        match (usage.input_uncached, usage.cache_read, usage.cache_write) {
            (None, None, None) => None,
            (a, b, c) => Some(
                a.unwrap_or(0)
                    .saturating_add(b.unwrap_or(0))
                    .saturating_add(c.unwrap_or(0)),
            ),
        }
    })
}

/// Run the finder with tools over an explicit [`ToolExecutor`],
/// with an optional shared [`BatchContext`] and an optional lab
/// tap sink (production passes `None` — taps are lab-only and
/// never enter the stats/capture record). The serial dispatch
/// (batch context absent, or `budgets.tool_batching` false) is
/// byte-identical to the pre-batching loop; the batched dispatch
/// serves through the same post-processing in call order.
/// `tools` stays for evidence resolution and tool schemas, which
/// are not executor work. Public so integration tests can inject
/// a fake executor.
#[allow(clippy::result_large_err)]
#[allow(clippy::too_many_arguments)]
pub async fn run_finder_loop_with<C: ChatClient, E: ToolExecutor + 'static>(
    client: &C,
    model: &str,
    prep: &PrepBundle,
    tools: &RepoTools,
    inputs: &FinderInputs<'_>,
    budgets: LoopBudgets,
    coverage_nudge_prototype: bool,
    lane: &LaneDef,
    lane_index: usize,
    pool: Option<&FinderPool>,
    executor: &E,
    batch: Option<&BatchContext<E>>,
    lab_taps: Option<&LabTapSink>,
) -> Result<FinderOutcome, super::LaneFailure> {
    let effective_prime_budget = effective_prime_trim_budget_bytes(budgets.max_prompt_tokens);
    let effective_diet_bytes =
        effective_diet_retain_bytes(budgets.diet_retain_bytes, budgets.max_prompt_tokens);
    let prompt = build_messages_with_prime_budget(
        prep,
        inputs.secret.as_deref(),
        inputs.instruction.as_deref(),
        lane,
        effective_prime_budget,
    );
    let mut messages = prompt.messages;
    let prompt_visible: HashSet<String> =
        prompt.visibility.verbatim_paths.iter().cloned().collect();
    // The prime is the once-built prefix
    // above; the tool-schema payload is identical every round,
    // serialised once here for measurement only (never sent
    // from this copy — requests keep calling `tool_defs()`).
    let prime_len = messages.len();
    let schema_bytes =
        u32::try_from(serde_json::to_vec(&RepoTools::tool_defs()).map_or(0, |bytes| bytes.len()))
            .unwrap_or(u32::MAX);
    // Prep order is the priority order: diet retention
    // ranks coverage keys by their principal path's position.
    let priority_rank: HashMap<String, usize> = prep
        .changed_files
        .iter()
        .enumerate()
        .map(|(rank, file)| (file.path.clone(), rank))
        .collect();
    let mut usage_responses: Vec<Option<TokenUsage>> = Vec::new();
    let mut model_used = model.to_string();
    let mut executed_calls: u32 = 0;
    // Call-budget count shared across batched and serial dispatch:
    // counts every served call (leaders, single-flight duplicates,
    // inline errors, deadline-unfinished) so `tool_batching` cannot
    // bypass `budgets.max_calls`.
    let mut budgeted_calls: usize = 0;
    let mut tool_bytes: usize = 0;
    let mut exhausted_reason: Option<String> = None;
    let mut repair_used = false;
    // Scaffold inventory state: distinct served
    // read/diff paths and executed search count.
    let mut paths_read: Vec<String> = Vec::new();
    let mut searches_run: usize = 0;
    // Semantic no-progress detector state: distinct
    // evidence served so far, candidate items emitted on
    // repair-continue rounds, dieted tool-call ids, per-pair
    // repeat memory, and the consecutive zero-growth strike
    // count. Any evidence growth resets strikes.
    let mut evidence: HashSet<String> = HashSet::new();
    let mut candidates_emitted: usize = 0;
    let mut dieted_ids: HashSet<String> = HashSet::new();
    let mut dup_stubbed_ids: HashSet<String> = HashSet::new();
    // Prior verbatim successful non-withheld serves keyed by
    // (tool_name, canonical_arguments) -> (msg_idx, call_id).
    let mut verbatim_serves: HashMap<(String, String), (usize, String)> = HashMap::new();
    // Same-batch duplicate stubs awaiting `diet_history` so a
    // stub never points back to a leader dieted before first send.
    let mut pending_batch_dups: Vec<(usize, String, usize)> = Vec::new();
    // Append-only shaping frontier: messages
    // before this index are in final form and never resent
    // differently; advances to `messages.len()` each round
    // after the shaping pass.
    let mut shape_from: usize = 0;
    // Tool-call id -> diet coverage key, recorded per
    // executed call so the diet can retain the newest result
    // per distinct path/pattern.
    let mut coverage_keys: HashMap<String, String> = HashMap::new();
    let mut pair_seen: PairSeenMap = HashMap::new();
    let mut strikes: u32 = 0;
    // Evidence-stagnation streak: consecutive tool
    // rounds whose evidence snapshot did not move.
    let mut stagnation_streak: u32 = 0;
    let mut prev_snapshot: usize = 0;
    let mut search_only_streak: u32 = 0;
    let mut last_observed_prompt_tokens: u64 = 0;
    let mut last_observed_prompt_bytes: u64 = 0;
    let mut token_nudge_80_round: Option<usize> = None;
    let mut finder_tokens: u64 = 0;
    let usd_ceiling_micro = crate::infra::config::review_usd_ceiling_micro(inputs.voice_cfg);
    let finder_rates =
        crate::infra::config::review_usd_rates(inputs.voice_cfg).and_then(|rates| rates.get(model));
    let mut finder_usd_micro: u64 = 0;
    let mut blind_responses: usize = 0;
    // Salvage accumulator: candidates a
    // tool round already emitted (harvested below), ridden
    // out on LaneFailure and on degraded forced-final Ok
    // returns so emitted evidence is not discarded. Live
    // captures supersede on clean or decoded forced-final
    // returns.
    let mut salvage_captures: Vec<CandidateCapture> = Vec::new();
    let mut salvage_drops: Vec<CapturedDrop> = Vec::new();
    let mut salvage_suspects: u32 = 0;
    let mut token_nudged_50 = false;
    let mut token_nudged_80 = false;
    let mut context_window_nudged = false;
    let mut reactive_context_overflow = false;
    let mut pool_nudged = false;
    let mut coverage_nudged = false;
    // Token-keyed coverage nudges + clean-exit guard:
    // one-shot flags; the taps carry the capture-row stamps.
    let mut cov_token_nudged_35 = false;
    let mut cov_token_nudged_65 = false;
    let mut saturation_guard_fired = false;
    // Calibration taps (observation only) and the
    // explicit break-reason mirror of `exhausted_reason`.
    // Stamp this lane's system-message hash at
    // prime-build (the `build_messages` call above); the
    // operator instruction is excluded by construction.
    let mut taps = LoopTaps {
        system_message_sha256: system_message_sha256(lane),
        prompt_visible_paths: prompt.visibility.verbatim_paths.clone(),
        ..LoopTaps::default()
    };
    let mut break_reason = LoopBreakReason::Clean;

    'rounds: for round in 0..budgets.max_rounds {
        if cancelled(inputs) {
            return Err(super::LaneFailure::new(
                CaduceusError::Cancelled,
                usage_responses,
                executed_calls,
                salvage_captures,
                salvage_drops,
                salvage_suspects,
            ));
        }
        if past_deadline(&budgets) {
            exhausted_reason = Some("wall-clock deadline reached".to_string());
            break_reason = LoopBreakReason::Deadline;
            break;
        }
        // Token ceiling: launch-point checks only —
        // at cap, break to the forced-final pass below
        // (bounded retry path, exactly one entry); at 50%/80%
        // of the ceiling, nudge once each while tools remain
        // permitted, carrying the scaffold inventory.
        // Blind gateways (no usage) count zero and never
        // fire. Rounds are a backstop only: no nudge keys off
        // rounds-left, which at backstop distance would fire
        // effectively never.
        if budgets.max_tokens > 0 && finder_tokens >= budgets.max_tokens {
            exhausted_reason = Some("token budget exhausted".to_string());
            break_reason = LoopBreakReason::Tokens;
            break;
        }
        // Pool drain-stop. Once nothing
        // borrowable remains to this lane, it stops starting
        // rounds and takes the forced-final pass below
        // with the distinct `pool` break reason — never the
        // lane-wall `tokens` label when the pool is what
        // bound (posted provenance and calibration censoring
        // read the arm). Checked after cancel/deadline
        // (their precedence is unchanged) and after the
        // lane-local token wall above (a lane at its own
        // wall keeps the wall label; the pool bounds every
        // round the wall does not). No pool (ceiling off)
        // → inert.
        if let Some(pool) = pool {
            if pool.drained_for(lane_index) {
                exhausted_reason = Some("shared review token pool drained".to_string());
                break_reason = LoopBreakReason::Pool;
                break;
            }
        }
        if usd_ceiling_micro
            .is_some_and(|ceiling| finder_usd_micro > 0 && finder_usd_micro >= ceiling)
        {
            exhausted_reason = Some("USD budget exhausted".to_string());
            break_reason = LoopBreakReason::Tokens;
            break;
        }
        if pool.is_some_and(FinderPool::usd_ceiling_exhausted) {
            exhausted_reason = Some("shared review USD ceiling reached".to_string());
            break_reason = LoopBreakReason::Pool;
            break;
        }
        let blind_cap = if usd_ceiling_micro.is_some() {
            Some(super::usd::MAX_BLIND_RESPONSES_WITH_USD_CEILING)
        } else if budgets.max_tokens > 0 || pool.is_some() {
            Some(super::usd::MAX_BLIND_RESPONSES_PER_LANE)
        } else {
            None
        };
        if blind_cap.is_some_and(|cap| blind_responses >= cap) {
            exhausted_reason =
                Some("blind responses (no usage reported) reached ceiling bound".to_string());
            break_reason = LoopBreakReason::Tokens;
            break;
        }
        if let Some(nudge_round) = token_nudge_80_round {
            if round.saturating_sub(nudge_round) > POST_FINAL_NUDGE_GRACE_ROUNDS {
                exhausted_reason =
                    Some("token budget grace rounds exhausted after 80% warning".to_string());
                break_reason = LoopBreakReason::Tokens;
                break;
            }
        }
        if budgets.max_tokens > 0 {
            if !token_nudged_80 && finder_tokens as u128 * 100 >= budgets.max_tokens as u128 * 80 {
                token_nudged_80 = true;
                token_nudged_50 = true;
                token_nudge_80_round = Some(round);
                messages.push(ChatMessage::user(format!(
                    "Token budget nearly exhausted: 80% of your token budget is used. {} \
                     Emit your findings now as exactly one JSON object matching the schema, \
                     citing only evidence already served to you. If you have no supported \
                     findings, reply {{\"findings\":[]}}.",
                    scaffold_inventory(&paths_read, searches_run, candidates_emitted)
                )));
            } else if !token_nudged_50
                && finder_tokens as u128 * 100 >= budgets.max_tokens as u128 * 50
            {
                token_nudged_50 = true;
                messages.push(ChatMessage::user(format!(
                    "Token budget: half of your token budget is used. {} \
                     Wrap up evidence gathering and emit your findings soon as exactly one \
                     JSON object matching the schema, citing only evidence already served \
                     to you. If you have no supported findings, reply {{\"findings\":[]}}.",
                    scaffold_inventory(&paths_read, searches_run, candidates_emitted)
                )));
            }
        }
        // Token-keyed coverage nudges (35/65%): the
        // production form of the coverage inventory below, keyed on
        // lane token spend like the convergence nudges above
        // (rounds stay a backstop). One-shot each, only while
        // unseen files remain and under half of them are tool-read;
        // firing is stamped on taps for the capture tap row.
        if budgets.coverage_token_nudge && budgets.max_tokens > 0 {
            let pct = if !cov_token_nudged_65
                && finder_tokens as u128 * 100 >= budgets.max_tokens as u128 * 65
            {
                Some(65)
            } else if !cov_token_nudged_35
                && finder_tokens as u128 * 100 >= budgets.max_tokens as u128 * 35
            {
                Some(35)
            } else {
                None
            };
            if let Some(pct) = pct {
                let (examined, unseen_total) =
                    unseen_tool_read_count(&prep.changed_files, &prompt_visible, &paths_read);
                if coverage_under_half(examined, unseen_total) {
                    if pct == 35 {
                        cov_token_nudged_35 = true;
                        taps.coverage_token_nudge_35_fired = true;
                    } else {
                        // A 65% fire consumes the 35% threshold
                        // too (mirrors the 50/80 pair above): a
                        // token jump past both must not emit the
                        // 35% inventory late with stale wording.
                        cov_token_nudged_35 = true;
                        cov_token_nudged_65 = true;
                        taps.coverage_token_nudge_65_fired = true;
                    }
                    messages.push(ChatMessage::user(coverage_inventory_text(
                        &prep.changed_files,
                        &prompt_visible,
                        &paths_read,
                        inputs.secret.as_deref(),
                        &format!(" Token budget {pct}% used."),
                    )));
                }
            }
        }
        // Coverage-nudge prototype (lab soak posture):
        // one-shot unseen-files
        // inventory when past 75% of rounds with under half
        // the unseen set tool-read. Zero unseen files never
        // fires. Inventory-only
        // wording (no
        // imperative to stop searching: the anti-thrash bound).
        // Off unless the lab runner
        // opts in via budgets.
        if !coverage_nudged && coverage_nudge_prototype {
            let (examined_unseen, unseen_total) =
                unseen_tool_read_count(&prep.changed_files, &prompt_visible, &paths_read);
            if coverage_nudge_should_fire(
                coverage_nudge_prototype,
                coverage_nudged,
                round,
                budgets.max_rounds,
                examined_unseen,
                unseen_total,
            ) {
                coverage_nudged = true;
                messages.push(ChatMessage::user(coverage_inventory_text(
                    &prep.changed_files,
                    &prompt_visible,
                    &paths_read,
                    inputs.secret.as_deref(),
                    "",
                )));
            }
        }
        // Both shared limits draw on the same one-shot warning per lane.
        if !pool_nudged {
            if let Some(pool) = pool {
                let token_near =
                    pool.cap() > 0 && pool.spent() as u128 * 4 >= pool.cap() as u128 * 3;
                if token_near || pool.usd_ceiling_near() {
                    pool_nudged = true;
                    let warning = if token_near {
                        "Review token pool nearly exhausted: at least 75% of the \
                         shared review token pool is used."
                    } else {
                        "Review USD budget nearly exhausted: at least 75% of the \
                         shared review USD budget is used."
                    };
                    messages.push(ChatMessage::user(format!(
                        "{warning} {} \
                         Wrap up evidence gathering and emit your findings soon as \
                         exactly one JSON object matching the schema, citing only \
                         evidence already served to you. If you have no supported \
                         findings, reply {{\"findings\":[]}}.",
                        scaffold_inventory(&paths_read, searches_run, candidates_emitted)
                    )));
                }
            }
        }
        // A growing `dieted_ids` set means this
        // pass shaped at least one newly appended result
        // into diet form before its first send (append-only:
        // already-sent messages never rewrite).
        let dieted_before = dieted_ids.len();
        diet_history(
            &mut messages,
            &mut dieted_ids,
            &dup_stubbed_ids,
            &coverage_keys,
            budgets.diet_retain_keys,
            effective_diet_bytes,
            &priority_rank,
            shape_from,
        );
        for (dup_idx, dup_call_id, leader_idx) in pending_batch_dups.drain(..) {
            let leader_dieted = messages
                .get(leader_idx)
                .and_then(|m| m.tool_call_id.as_deref())
                .is_some_and(|id| dieted_ids.contains(id));
            if leader_dieted && dup_idx >= shape_from {
                messages[dup_idx].content = messages[leader_idx].content.clone();
                if dup_stubbed_ids.remove(&dup_call_id) {
                    taps.duplicate_reads_stubbed = taps.duplicate_reads_stubbed.saturating_sub(1);
                }
                dieted_ids.insert(dup_call_id);
            }
        }
        shape_from = messages.len();
        let diet_rewrote = dieted_ids.len() > dieted_before;
        let (prime_bytes, history_bytes) = prompt_part_bytes(&messages, prime_len);
        let mut send_bytes = (prime_bytes as u64)
            .saturating_add(history_bytes as u64)
            .saturating_add(schema_bytes as u64);
        let projected_prompt_tokens = project_prompt_tokens(
            send_bytes,
            last_observed_prompt_tokens,
            last_observed_prompt_bytes,
        );
        if budgets.max_prompt_tokens > 0 && projected_prompt_tokens > budgets.max_prompt_tokens {
            exhausted_reason = Some("context window prompt limit reached".to_string());
            break_reason = LoopBreakReason::ContextWindow;
            break;
        }
        if budgets.max_prompt_tokens > 0
            && !context_window_nudged
            && (projected_prompt_tokens as u128) * 100 >= (budgets.max_prompt_tokens as u128) * 80
        {
            context_window_nudged = true;
            taps.context_window_nudge_fired = true;
            messages.push(ChatMessage::user(format!(
                "Context window nearly full: ~80% of the model's prompt limit is used. {} \
                 Stop reading new files and emit your findings now as exactly one JSON object \
                 matching the schema, citing only evidence already served to you. If you have \
                 no supported findings, reply {{\"findings\":[]}}.",
                scaffold_inventory(&paths_read, searches_run, candidates_emitted)
            )));
            shape_from = messages.len();
            let (prime_bytes, history_bytes) = prompt_part_bytes(&messages, prime_len);
            send_bytes = (prime_bytes as u64)
                .saturating_add(history_bytes as u64)
                .saturating_add(schema_bytes as u64);
        }
        taps.rounds_run += 1;
        let mut request = ChatRequest::new(model, messages.clone());
        request.tools = RepoTools::tool_defs();
        request.parallel_tool_calls = Some(budgets.tool_batching);
        request.tool_choice = Some("auto".to_string());
        // Tool rounds send reasoning_effort=low until high
        // effort + verbatim thinking_blocks replay are proven.
        request.reasoning_effort = Some(ReasoningEffort::Low);
        request.max_tokens = Some(super::finder::FINDER_MAX_OUTPUT_TOKENS);
        // Time the `complete()` await only (excludes
        // request build above and accounting below); includes
        // in-client retries/backoff sleeps and ladder resends.
        let send_start = Instant::now();
        let send_outcome = super::finder::complete_with_deadline(
            client,
            request,
            inputs.cancel.clone(),
            budgets.deadline,
        )
        .await;
        // Accumulate before the match (mirrors forced-final):
        // an aborted or failed send is still a real send whose
        // elapsed time belongs in the aggregate.
        taps.model_send_ms = taps.model_send_ms.saturating_add(elapsed_ms(send_start));
        let response: ChatResponse = match send_outcome {
            Ok(response) => response,
            Err(error) => {
                // Cancellation propagates before any deadline
                // reclassification (mirrors the pre-send
                // cancelled→deadline ordering above): the reap
                // relies on the Cancelled LaneFailure to abort.
                if matches!(error, CaduceusError::Cancelled) {
                    return Err(super::LaneFailure::new(
                        error,
                        usage_responses,
                        executed_calls,
                        salvage_captures,
                        salvage_drops,
                        salvage_suspects,
                    ));
                }
                // Deadline race lost: exhaustion by
                // wall clock, not a lane failure — a genuine
                // transport error landing after the deadline
                // reads the same way (the launch check would
                // have exhausted the lane next round anyway).
                if past_deadline(&budgets) {
                    exhausted_reason = Some("wall-clock deadline reached".to_string());
                    break_reason = LoopBreakReason::Deadline;
                    break;
                }
                if crate::llm::client::is_context_length_error(&error) {
                    exhausted_reason =
                        Some("context window limit exceeded by provider".to_string());
                    break_reason = LoopBreakReason::ContextWindow;
                    reactive_context_overflow = true;
                    break;
                }
                return Err(super::LaneFailure::new(
                    error,
                    usage_responses,
                    executed_calls,
                    salvage_captures,
                    salvage_drops,
                    salvage_suspects,
                ));
            }
        };
        if !response.model.is_empty() {
            model_used = truncate_bytes(&response.model, MAX_MODEL_NAME_BYTES);
        }
        usage_responses.push(stamp_send_telemetry(
            &response.usage,
            response.tool_calls.len(),
            &messages,
            prime_len,
            schema_bytes,
            diet_rewrote,
            response.http_attempts,
            response.retry_sleep_ms,
        ));
        if super::usd::is_blind_usage(response.usage.as_ref()) {
            blind_responses = blind_responses.saturating_add(1);
        }
        if let Some(usage) = &response.usage {
            if let Some(prompt_toks) = observed_prompt_tokens(usage) {
                taps.peak_prompt_tokens = taps.peak_prompt_tokens.max(prompt_toks);
                last_observed_prompt_tokens = prompt_toks;
                last_observed_prompt_bytes = send_bytes;
            }
            let counted = weighted_countable_tokens(
                usage,
                inputs.leg_weights.finder_read_milli,
                inputs.leg_weights.finder_write_milli,
            );
            finder_tokens = finder_tokens.saturating_add(counted);
            if let Some(pool) = pool {
                pool.add_spent(counted);
            }
            let (judged_micro, _, _) = super::usd::judge_response(Some(usage), finder_rates);
            finder_usd_micro = finder_usd_micro.saturating_add(judged_micro);
            if let Some(pool) = pool {
                pool.add_spent_usd(judged_micro);
            }
        }
        // A model refusal is deterministic for this prompt: it
        // must never degrade into a decode failure + repair round
        // (which would refuse again) or an empty-findings result.
        // Surface it as the typed refusal error, reason preserved.
        if let Some(error) = response.refusal_error(inputs.secret.as_deref()) {
            return Err(super::LaneFailure::new(
                error,
                usage_responses,
                executed_calls,
                salvage_captures,
                salvage_drops,
                salvage_suspects,
            ));
        }
        if response.tool_calls.is_empty() {
            let content = response.content.clone().unwrap_or_default();
            match parse_candidates(&content) {
                Ok(parsed) => {
                    // Malformed items count as attempted
                    // findings (repair accounting), never as a
                    // document decode failure.
                    candidates_emitted += parsed.item_count;
                    let had_candidates = parsed.item_count > 0;
                    let (captures, mut drops) = match resolve_candidates(
                        parsed.candidates,
                        tools,
                        inputs.voice_cfg,
                        &prep.changed_files,
                        inputs.cancel.as_ref(),
                        budgets.deadline,
                        lane,
                    )
                    .await
                    {
                        Ok(pair) => pair,
                        Err(error) => {
                            return Err(super::LaneFailure::new(
                                error,
                                usage_responses,
                                executed_calls,
                                salvage_captures,
                                salvage_drops,
                                salvage_suspects,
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
                    if had_candidates && captures.is_empty() && !repair_used {
                        repair_used = true;
                        // Emitting candidates is progress: clear
                        // any no-progress strikes.
                        strikes = 0;
                        // Bounded like single-shot:
                        // a many-drop reply must not resend a
                        // megabyte repair prompt to the provider.
                        let reasons = super::synth::truncate_bytes(
                            &drops
                                .iter()
                                .map(|d| format!("{}: {}", d.reason, d.label))
                                .collect::<Vec<_>>()
                                .join("; "),
                            super::finder::MAX_REPAIR_NOTE_BYTES,
                        );
                        messages.push(ChatMessage::assistant(super::finder::repair_echo(
                            &content,
                            inputs.secret.as_deref(),
                        )));
                        messages.push(ChatMessage::user(format!(
                            "Your reply could not be used: all candidates were dropped ({reasons}).\n{}",
                            "Reply with exactly one JSON object matching the schema, citing only evidence inside the diff."
                        )));
                        continue;
                    }
                    // Saturation-aware clean-exit guard:
                    // a first volunteer at under-half
                    // coverage while evidence is still growing
                    // goes back for one evidence pass with the
                    // coverage inventory; saturated evidence
                    // (stagnation streak at/above the guard
                    // window) exits clean immediately. The
                    // volunteered content rides the bounded
                    // repair echo so the resend stays capped
                    // and scrubbed like the repair path above.
                    if budgets.saturation_clean_exit_guard && !saturation_guard_fired {
                        let (examined, unseen_total) = unseen_tool_read_count(
                            &prep.changed_files,
                            &prompt_visible,
                            &paths_read,
                        );
                        if coverage_under_half(examined, unseen_total)
                            && stagnation_streak < GUARD_SATURATION_STREAK
                        {
                            saturation_guard_fired = true;
                            taps.saturation_guard_fired = true;
                            messages.push(ChatMessage::assistant(super::finder::repair_echo(
                                &content,
                                inputs.secret.as_deref(),
                            )));
                            messages.push(ChatMessage::user(coverage_inventory_text(
                                &prep.changed_files,
                                &prompt_visible,
                                &paths_read,
                                inputs.secret.as_deref(),
                                " Evidence is still growing and coverage is under half \
                                 the unseen set, so one more evidence pass is required \
                                 before findings are accepted; examine the unseen \
                                 files below, then emit findings.",
                            )));
                            continue;
                        }
                    }
                    let stats = taps.finish(
                        &evidence,
                        &pair_seen,
                        &paths_read,
                        executed_calls,
                        LoopBreakReason::Clean,
                        StallNudgeOutcome::FindingsEmitted,
                        token_nudged_50,
                        token_nudged_80,
                        pool_nudged,
                        false,
                        None,
                    );
                    return Ok(FinderOutcome {
                        captures,
                        drops,
                        usage_responses,
                        model_used,
                        tool_calls: executed_calls,
                        degraded: None,
                        suspect_decode_failures: parsed.suspect_decode_failures,
                        loop_stats: Some(stats),
                    });
                }
                Err(e) => {
                    if repair_used {
                        exhausted_reason = Some(format!("final findings decode failed: {e}"));
                        break_reason = LoopBreakReason::Decode;
                        break;
                    }
                    repair_used = true;
                    messages.push(ChatMessage::assistant(super::finder::repair_echo(
                        &content,
                        inputs.secret.as_deref(),
                    )));
                    messages.push(ChatMessage::user(format!(
                        "Your reply could not be used: {}\n{}",
                        truncate_bytes(&e, 2048),
                        "Reply with exactly one JSON object matching the schema, \
                         or call tools to gather more evidence first."
                    )));
                    continue;
                }
            }
        }
        // Salvage harvest: a tool round's
        // content is never parsed on the live path (the
        // tool calls above took precedence), so a lane
        // that emitted findings alongside tool calls and
        // then dies keeps them only if harvested here.
        // Best-effort by construction: prose content,
        // root decode faults, and cancel/deadline during
        // resolve harvest nothing and never fail the round;
        // per-item decode faults (and all-dropped parses)
        // still salvage their drops and suspect counts.
        // Harvested items do
        // not touch `candidates_emitted` (the model's
        // round outcome is unchanged). Captures are kept
        // to the per-lane keep cap with the excess recorded
        // as over_cap drops (mirroring resolve's own drain
        // on the live path); drop rows
        // themselves aggregate uncapped, as on the live path.
        if let Some(content) = response.content.as_deref() {
            if !content.trim().is_empty() {
                if let Ok(parsed) = parse_candidates(content) {
                    if parsed.item_count > 0 {
                        if let Ok((captures, drops)) = resolve_candidates(
                            parsed.candidates,
                            tools,
                            inputs.voice_cfg,
                            &prep.changed_files,
                            inputs.cancel.as_ref(),
                            budgets.deadline,
                            lane,
                        )
                        .await
                        {
                            salvage_suspects =
                                salvage_suspects.saturating_add(parsed.suspect_decode_failures);
                            let mut all_drops = parsed.drops;
                            for drop in &mut all_drops {
                                drop.source_finder
                                    .get_or_insert_with(|| lane.id.to_string());
                            }
                            all_drops.extend(drops);
                            let room = MAX_FINDINGS_PER_LANE.saturating_sub(salvage_captures.len());
                            let mut kept = captures;
                            let excess = kept.split_off(room.min(kept.len()));
                            for extra in excess {
                                all_drops.push(drop_from_capture(DROP_OVER_CAP, &extra));
                            }
                            salvage_captures.extend(kept);
                            salvage_drops.extend(all_drops);
                        }
                    }
                }
            }
        }

        taps.max_batch_width = taps.max_batch_width.max(response.tool_calls.len() as u32);
        messages.push(assistant_message(&response));
        // Observations for the no-progress detector below:
        // (name, arguments, result text) per executed call.
        // The repeat round must execute before it can be
        // judged — action equality alone never trips.
        let mut observations: Vec<(String, String, String)> = Vec::new();
        // This round's executed tool durations (ms),
        // folded at every round exit.
        let mut round_durations: Vec<u64> = Vec::new();
        // Batched dispatch: launches run ahead under the
        // run-owned semaphore (reply order, single-flight
        // dedupe); serving below is strictly in call order
        // through the same apply_served post-processing as
        // serial, so served bytes are identical given same
        // results. Gate order mirrors serial per call:
        // cancel, then call budget, then deadline.
        if let Some(batch_ctx) = batch.filter(|_| budgets.tool_batching) {
            let parsed_args: Vec<Option<Value>> = response
                .tool_calls
                .iter()
                .map(|call| {
                    serde_json::from_str::<Value>(&call.arguments)
                        .ok()
                        .filter(Value::is_object)
                })
                .collect();
            let budgeted_at_reply = budgeted_calls;
            // Counts every gate Proceed this reply: launched
            // leaders, single-flight duplicates, and inline
            // resolutions alike, matching serial `max_calls`.
            let mut counted_calls: usize = 0;
            let mut freeze_reason: Option<FreezeKind> = None;
            let mut gate = |_idx: usize| -> LaunchGate {
                if cancelled(inputs) {
                    return LaunchGate::Abort;
                }
                if budgeted_at_reply + counted_calls >= budgets.max_calls {
                    freeze_reason = Some(FreezeKind::Calls);
                    return LaunchGate::Freeze(FreezeKind::Calls);
                }
                if past_deadline(&budgets) {
                    freeze_reason = Some(FreezeKind::Deadline);
                    return LaunchGate::Freeze(FreezeKind::Deadline);
                }
                counted_calls += 1;
                LaunchGate::Proceed
            };
            // Non-counting launch-moment recheck (cancel +
            // deadline only): the permit wait inside the
            // scheduler may cross the deadline after `gate`
            // already proceeded.
            let mut launch_ok = || -> LaunchGate {
                if cancelled(inputs) {
                    return LaunchGate::Abort;
                }
                if past_deadline(&budgets) {
                    return LaunchGate::Freeze(FreezeKind::Deadline);
                }
                LaunchGate::Proceed
            };
            let slots = match execute_reply_batch(
                Arc::clone(&batch_ctx.executor),
                &response.tool_calls,
                &parsed_args,
                Arc::clone(&batch_ctx.sema),
                &mut gate,
                &mut launch_ok,
            )
            .await
            {
                Ok(slots) => slots,
                Err(_) => {
                    return Err(super::LaneFailure::new(
                        CaduceusError::Cancelled,
                        usage_responses,
                        executed_calls,
                        salvage_captures,
                        salvage_drops,
                        salvage_suspects,
                    ));
                }
            };
            // freeze_reason is read below once gate's last use has
            // ended its &mut captures; the closure itself is not Drop.
            for idx in 0..response.tool_calls.len() {
                if cancelled(inputs) {
                    return Err(super::LaneFailure::new(
                        CaduceusError::Cancelled,
                        usage_responses,
                        executed_calls,
                        salvage_captures,
                        salvage_drops,
                        salvage_suspects,
                    ));
                }
                let call = &response.tool_calls[idx];
                // Resolve this slot to a served result (cloned:
                // duplicates share the leader's result, errors
                // included) plus its execution span, if any, and
                // whether it counts as executed (leaders,
                // inline resolutions, and deadline-unfinished
                // launches count; duplicates do not).
                let (result, exec_ms, count_executed): (
                    Result<ToolResult, String>,
                    Option<u64>,
                    bool,
                ) = match &slots[idx] {
                    CallOutcome::Launched(result, ms) => (result.clone(), Some(*ms), true),
                    CallOutcome::DuplicateOf(leader) => match &slots[*leader] {
                        CallOutcome::Launched(result, _) => (result.clone(), None, false),
                        CallOutcome::DeadlineUnfinished => (
                            Err("batched call not completed before batch deadline".to_string()),
                            None,
                            false,
                        ),
                        _ => (
                            Err("batched call failed internally".to_string()),
                            None,
                            false,
                        ),
                    },
                    CallOutcome::InlineError(error) => (Err(error.clone()), None, true),
                    CallOutcome::DeadlineUnfinished => (
                        Err("batched call not completed before batch deadline".to_string()),
                        None,
                        true,
                    ),
                    CallOutcome::NotLaunched => {
                        match freeze_reason {
                            Some(FreezeKind::Calls) => {
                                exhausted_reason = Some("tool-call budget exhausted".to_string());
                                break_reason = LoopBreakReason::Calls;
                            }
                            _ => {
                                exhausted_reason = Some("wall-clock deadline reached".to_string());
                                break_reason = LoopBreakReason::Deadline;
                            }
                        }
                        taps.stubbed_calls +=
                            answer_remaining(&mut messages, &response.tool_calls, idx);
                        fold_tool_round(&mut taps, &mut round_durations);
                        break 'rounds;
                    }
                };
                if let Some(ms) = exec_ms {
                    taps.tool_exec_ms = taps.tool_exec_ms.saturating_add(ms);
                    round_durations.push(ms);
                    // Record at the serve point
                    // in reply order, so tap order is call
                    // order even when completions reordered.
                    // Only launched leaders carry `exec_ms`;
                    // duplicates share the leader's row.
                    if let Some(args) = parsed_args[idx].as_ref() {
                        record_lab_tap(
                            lab_taps,
                            lane.id,
                            u32::try_from(round).unwrap_or(u32::MAX),
                            &call.name,
                            lab_path_arg(&call.name, args),
                            ms,
                        );
                    }
                }
                budgeted_calls = budgeted_calls.saturating_add(1);
                let tool_bytes_hit = {
                    let mut state = ServeState {
                        evidence: &mut evidence,
                        taps: &mut taps,
                        searches_run: &mut searches_run,
                        paths_read: &mut paths_read,
                        prep,
                        coverage_keys: &mut coverage_keys,
                        executed_calls: &mut executed_calls,
                        tool_bytes: &mut tool_bytes,
                        observations: &mut observations,
                        messages: &mut messages,
                        dieted_ids: &dieted_ids,
                        dup_stubbed_ids: &mut dup_stubbed_ids,
                        verbatim_serves: &mut verbatim_serves,
                        pending_batch_dups: &mut pending_batch_dups,
                        shape_from,
                        secret: inputs.secret.as_deref(),
                        max_tool_bytes: budgets.max_tool_bytes,
                    };
                    apply_served(
                        &mut state,
                        call,
                        parsed_args[idx].as_ref(),
                        &result,
                        count_executed,
                    )
                };
                if tool_bytes_hit {
                    exhausted_reason = Some("tool-byte budget exhausted".to_string());
                    break_reason = LoopBreakReason::ToolBytes;
                    taps.stubbed_calls +=
                        answer_remaining(&mut messages, &response.tool_calls, idx + 1);
                    fold_tool_round(&mut taps, &mut round_durations);
                    break 'rounds;
                }
            }
        } else {
            for (idx, call) in response.tool_calls.iter().enumerate() {
                if cancelled(inputs) {
                    return Err(super::LaneFailure::new(
                        CaduceusError::Cancelled,
                        usage_responses,
                        executed_calls,
                        salvage_captures,
                        salvage_drops,
                        salvage_suspects,
                    ));
                }
                if budgeted_calls >= budgets.max_calls {
                    exhausted_reason = Some("tool-call budget exhausted".to_string());
                    break_reason = LoopBreakReason::Calls;
                    taps.stubbed_calls +=
                        answer_remaining(&mut messages, &response.tool_calls, idx);
                    fold_tool_round(&mut taps, &mut round_durations);
                    break 'rounds;
                }
                if past_deadline(&budgets) {
                    exhausted_reason = Some("wall-clock deadline reached".to_string());
                    break_reason = LoopBreakReason::Deadline;
                    taps.stubbed_calls +=
                        answer_remaining(&mut messages, &response.tool_calls, idx);
                    fold_tool_round(&mut taps, &mut round_durations);
                    break 'rounds;
                }
                // B3: malformed arguments are a per-call tool error.
                let args_value: Option<Value> = serde_json::from_str::<Value>(&call.arguments)
                    .ok()
                    .filter(Value::is_object);
                let result = match &args_value {
                    // Tool-exec seam: time the executor
                    // await only. Malformed-args errors and stubbed
                    // calls never enter the timing aggregates.
                    Some(args) => {
                        let tool_start = Instant::now();
                        let result = executor.execute(call, args).await;
                        let tool_ms = elapsed_ms(tool_start);
                        taps.tool_exec_ms = taps.tool_exec_ms.saturating_add(tool_ms);
                        round_durations.push(tool_ms);
                        // Serial executions
                        // serve in call order by construction.
                        record_lab_tap(
                            lab_taps,
                            lane.id,
                            u32::try_from(round).unwrap_or(u32::MAX),
                            &call.name,
                            lab_path_arg(&call.name, args),
                            tool_ms,
                        );
                        result
                    }
                    None => Err(invalid_args(call, "arguments are not a JSON object")),
                };
                budgeted_calls = budgeted_calls.saturating_add(1);
                let tool_bytes_hit = {
                    let mut state = ServeState {
                        evidence: &mut evidence,
                        taps: &mut taps,
                        searches_run: &mut searches_run,
                        paths_read: &mut paths_read,
                        prep,
                        coverage_keys: &mut coverage_keys,
                        executed_calls: &mut executed_calls,
                        tool_bytes: &mut tool_bytes,
                        observations: &mut observations,
                        messages: &mut messages,
                        dieted_ids: &dieted_ids,
                        dup_stubbed_ids: &mut dup_stubbed_ids,
                        verbatim_serves: &mut verbatim_serves,
                        pending_batch_dups: &mut pending_batch_dups,
                        shape_from,
                        secret: inputs.secret.as_deref(),
                        max_tool_bytes: budgets.max_tool_bytes,
                    };
                    apply_served(&mut state, call, args_value.as_ref(), &result, true)
                };
                if tool_bytes_hit {
                    exhausted_reason = Some("tool-byte budget exhausted".to_string());
                    break_reason = LoopBreakReason::ToolBytes;
                    taps.stubbed_calls +=
                        answer_remaining(&mut messages, &response.tool_calls, idx + 1);
                    fold_tool_round(&mut taps, &mut round_durations);
                    break 'rounds;
                }
            }
        }
        // Normal round exit folds this round's executed
        // durations before the detector judges the round.
        fold_tool_round(&mut taps, &mut round_durations);
        // Semantic no-progress detector (OpenHands
        // stuck-detector semantics): a round is a repeat only
        // when its action signature AND its observation digest
        // both match an earlier round. A repeat with zero
        // evidence growth since that pair last occurred earns
        // a strike; growth (new paths/spans served, searches
        // with hits, candidates emitted) resets strikes. A
        // repeat whose previous result the diet had truncated
        // in the prompt just sent is excused outright — the
        // model is recovering evidence the diet removed, and
        // the re-serve is a different observation (full text
        // vs stub). Persistent spinning still breaks: strikes
        // at the limit, or one pair's zero-growth repeats past
        // the occurrence cap however much intervening
        // evidence-free rounds reset the strike count, goes
        // straight to the forced-final pass with everything
        // gathered intact.
        observations.sort();
        let mut hasher = DefaultHasher::new();
        for (name, arguments, text) in &observations {
            hasher.write(name.as_bytes());
            hasher.write_u8(0);
            hasher.write(canonical_arguments(arguments).as_bytes());
            hasher.write_u8(0);
            hasher.write(text.as_bytes());
            hasher.write_u8(0);
        }
        let signature: Vec<(String, String)> = observations
            .iter()
            .map(|(name, arguments, _)| (name.clone(), canonical_arguments(arguments)))
            .collect();
        let pair_key = (signature, hasher.finish());
        let evidence_snapshot = evidence.len() + candidates_emitted;
        let current_ids: HashSet<String> = response
            .tool_calls
            .iter()
            .map(|call| call.id.clone())
            .collect();
        let mut break_for_no_progress = false;
        let mut round_was_recovery = false;
        let mut round_was_counted_recovery = false;
        match pair_seen.get_mut(&pair_key) {
            Some(info) => {
                let recovery = info.call_ids.iter().any(|id| dieted_ids.contains(id));
                round_was_recovery = recovery;
                if recovery {
                    taps.diet_excuses_taken += 1;
                    taps.judge_nudge(false);
                    strikes = 0;
                    // The first recovery per pair stays
                    // fully excused; later recoveries
                    // advance both occurrence counters and the
                    // stagnation streak, so a cyclic re-read loop
                    // across diet-evicted paths breaks via the
                    // detector (typically stagnation first, the
                    // occurrence arms when growth interleaves)
                    // instead of burning to the outer walls blind.
                    info.recoveries += 1;
                    if info.recoveries > 1 {
                        round_was_counted_recovery = true;
                        info.occurrences += 1;
                        info.zero_growth_occurrences += 1;
                    }
                    info.evidence_snapshot = evidence_snapshot;
                    info.call_ids = current_ids;
                    break_for_no_progress = info.zero_growth_occurrences >= PAIR_OCCURRENCE_LIMIT
                        || info.occurrences >= PAIR_LIFETIME_LIMIT;
                } else {
                    taps.repeat_events_total += 1;
                    taps.first_repeat_round.get_or_insert((round + 1) as u32);
                    let growth = evidence_snapshot > info.evidence_snapshot;
                    info.occurrences += 1;
                    info.evidence_snapshot = evidence_snapshot;
                    info.call_ids = current_ids;
                    if growth {
                        taps.judge_nudge(false);
                        strikes = 0;
                    } else {
                        taps.judge_nudge(true);
                        taps.strikes_earned_total += 1;
                        taps.first_strike_round.get_or_insert((round + 1) as u32);
                        strikes += 1;
                        info.zero_growth_occurrences += 1;
                    }
                    break_for_no_progress = strikes >= NO_PROGRESS_STRIKE_LIMIT
                        || info.zero_growth_occurrences >= PAIR_OCCURRENCE_LIMIT
                        || info.occurrences >= PAIR_LIFETIME_LIMIT;
                }
            }
            None => {
                taps.judge_nudge(false);
                pair_seen.insert(
                    pair_key,
                    PairInfo {
                        evidence_snapshot,
                        occurrences: 1,
                        zero_growth_occurrences: 0,
                        recoveries: 0,
                        call_ids: current_ids,
                    },
                );
                strikes = 0;
            }
        }
        if break_for_no_progress {
            exhausted_reason = Some("repeated tool calls with no progress".to_string());
            break_reason = if strikes >= NO_PROGRESS_STRIKE_LIMIT {
                LoopBreakReason::NoProgressStrikes
            } else {
                LoopBreakReason::NoProgressOccurrence
            };
            break;
        }
        // Search-only streak tracking: consecutive rounds with only `search`
        // calls (no `read_file` or `file_diff`) stop resetting stagnation at
        // `MAX_SEARCH_ONLY_STREAK` and nudge once toward ranged reads.
        let has_search = response.tool_calls.iter().any(|c| c.name == "search");
        let has_read_or_diff = response
            .tool_calls
            .iter()
            .any(|c| matches!(c.name.as_str(), "read_file" | "file_diff"));
        if has_search && !has_read_or_diff {
            search_only_streak = search_only_streak.saturating_add(1);
        } else {
            search_only_streak = 0;
        }
        // Evidence-stagnation bound: a first
        // (fully excused) recovery resets the streak; a
        // counted recovery serves no new evidence and
        // advances it like any zero-growth round, so cycling
        // recoveries cannot clear the bound forever.
        if round_was_recovery && !round_was_counted_recovery {
            stagnation_streak = 0;
        } else if search_only_streak >= MAX_SEARCH_ONLY_STREAK || evidence_snapshot == prev_snapshot
        {
            stagnation_streak += 1;
        } else {
            stagnation_streak = 0;
        }
        prev_snapshot = evidence_snapshot;
        if stagnation_streak >= EVIDENCE_STAGNATION_LIMIT {
            exhausted_reason = Some("no new evidence across consecutive rounds".to_string());
            break_reason = LoopBreakReason::NoProgressStagnation;
            break;
        }
        if search_only_streak == MAX_SEARCH_ONLY_STREAK {
            messages.push(ChatMessage::user(format!(
                "You have issued only search calls for {MAX_SEARCH_ONLY_STREAK} \
                 consecutive rounds. Read the located lines directly with \
                 read_file(path, start_line, end_line) or file_diff(path) \
                 instead of continuing to grep."
            )));
        }
        // Stall scaffold: any strike below
        // the limit nudges with the inventory AND the repeated
        // actions named (tool + principal only, sorted,
        // capped — prompt-side guidance to the emitting
        // model, never observation text) — emit from gathered
        // evidence or change calls. Advisory only: tools
        // remain permitted and the detector, token ceiling,
        // and round backstop still terminate.
        if (1..NO_PROGRESS_STRIKE_LIMIT).contains(&strikes) {
            taps.stall_nudge_fired = true;
            if taps.stall_nudge_outcome == StallNudgeOutcome::NotFired && !taps.nudge_pending {
                taps.nudge_pending = true;
            }
            let mut repeated: Vec<String> = response
                .tool_calls
                .iter()
                .map(|call| {
                    let args = serde_json::from_str::<Value>(&call.arguments)
                        .ok()
                        .filter(Value::is_object);
                    coverage_key(call, args.as_ref())
                })
                .collect();
            repeated.sort();
            repeated.dedup();
            let repeated = truncate_bytes(&repeated.join(", "), 256);
            messages.push(ChatMessage::user(format!(
                "Repeated tool calls produced no new evidence. Repeated: {repeated}. {} \
                 Emit findings from the evidence already served to you, or gather new \
                 evidence with different calls.",
                scaffold_inventory(&paths_read, searches_run, candidates_emitted)
            )));
        }
        // A completed tool round resets the one-shot repair
        // allowance for a later decode failure (frozen loop
        // algorithm).
        if executed_calls > 0 {
            repair_used = false;
        }
    }

    let reason = match &exhausted_reason {
        Some(existing) => existing.clone(),
        None => {
            break_reason = LoopBreakReason::Rounds;
            "round budget exhausted".to_string()
        }
    };

    // Forced-final synthesis keeps the tool-round request shape in Tier 1
    // (tools, parallel_tool_calls, reasoning_effort=low, no response_format)
    // with only tool_choice="none" and the appended prompt so prefix caching
    // holds. Tier 2 (strict schema, no tools, no tool_choice, reasoning off)
    // runs at most once if Tier 1 hits HTTP 400, emits spurious tool calls or
    // empty content, or fails to decode. Past the deadline or cancelled,
    // degrade immediately — never hang.
    if cancelled(inputs) {
        return Err(super::LaneFailure::new(
            CaduceusError::Cancelled,
            usage_responses,
            executed_calls,
            salvage_captures,
            salvage_drops,
            salvage_suspects,
        ));
    }
    if past_deadline(&budgets) {
        return Ok(FinderOutcome {
            captures: salvage_captures,
            drops: salvage_drops,
            usage_responses,
            model_used,
            tool_calls: executed_calls,
            degraded: Some(reason.clone()),
            suspect_decode_failures: salvage_suspects,
            loop_stats: Some(taps.finish(
                &evidence,
                &pair_seen,
                &paths_read,
                executed_calls,
                break_reason,
                StallNudgeOutcome::LaneEndedOther,
                token_nudged_50,
                token_nudged_80,
                pool_nudged,
                false,
                None,
            )),
        });
    }
    let mut compacted = false;
    if reactive_context_overflow {
        compacted = compact_messages_for_forced_final(
            &mut messages,
            prime_len,
            budgets.max_prompt_tokens,
            false,
        );
    }
    let forced_final_prompt = |compacted: bool| {
        let note = if compacted {
            " Earlier tool rounds were compacted to fit the model's context window."
        } else {
            ""
        };
        format!(
            "Tool budget exhausted. Emit your findings now as exactly one JSON \
             object matching the schema, citing only evidence already served \
             to you. {} If you have no supported findings, reply {{\"findings\":[]}}.{note}",
            scaffold_inventory(&paths_read, searches_run, candidates_emitted)
        )
    };
    messages.push(ChatMessage::user(forced_final_prompt(compacted)));
    // Tier 1 allows one bounded retry on transient transport errors; terminal
    // errors degrade at once except HTTP 400, which falls through to Tier 2.
    let mut tier1_response: Option<ChatResponse> = None;
    let mut final_cause: Option<String> = None;
    let mut tier1_http_400 = false;
    let mut tier1_context_overflow = false;
    for _attempt in 0..2 {
        if cancelled(inputs) {
            return Err(super::LaneFailure::new(
                CaduceusError::Cancelled,
                usage_responses,
                executed_calls,
                salvage_captures,
                salvage_drops,
                salvage_suspects,
            ));
        }
        if past_deadline(&budgets) {
            break;
        }
        let mut final_request = ChatRequest::new(model, messages.clone());
        final_request.tools = RepoTools::tool_defs();
        final_request.parallel_tool_calls = Some(budgets.tool_batching);
        final_request.tool_choice = Some("none".to_string());
        final_request.reasoning_effort = Some(ReasoningEffort::Low);
        final_request.max_tokens = Some(super::finder::FINDER_MAX_OUTPUT_TOKENS);
        let final_send_start = Instant::now();
        let final_outcome = super::finder::complete_with_deadline(
            client,
            final_request,
            inputs.cancel.clone(),
            budgets.deadline,
        )
        .await;
        taps.model_send_ms = taps
            .model_send_ms
            .saturating_add(elapsed_ms(final_send_start));
        match final_outcome {
            Ok(response) => {
                tier1_response = Some(response);
                break;
            }
            Err(CaduceusError::Cancelled) => {
                return Err(super::LaneFailure::new(
                    CaduceusError::Cancelled,
                    usage_responses,
                    executed_calls,
                    salvage_captures,
                    salvage_drops,
                    salvage_suspects,
                ));
            }
            Err(err) => {
                let transient = super::verifier::is_transient(&err);
                tier1_http_400 = matches!(err, CaduceusError::LlmApi { status: 400, .. });
                tier1_context_overflow = crate::llm::client::is_context_length_error(&err);
                final_cause = Some(final_failure_cause(&err));
                if !transient || tier1_http_400 {
                    break;
                }
            }
        }
    }
    let mut final_parsed = None;
    let mut tier1_decode_fallback = false;
    let mut fallback_completion: Option<u32> = None;
    if let Some(response) = tier1_response {
        // Record Tier 1 usage before checking refusal/fallback so neither
        // tier's spend is dropped or double-counted.
        if !response.model.is_empty() {
            model_used = truncate_bytes(&response.model, MAX_MODEL_NAME_BYTES);
        }
        usage_responses.push(stamp_send_telemetry(
            &response.usage,
            response.tool_calls.len(),
            &messages,
            prime_len,
            schema_bytes,
            false,
            response.http_attempts,
            response.retry_sleep_ms,
        ));
        if let Some(usage) = &response.usage {
            if let Some(prompt_toks) = observed_prompt_tokens(usage) {
                taps.peak_prompt_tokens = taps.peak_prompt_tokens.max(prompt_toks);
            }
        }
        if let Some(pool) = pool {
            if let Some(usage) = &response.usage {
                pool.add_spent(weighted_countable_tokens(
                    usage,
                    inputs.leg_weights.finder_read_milli,
                    inputs.leg_weights.finder_write_milli,
                ));
                let (judged_micro, _, _) = super::usd::judge_response(Some(usage), finder_rates);
                pool.add_spent_usd(judged_micro);
            }
        }
        if let Some(error) = response.refusal_error(inputs.secret.as_deref()) {
            // Deterministic refusal degrades immediately without falling through.
            return Ok(FinderOutcome {
                captures: salvage_captures,
                drops: salvage_drops,
                usage_responses,
                model_used,
                tool_calls: executed_calls,
                degraded: Some(format!("{reason}; final synthesis refused: {error}")),
                suspect_decode_failures: salvage_suspects,
                loop_stats: Some(taps.finish(
                    &evidence,
                    &pair_seen,
                    &paths_read,
                    executed_calls,
                    break_reason,
                    StallNudgeOutcome::LaneEndedOther,
                    token_nudged_50,
                    token_nudged_80,
                    pool_nudged,
                    true,
                    None,
                )),
            });
        }
        let tier1_completion = completion_tokens_u32(&response.usage);
        let content = response.content.clone().unwrap_or_default();
        if response.tool_calls.is_empty() && !content.trim().is_empty() {
            if let Ok(parsed) = parse_candidates(&content) {
                final_parsed = Some((parsed, tier1_completion));
            }
        }
        if final_parsed.is_none() {
            tier1_decode_fallback = true;
            fallback_completion = tier1_completion;
        }
    } else if !tier1_http_400 {
        let cause_suffix = match &final_cause {
            Some(cause) => format!(" ({cause})"),
            None => String::new(),
        };
        return Ok(FinderOutcome {
            captures: salvage_captures,
            drops: salvage_drops,
            usage_responses,
            model_used,
            tool_calls: executed_calls,
            degraded: Some(format!(
                "{reason}; final synthesis call failed{cause_suffix}"
            )),
            suspect_decode_failures: salvage_suspects,
            loop_stats: Some(taps.finish(
                &evidence,
                &pair_seen,
                &paths_read,
                executed_calls,
                break_reason,
                StallNudgeOutcome::LaneEndedOther,
                token_nudged_50,
                token_nudged_80,
                pool_nudged,
                true,
                None,
            )),
        });
    }

    let (parsed_outcome, final_completion) = match final_parsed {
        Some((parsed, completion)) => (Some(parsed), completion),
        None => {
            if cancelled(inputs) {
                return Err(super::LaneFailure::new(
                    CaduceusError::Cancelled,
                    usage_responses,
                    executed_calls,
                    salvage_captures,
                    salvage_drops,
                    salvage_suspects,
                ));
            }
            if past_deadline(&budgets) {
                let degraded = if tier1_decode_fallback {
                    format!("{reason}; final synthesis could not be decoded")
                } else {
                    let cause_suffix = match &final_cause {
                        Some(cause) => format!(" ({cause})"),
                        None => String::new(),
                    };
                    format!("{reason}; final synthesis call failed{cause_suffix}")
                };
                return Ok(FinderOutcome {
                    captures: salvage_captures,
                    drops: salvage_drops,
                    usage_responses,
                    model_used,
                    tool_calls: executed_calls,
                    degraded: Some(degraded),
                    suspect_decode_failures: salvage_suspects,
                    loop_stats: Some(taps.finish(
                        &evidence,
                        &pair_seen,
                        &paths_read,
                        executed_calls,
                        break_reason,
                        StallNudgeOutcome::LaneEndedOther,
                        token_nudged_50,
                        token_nudged_80,
                        pool_nudged,
                        true,
                        fallback_completion,
                    )),
                });
            }
            taps.forced_final_fallback_used = true;
            if tier1_context_overflow {
                // Pop Tier 1's forced-final prompt before aggressive compaction
                // so Tier 2 never sends duplicated or adjacent user messages.
                messages.pop();
                let tier2_compacted = compact_messages_for_forced_final(
                    &mut messages,
                    prime_len,
                    budgets.max_prompt_tokens,
                    true,
                );
                messages.push(ChatMessage::user(forced_final_prompt(
                    compacted || tier2_compacted,
                )));
            }
            let mut fallback_request = ChatRequest::new(model, messages.clone());
            fallback_request.response_format = Some(super::finder::strict_response_format());
            // Strict proxies reject tool_choice: "none" when tools is empty.
            fallback_request.tool_choice = None;
            fallback_request.reasoning_effort = Some(ReasoningEffort::None);
            fallback_request.max_tokens = Some(super::finder::FINDER_MAX_OUTPUT_TOKENS);
            let fallback_send_start = Instant::now();
            let fallback_outcome = super::finder::complete_with_deadline(
                client,
                fallback_request,
                inputs.cancel.clone(),
                budgets.deadline,
            )
            .await;
            taps.model_send_ms = taps
                .model_send_ms
                .saturating_add(elapsed_ms(fallback_send_start));
            let fallback_response = match fallback_outcome {
                Ok(response) => response,
                Err(CaduceusError::Cancelled) => {
                    return Err(super::LaneFailure::new(
                        CaduceusError::Cancelled,
                        usage_responses,
                        executed_calls,
                        salvage_captures,
                        salvage_drops,
                        salvage_suspects,
                    ));
                }
                Err(err) => {
                    let cause = final_failure_cause(&err);
                    return Ok(FinderOutcome {
                        captures: salvage_captures,
                        drops: salvage_drops,
                        usage_responses,
                        model_used,
                        tool_calls: executed_calls,
                        degraded: Some(format!("{reason}; final synthesis call failed ({cause})")),
                        suspect_decode_failures: salvage_suspects,
                        loop_stats: Some(taps.finish(
                            &evidence,
                            &pair_seen,
                            &paths_read,
                            executed_calls,
                            break_reason,
                            StallNudgeOutcome::LaneEndedOther,
                            token_nudged_50,
                            token_nudged_80,
                            pool_nudged,
                            true,
                            fallback_completion,
                        )),
                    });
                }
            };
            if !fallback_response.model.is_empty() {
                model_used = truncate_bytes(&fallback_response.model, MAX_MODEL_NAME_BYTES);
            }
            // Tier 2 sends no tools (schema bytes 0) and no diet pass precedes it.
            usage_responses.push(stamp_send_telemetry(
                &fallback_response.usage,
                fallback_response.tool_calls.len(),
                &messages,
                prime_len,
                0,
                false,
                fallback_response.http_attempts,
                fallback_response.retry_sleep_ms,
            ));
            if let Some(usage) = &fallback_response.usage {
                if let Some(prompt_toks) = observed_prompt_tokens(usage) {
                    taps.peak_prompt_tokens = taps.peak_prompt_tokens.max(prompt_toks);
                }
            }
            if let Some(pool) = pool {
                if let Some(usage) = &fallback_response.usage {
                    pool.add_spent(weighted_countable_tokens(
                        usage,
                        inputs.leg_weights.finder_read_milli,
                        inputs.leg_weights.finder_write_milli,
                    ));
                    let (judged_micro, _, _) =
                        super::usd::judge_response(Some(usage), finder_rates);
                    pool.add_spent_usd(judged_micro);
                }
            }
            if let Some(error) = fallback_response.refusal_error(inputs.secret.as_deref()) {
                return Ok(FinderOutcome {
                    captures: salvage_captures,
                    drops: salvage_drops,
                    usage_responses,
                    model_used,
                    tool_calls: executed_calls,
                    degraded: Some(format!("{reason}; final synthesis refused: {error}")),
                    suspect_decode_failures: salvage_suspects,
                    loop_stats: Some(taps.finish(
                        &evidence,
                        &pair_seen,
                        &paths_read,
                        executed_calls,
                        break_reason,
                        StallNudgeOutcome::LaneEndedOther,
                        token_nudged_50,
                        token_nudged_80,
                        pool_nudged,
                        true,
                        None,
                    )),
                });
            }
            let completion = completion_tokens_u32(&fallback_response.usage);
            let content = fallback_response.content.clone().unwrap_or_default();
            (parse_candidates(&content).ok(), completion)
        }
    };

    match parsed_outcome {
        Some(parsed) => {
            let (captures, mut drops) = match resolve_candidates(
                parsed.candidates,
                tools,
                inputs.voice_cfg,
                &prep.changed_files,
                inputs.cancel.as_ref(),
                budgets.deadline,
                lane,
            )
            .await
            {
                Ok(pair) => pair,
                Err(error) => {
                    return Err(super::LaneFailure::new(
                        error,
                        usage_responses,
                        executed_calls,
                        salvage_captures,
                        salvage_drops,
                        salvage_suspects,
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
            Ok(FinderOutcome {
                captures,
                drops,
                usage_responses,
                model_used,
                tool_calls: executed_calls,
                degraded: Some(format!("{reason}; findings emitted in a final pass")),
                suspect_decode_failures: parsed.suspect_decode_failures,
                loop_stats: Some(taps.finish(
                    &evidence,
                    &pair_seen,
                    &paths_read,
                    executed_calls,
                    break_reason,
                    StallNudgeOutcome::LaneEndedOther,
                    token_nudged_50,
                    token_nudged_80,
                    pool_nudged,
                    true,
                    final_completion,
                )),
            })
        }
        None => Ok(FinderOutcome {
            captures: salvage_captures,
            drops: salvage_drops,
            usage_responses,
            model_used,
            tool_calls: executed_calls,
            degraded: Some(format!("{reason}; final synthesis could not be decoded")),
            suspect_decode_failures: salvage_suspects,
            loop_stats: Some(taps.finish(
                &evidence,
                &pair_seen,
                &paths_read,
                executed_calls,
                break_reason,
                StallNudgeOutcome::LaneEndedOther,
                token_nudged_50,
                token_nudged_80,
                pool_nudged,
                true,
                final_completion,
            )),
        }),
    }
}
