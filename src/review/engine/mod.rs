//! Phase 1 in-daemon static review engine (spec
//! `docs/architecture/caduceus-3.md` Phase 1).
//!
//! The engine runs finder-only over a daemon-built prep bundle:
//! prep (this module's `prep`) + the deterministic static lane
//! (`static_analysis`) feed one LLM finder (`finder`, with the
//! budgeted tool loop in `loop` over `tools`), evidence resolves
//! against the mirror (`RepoTools`), findings dedupe (`dedupe`),
//! and the result is a `ReviewResultV3` the finalizer publishes
//! through the canonical v3 sticky renderer. Since 2.1 the
//! blinded verifier and banded gate run over deduped clusters
//! at the deadline stage-entry check; verdicts derive from
//! the persisted rows and the summary stays a template.

pub mod capture;
pub mod dedupe;
pub mod finder;
pub mod lanes;
pub mod r#loop;
pub mod prep;
pub mod static_analysis;
pub mod synth;
pub mod tool_exec;
pub mod tools;
pub mod usd;
pub mod verifier;
pub mod worker_run;

use prep::PrepBundle;
use tools::RepoTools;

use crate::infra::config::Config;
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::llm::client::ChatClient;
use crate::review::gate::{
    static_path_guard_applies, GateAction, GateDecision, GateErrorClass, GateEvidence, GateInput,
    GateReason, PreGate, VerifierHalf,
};
use crate::review::{
    derive_verdict_v3, is_provisional, validate_review_result_v3, ExecutionStatus, FindingV3,
    ReviewResultV3, ReviewV3, TokenUsage, Verification, REVIEW_SCHEMA_VERSION_V3,
};
use futures_util::FutureExt;
use tokio_util::sync::CancellationToken;

/// Inputs for one engine run (see [`run_engine`]).
#[derive(Clone)]
pub struct EngineInputs<'a> {
    /// Voice configuration for per-finding checks (M8).
    pub voice_cfg: &'a Config,
    /// LLM API key value for egress redaction, if any. Never
    /// rendered by `Debug` (security M4).
    pub secret: Option<String>,
    /// Operator standing instruction for the trusted zone.
    pub instruction: Option<String>,
    /// Finder model identifier (already resolved by the caller).
    pub model: String,
    /// Verifier model identifier (already resolved by the
    /// caller; resolution failure is caller-side terminal).
    pub verifier_model: String,
    pub cancel: Option<CancellationToken>,
    /// Run the budgeted tool loop (`loop`) instead of one call.
    pub use_tools: bool,
    /// Tool-loop budgets (rounds/calls/bytes/deadline).
    pub budgets: r#loop::LoopBudgets,
    pub started_at: Option<chrono::DateTime<chrono::Utc>>,
    pub finished_at: Option<chrono::DateTime<chrono::Utc>>,
    /// H0-ECHO prep timings sidecar from the caller's
    /// `build_prep_timed` call (prep ran before the engine in
    /// both regimes). `None` = unmeasured — the capture then
    /// carries no prep echoes.
    pub prep_timings: Option<prep::PrepTimings>,
}

impl std::fmt::Debug for EngineInputs<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineInputs")
            .field("secret", &self.secret.as_ref().map(|_| "<redacted>"))
            .field("model", &self.model)
            .field("verifier_model", &self.verifier_model)
            .field("use_tools", &self.use_tools)
            .field("started_at", &self.started_at)
            .field("finished_at", &self.finished_at)
            .finish_non_exhaustive()
    }
}

/// Placeholder verifier row for clusters the verifier never
/// ran on (legacy / static-exempt / pre-entry gate-off): the
/// null outcome makes capture assembly read no verifier half
/// and no error, with honest zero attempts/sends.
fn no_verifier_row() -> verifier::VerifiedCluster {
    verifier::VerifiedCluster {
        half: VerifierHalf::Outcome {
            verdict: Verification::Uncertain,
            confidence: 0,
            category_agrees: true,
        },
        outcome: None,
        attempts: 0,
        sends: 0,
        usage: Vec::new(),
        model_reported: None,
        span_read: verifier::SpanReadOutcome::NotAttempted,
        effort: None,
    }
}

/// Internal per-lane result of the fan-out: the lane
/// travels with its result so the reap never re-pairs
/// positionally. Failure isolation and usage carry-out
/// live here; the wire record (`LaneFailureRecord`) is
/// populated by a later slice — this internal carry type
/// deliberately stays distinct from it.
pub(crate) struct LaneOutcome {
    pub lane: &'static lanes::LaneDef,
    pub result: LaneResult,
}

pub(crate) enum LaneResult {
    Ok(finder::FinderOutcome),
    Failed(LaneFailure),
    Skipped(lanes::LaneSkip),
}

/// One lane's failure with the usage it accrued before
/// failing, carried into run totals. `error` keeps the
/// full cause for reap classification (Cancelled aborts;
/// the first failure in lane order is the zero-Ok return);
/// the reap maps this onto the scrubbed wire record
/// (`synth::lane_failure_records`).
///
/// `captures`/`drops`/`suspect_decode_failures` are the
/// L4 S4 salvage payload: candidates the lane had already
/// emitted and resolved before dying, with their drop and
/// per-item decode-failure accounting (tool-loop error
/// paths only — the single-shot path has no resolved
/// captures at any of its exits, and the panic/pre-launch
/// paths carry empty by construction). The merge salvages
/// them flagged lane-unavailable: GateOff/provisional,
/// never verifier-confirmed (see the PreGate arm in
/// `run_engine`).
pub struct LaneFailure {
    pub error: CaduceusError,
    pub usage_responses: Vec<Option<crate::review::TokenUsage>>,
    pub tool_calls: u32,
    pub captures: Vec<finder::CandidateCapture>,
    pub drops: Vec<finder::CapturedDrop>,
    pub suspect_decode_failures: u32,
}

/// Counts-only rendering: error text and captures can embed
/// model-supplied content (paths, spans) that never belongs
/// in logs via `Debug`.
impl std::fmt::Debug for LaneFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LaneFailure")
            .field("tool_calls", &self.tool_calls)
            .field("suspect_decode_failures", &self.suspect_decode_failures)
            .finish_non_exhaustive()
    }
}

impl LaneFailure {
    fn new(
        error: CaduceusError,
        usage_responses: Vec<Option<crate::review::TokenUsage>>,
        tool_calls: u32,
        captures: Vec<finder::CandidateCapture>,
        drops: Vec<finder::CapturedDrop>,
        suspect_decode_failures: u32,
    ) -> Self {
        Self {
            error,
            usage_responses,
            tool_calls,
            captures,
            drops,
            suspect_decode_failures,
        }
    }

    /// Catch-unwind conversion: the panic payload is
    /// classified and discarded — never stored, never
    /// formatted (payloads can embed request fragments).
    /// A panicking lane's loop-local usage and salvage
    /// accumulator are unwound with it, so the carry is
    /// empty by construction — panic salvages nothing.
    fn panic() -> Self {
        Self::new(
            CaduceusError::Other("finder lane panicked".to_string()),
            Vec::new(),
            0,
            Vec::new(),
            Vec::new(),
            0,
        )
    }
}

/// WA-3 all-skipped literal (O-1 shape, mirrored from the
/// loop deadline reasons). Reserved since L4 S5 retired the
/// zero-Ok refusal: every lane skipped pre-launch now
/// publishes the honest partial (skip reasons in the
/// degraded aggregate) instead of refusing with this string.
/// Retained byte-exact beside its token-ceiling twin.
pub const NO_FINDER_LANE_RAN_DEADLINE_LITERAL: &str =
    "no finder lane ran: wall-clock deadline reached before any lane launched";

/// Reserved WA-3 token-ceiling literal. Still unreachable:
/// its producer would be a lane-launch token-ceiling skip
/// (`LaneSkip::TokenCeiling`), but lanes launch concurrently
/// (spend ~0 at launch), so the D6 review ceiling binds via
/// per-lane caps and pre-gate/pre-synth launch checks instead,
/// and in-loop ceiling exhaustion is degraded-Ok (never a
/// skip) — no code path emits this string.
pub const NO_FINDER_LANE_RAN_TOKEN_CEILING_LITERAL: &str =
    "no finder lane ran: token ceiling reached before any lane launched";

async fn wait_cancelled(token: &Option<CancellationToken>) {
    match token {
        Some(token) => token.cancelled().await,
        None => std::future::pending::<()>().await,
    }
}

/// The verifier minimum reserve (J1, CAD-118), defined in
/// `loop` beside the pool it carves out of. Re-exported here
/// because #640 published it at this path first; keep both
/// paths working (gen-10 review, PR #635).
pub use r#loop::VERIFIER_MINIMUM_TOKENS;

/// Lane token wall after the review-ceiling clamp (D6): a
/// zero ceiling leaves the bucket wall untouched; a zero
/// wall (unlimited tier) takes the ceiling; otherwise the
/// tighter of the two. Single definition shared by the
/// per-lane budget construction and the shared pool's
/// effective wall, so floor sizing cannot drift from the
/// walls lanes actually run with (gen-4 review, PR #635).
fn clamped_lane_wall(ceiling: u64, wall: u64) -> u64 {
    if ceiling > 0 {
        if wall == 0 {
            ceiling
        } else {
            wall.min(ceiling)
        }
    } else {
        wall
    }
}

/// Collapse identical per-lane degraded notes to their
/// first occurrence, counting repeats inline: a note seen
/// on `n > 1` lanes renders its head with a `(n lanes)`
/// suffix ahead of the `; `-joined consequence tail, e.g.
/// `token budget exhausted (2 lanes); findings emitted in
/// a final pass`. First-seen order is preserved, so
/// distinct reasons keep lane order.
pub fn dedupe_lane_notes(notes: Vec<String>) -> Vec<String> {
    let mut seen: Vec<(String, usize)> = Vec::new();
    for note in notes {
        if let Some((_, count)) = seen.iter_mut().find(|(held, _)| *held == note) {
            *count += 1;
        } else {
            seen.push((note, 1));
        }
    }
    seen.into_iter()
        .map(|(note, count)| {
            if count == 1 {
                note
            } else if let Some((head, tail)) = note.split_once("; ") {
                format!("{head} ({count} lanes); {tail}")
            } else {
                format!("{note} ({count} lanes)")
            }
        })
        .collect()
}

/// Run the engine over a prep bundle: LLM finder (single call
/// or tool loop) + static lane, merged through dedupe, then
/// the verifier stage at the deadline entry check — blinded
/// verifier over verifiable clusters, banded gate per cluster,
/// verdict derived from the persisted rows only. Returns the
/// validated v3 document plus the capture record assembled
/// from the same pre-gate inputs (never blob-derived). The
/// document validates against the v3 contract or the run is
/// an execution failure; terminal verifier errors abort
/// before any assembly.
pub async fn run_engine<C: ChatClient>(
    client: &C,
    prep: &PrepBundle,
    tools: &RepoTools,
    inputs: &EngineInputs<'_>,
) -> CaduceusResult<(ReviewResultV3, capture::CaptureRecord)> {
    // Parallel lane fan-out (Phase 2.2): one finder future
    // per lane over the same prep, collected in
    // lane-definition order. The semaphore is fresh per run
    // and held lane-wide for the whole pass; permits ==
    // LANES.len(), so it is non-binding at 3 lanes/3 permits
    // (its function is the named limiter for a future
    // lane-count/verifier-join revisit; verifier calls do
    // not acquire it in v1). The host-wide finder bound
    // stays worker_parallelism × LANES.len() via the
    // scheduler pool permit the caller already holds — lanes
    // must never acquire Pool::admit (self-deadlock at
    // worker_parallelism = 1, scheduler pool contract).
    // Review-level token ceiling (spec D6): resolved once per
    // run and consulted only at launch points (per-lane budget
    // construction below, pre-gate, between verifier calls via
    // the verifier cap, pre-synth) — never mid-call.
    let review_token_ceiling = crate::infra::config::review_token_ceiling(inputs.voice_cfg);
    // USD ceiling (CAD-119): judged in parallel at the same
    // launch points, standard undiscounted rates (fairness
    // basis). Lanes launch concurrently with ~0 spent, so the
    // lane-wall conversion uses the conservative max-rate
    // fallback; later launch points convert at the accumulated
    // mix (see `usd::affordable_tokens`).
    let usd_ceiling_micro = crate::infra::config::review_usd_ceiling_micro(inputs.voice_cfg);
    let usd_rates = crate::infra::config::review_usd_rates(inputs.voice_cfg);
    let finder_rates = usd_rates.and_then(|rates| rates.get(inputs.model.as_str()));
    let verifier_rates = usd_rates.and_then(|rates| rates.get(inputs.verifier_model.as_str()));
    // Slice B (#739): leg weights resolved once per run; the
    // review ceiling and verifier carve convert to weighted
    // units at the effective finder factor (identity at the
    // reporting stage — factor 1_000_000, face weights). The
    // USD lane cap converts too, so the effective-wall min
    // never mixes face and weighted units. The lane wall
    // (face-value from bucketed()) converts here at the same
    // resolved factor — never the nominal stage factor.
    let leg_weights = usd::resolve_leg_weights(
        usd_rates,
        inputs.model.as_str(),
        inputs.verifier_model.as_str(),
        r#loop::LEG_WEIGHT_STAGE,
    );
    let leg_factor_eff = r#loop::leg_weight_factor_milli(u64::from(leg_weights.finder_read_milli));
    let review_token_ceiling_weighted =
        r#loop::convert_leg_weighted(review_token_ceiling, leg_factor_eff);
    let verifier_minimum_weighted =
        r#loop::convert_leg_weighted(r#loop::VERIFIER_MINIMUM_TOKENS, leg_factor_eff);
    let lane_wall_weighted =
        r#loop::convert_leg_weighted(inputs.budgets.max_tokens, leg_factor_eff);
    let lane_usd_cap: Option<u64> = match (usd_ceiling_micro, finder_rates) {
        (Some(ceiling), Some(rates)) => Some(
            r#loop::convert_leg_weighted(
                usd::affordable_tokens(ceiling, rates, 0, 0),
                leg_factor_eff,
            )
            .max(1),
        ),
        _ => None,
    };
    // L4 S2 (CAD-118): shared finder pool, sized once per run
    // from the same ceiling and EFFECTIVE lane wall the lanes
    // launch against (token clamp and USD lane cap included,
    // gen-7 review, PR #635: sizing the cap term from the raw
    // bucket wall while floors used the clamped wall made
    // the 75% nudge unreachable under a binding USD ceiling).
    // `None` when the cap is 0 (ceiling off, or not above the
    // verifier minimum) — the pool then never nudges and
    // registers nothing. Floors likewise size from the
    // effective wall, never the raw bucket wall: with the
    // ceiling below the wall a raw-wall floor can exceed the
    // lane's own borrowable share of the cap (gen-2 review).
    let effective_wall = clamped_lane_wall(review_token_ceiling_weighted, lane_wall_weighted);
    let effective_wall = match lane_usd_cap {
        Some(cap) if effective_wall == 0 => cap,
        Some(cap) => effective_wall.min(cap),
        None => effective_wall,
    };
    let pool_cap = r#loop::pool_cap_tokens(
        review_token_ceiling_weighted,
        effective_wall,
        lanes::LANES.len(),
        verifier_minimum_weighted,
    );
    let pool: Option<std::sync::Arc<r#loop::FinderPool>> = (pool_cap > 0).then(|| {
        std::sync::Arc::new(r#loop::FinderPool::new(
            pool_cap,
            effective_wall,
            lanes::LANES.len(),
        ))
    });
    let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(lanes::LANES.len()));
    // PR-H1 batched tool execution: one run-owned executor +
    // execution semaphore beside the lane semaphore (lanes
    // draw execution permits per launch; the two semaphores
    // compose). Created once per run from a single tools
    // clone, never per call or per lane. The width is the
    // TOOL_BATCH_WIDTH placeholder until the H0 contention
    // readout derives the value.
    let tool_executor = std::sync::Arc::new(tool_exec::RepoToolExecutor {
        tools: tools.clone(),
    });
    let tool_batch_sema =
        std::sync::Arc::new(tokio::sync::Semaphore::new(tool_exec::TOOL_BATCH_WIDTH));
    let tool_batching = crate::infra::config::tool_batching(inputs.voice_cfg);
    let batch_ctx = tool_exec::BatchContext {
        executor: std::sync::Arc::clone(&tool_executor),
        sema: std::sync::Arc::clone(&tool_batch_sema),
    };
    let lane_futures: Vec<_> = lanes::LANES
        .iter()
        .enumerate()
        .map(|(lane_index, lane)| {
            let semaphore = std::sync::Arc::clone(&semaphore);
            let pool = pool.clone();
            let tool_executor = std::sync::Arc::clone(&tool_executor);
            let batch_ctx = batch_ctx.clone();
            async move {
                let pool_inner = pool.clone();
                // Catch-unwind (order 4): a panicking lane
                // future becomes a class-only `LaneFailure`
                // instead of aborting the whole run; the
                // payload is discarded unread.
                match std::panic::AssertUnwindSafe(async move {
                    let failed = |error: CaduceusError| LaneOutcome {
                        lane,
                        result: LaneResult::Failed(LaneFailure::new(
                            error,
                            Vec::new(),
                            0,
                            Vec::new(),
                            Vec::new(),
                            0,
                        )),
                    };
                    if inputs
                        .cancel
                        .as_ref()
                        .is_some_and(|token| token.is_cancelled())
                    {
                        return failed(CaduceusError::Cancelled);
                    }
                    // Cancellable permit acquire BEFORE any finder
                    // work: a lane cancelled while queued never sends.
                    let permit = tokio::select! {
                        permitted = semaphore.acquire_owned() => match permitted {
                            Ok(permit) => permit,
                            Err(_) => {
                                return failed(CaduceusError::Other(
                                    "lane semaphore closed".to_string(),
                                ));
                            }
                        },
                        _ = wait_cancelled(&inputs.cancel) => {
                            return failed(CaduceusError::Cancelled);
                        }
                    };
                    // Pre-launch deadline check after acquire, on
                    // the same absolute Instant every lane shares
                    // (per-lane budgets are copies, deadline copied
                    // verbatim — never recomputed): expired =>
                    // skipped, zero sends.
                    if inputs
                        .budgets
                        .deadline
                        .is_some_and(|d| std::time::Instant::now() >= d)
                    {
                        return LaneOutcome {
                            lane,
                            result: LaneResult::Skipped(lanes::LaneSkip::Deadline),
                        };
                    }
                    let _permit = permit;
                    // L4 S2 (CAD-118): this lane now holds its
                    // C-lite floor via the RAII guard — drop
                    // releases it on every exit (return,
                    // failure, unwind). Created after the
                    // deadline skip above, so skipped lanes
                    // never register.
                    let _floor_guard = pool_inner
                        .as_deref()
                        .map(|pool| r#loop::FloorGuard::new(pool, lane_index));
                    let finder_inputs = finder::FinderInputs {
                        voice_cfg: inputs.voice_cfg,
                        secret: inputs.secret.clone(),
                        cancel: inputs.cancel.clone(),
                        instruction: inputs.instruction.clone(),
                        deadline: inputs.budgets.deadline,
                        leg_weights,
                    };
                    // Lane-launch ceiling check (D6): the lane's
                    // token wall is capped at the review ceiling
                    // (lanes launch concurrently, so spent is ~0
                    // here; the pooled bound lands at the later
                    // launch points). A zero tier wall (unlimited)
                    // takes the review ceiling as its wall.
                    let mut lane_budgets = inputs.budgets;
                    // PR-H1: resolved once per run from config
                    // (engine entry, like the shared deadline);
                    // lane copies carry it verbatim.
                    lane_budgets.tool_batching = tool_batching;
                    lane_budgets.max_tokens =
                        clamped_lane_wall(review_token_ceiling_weighted, lane_wall_weighted);
                    // USD lane-launch cap (CAD-119): parallel to
                    // the token cap above, converting the full
                    // ceiling at the finder model's standard
                    // rates (spent ≈ 0 here; the pooled bound
                    // lands at the later launch points).
                    if let Some(cap) = lane_usd_cap {
                        lane_budgets.max_tokens = if lane_budgets.max_tokens == 0 {
                            cap
                        } else {
                            lane_budgets.max_tokens.min(cap)
                        };
                    }
                    let result = if inputs.use_tools {
                        r#loop::run_finder_loop_with(
                            client,
                            &inputs.model,
                            prep,
                            tools,
                            &finder_inputs,
                            lane_budgets,
                            lane,
                            lane_index,
                            pool_inner.as_deref(),
                            &*tool_executor,
                            tool_batching.then_some(&batch_ctx),
                            None,
                        )
                        .await
                    } else {
                        finder::run_finder_single(
                            client,
                            &inputs.model,
                            prep,
                            tools,
                            &finder_inputs,
                            lane,
                        )
                        .await
                    };
                    match result {
                        Ok(outcome) => LaneOutcome {
                            lane,
                            result: LaneResult::Ok(outcome),
                        },
                        Err(failure) => LaneOutcome {
                            lane,
                            result: LaneResult::Failed(failure),
                        },
                    }
                })
                .catch_unwind()
                .await
                {
                    Ok(outcome) => outcome,
                    Err(_payload) => LaneOutcome {
                        lane,
                        result: LaneResult::Failed(LaneFailure::panic()),
                    },
                }
            }
        })
        .collect();
    let lane_outcomes = futures_util::future::join_all(lane_futures).await;

    // Reap rules 1\u20134, in lane-definition order (join_all over
    // LANES-ordered futures; each outcome carries its lane \u2014
    // never completion order, never positional pairing):
    // Rule 1 \u2014 first Cancelled aborts after the full reap,
    // nothing publishes; Rule 2 \u2014 other failures isolate:
    // captures/drops merge over Ok lanes only, while failed
    // lanes contribute their carried usage/tool calls at
    // the single merge site below; Rule 3 \u2014 degraded-Ok is
    // in the Ok set; Rule 4 \u2014 skips collect, never failures.
    // Zero-Ok publish shapes are L4 S5's fall-through (below,
    // once static is known), not the reap's.
    let mut ok_outcomes: Vec<finder::FinderOutcome> = Vec::new();
    let mut failures: Vec<(&'static lanes::LaneDef, LaneFailure)> = Vec::new();
    let mut skips: Vec<(&'static lanes::LaneDef, lanes::LaneSkip)> = Vec::new();
    let mut saw_cancelled = false;
    let mut ok_count = 0usize;
    let mut ok_notes: Vec<String> = Vec::new();
    let mut lane_usage: Vec<capture::CaptureLaneUsage> = Vec::new();
    let mut lane_skips: Vec<capture::CaptureLaneSkip> = Vec::new();
    let mut lane_loop_stats: Vec<capture::CaptureLaneLoopStats> = Vec::new();
    // CAD-94 coverage inputs, collected at the same reap site
    // as the capture strata: union of tap-read paths over Ok
    // lanes plus each launched lane's dominant stop label.
    let mut examined_paths: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut lane_stops: Vec<(String, &'static str)> = Vec::new();
    // L2-S5: the priority set (same cap the coverage report
    // judges against below) for per-lane examined-priority
    // counts on the capture rows.
    let priority_paths: std::collections::HashSet<&str> = prep
        .changed_files
        .iter()
        .take(synth::priority_set_size(
            prep.changed_files.len(),
            inputs.budgets.max_calls,
        ))
        .map(|file| file.path.as_str())
        .collect();
    for outcome in lane_outcomes {
        let lane = outcome.lane;
        match outcome.result {
            LaneResult::Ok(outcome) => {
                ok_count += 1;
                lane_usage.push(capture::CaptureLaneUsage {
                    lane: lane.id.to_string(),
                    model_used: outcome.model_used.clone(),
                    usage_responses: outcome.usage_responses.clone(),
                });
                if let Some(stats) = &outcome.loop_stats {
                    let mut row = capture::CaptureLaneLoopStats::from_tap(lane.id, stats);
                    row.examined_priority_count =
                        capture::examined_priority_count(&stats.paths_read, &priority_paths);
                    lane_loop_stats.push(row);
                    examined_paths.extend(stats.paths_read.iter().cloned());
                    lane_stops.push((lane.id.to_string(), stats.break_reason.as_str()));
                }
                if let Some(note) = &outcome.degraded {
                    ok_notes.push(note.clone());
                }
                ok_outcomes.push(outcome);
            }
            LaneResult::Failed(failure) => {
                if matches!(failure.error, CaduceusError::Cancelled) {
                    saw_cancelled = true;
                } else {
                    failures.push((lane, failure));
                }
            }
            LaneResult::Skipped(skip) => {
                lane_skips.push(capture::CaptureLaneSkip {
                    lane: lane.id.to_string(),
                    reason: skip.as_str().to_string(),
                });
                skips.push((lane, skip));
            }
        }
    }
    if saw_cancelled {
        return Err(CaduceusError::Cancelled);
    }
    // Wire records from the single mapping fn; the O-6
    // aggregate renders its `<class>` from these records.
    let failure_refs: Vec<(&str, &CaduceusError)> = failures
        .iter()
        .map(|(lane, f)| (lane.id, &f.error))
        .collect();
    let lane_failure_records = synth::lane_failure_records(&failure_refs, inputs.secret.as_deref());
    let class_by_lane: std::collections::HashMap<&'static str, &str> = failures
        .iter()
        .zip(lane_failure_records.iter())
        .map(|((lane, _), record)| (lane.id, record.class.as_str()))
        .collect();
    let lane_unavailable = !failures.is_empty() || !skips.is_empty();
    let finder_model = ok_outcomes.first().map(|o| o.model_used.clone());

    let static_report = static_analysis::run_static(prep);
    // L4 S5 (CAD-118, G2 decided 2026-12-18): the WA-3
    // zero-Ok publish precondition is retired. Zero Ok
    // lanes no longer refuse publication when static is
    // empty; the run falls through to the merge below and
    // publishes an honest partial — the degraded aggregate
    // names every lane's failure class / skip reason,
    // salvaged captures (if any) ride GateOff, and with
    // nothing salvaged the finding set is empty under the
    // Incomplete prefix. Silence here read as a hung bot;
    // the scheduler publish route now owns this shape (the
    // old Err arm's partial-capture refusal is unreachable
    // from the engine). Static-only publish (zero Ok +
    // static findings) is the same fall-through, unchanged.

    // Merge Ok lanes in lane-definition order into the single
    // outcome the downstream stages consume. Failed lanes
    // contribute usage, tool calls, and their L4 S4 salvage
    // payload (already-emitted captures/drops) - this merge
    // is the single addition point for failed-carried totals:
    // failed usage must never be added anywhere else. The
    // merged usage vec is
    // the lane-ordered concatenation of Ok-lane vectors
    // followed by failed lanes' carried usage in lane
    // order; there are no per-lane placeholder slots.
    let model_used = finder_model.clone().unwrap_or_default();
    let mut merged = finder::FinderOutcome {
        captures: Vec::new(),
        drops: Vec::new(),
        usage_responses: Vec::new(),
        model_used,
        tool_calls: 0,
        degraded: None,
        suspect_decode_failures: 0,
        // Synthetic merge of per-lane outcomes; their stats
        // ride the reap-collected rows, not this aggregate.
        loop_stats: None,
    };
    for ok in ok_outcomes {
        merged.captures.extend(ok.captures);
        merged.drops.extend(ok.drops);
        merged.usage_responses.extend(ok.usage_responses);
        merged.tool_calls = merged.tool_calls.saturating_add(ok.tool_calls);
        merged.suspect_decode_failures = merged
            .suspect_decode_failures
            .saturating_add(ok.suspect_decode_failures);
    }
    // L4 S4 (CAD-118): lanes whose failure carries salvage
    // captures — their findings ride the merged outcome but
    // classify GateOff below (the L1 gate-off stamp path),
    // never verifier-confirmed: the producing lane is
    // unavailable, so its claims stay provisional.
    let salvaged_lanes: std::collections::HashSet<&'static str> = failures
        .iter()
        .filter(|(_, failure)| !failure.captures.is_empty())
        .map(|(lane, _)| lane.id)
        .collect();
    for (_, failure) in failures {
        merged.captures.extend(failure.captures);
        merged.drops.extend(failure.drops);
        merged.suspect_decode_failures = merged
            .suspect_decode_failures
            .saturating_add(failure.suspect_decode_failures);
        merged.usage_responses.extend(failure.usage_responses);
        merged.tool_calls = merged.tool_calls.saturating_add(failure.tool_calls);
    }
    // O-6 aggregate: lane-ordered failure/skip clauses with
    // each failure's wire `<class>`, the deduped Ok-notes
    // tail (identical per-lane notes collapse with counts), and
    // the `findings from N of M lanes` trailer; composed
    // before the single scrub downstream (scrub site
    // unchanged). No failed/skipped lanes \u21d2 the legacy
    // `"; "` join of Ok notes, byte-identical. The
    // `Incomplete review:` prefix is `build_summary`'s \u2014
    // the note carries none of its own.
    let mut clauses: Vec<String> = Vec::new();
    for lane in lanes::LANES {
        if let Some(class) = class_by_lane.get(lane.id) {
            clauses.push(format!("lane {} failed ({class})", lane.id));
        } else if let Some((_, skip)) = skips
            .iter()
            .find(|(skipped, _)| std::ptr::eq(*skipped, lane))
        {
            clauses.push(format!("lane {} skipped ({})", lane.id, skip.as_str()));
        }
    }
    let ok_notes = dedupe_lane_notes(ok_notes);
    merged.degraded = if clauses.is_empty() {
        (!ok_notes.is_empty()).then(|| ok_notes.join("; "))
    } else {
        let mut text = format!(
            "{}; findings from {} of {} lanes",
            clauses.join("; "),
            ok_count,
            lanes::LANES.len()
        );
        if ok_notes.is_empty() {
            text.push('.');
        } else {
            text.push_str(": ");
            text.push_str(&ok_notes.join("; "));
        }
        Some(text)
    };
    let outcome = merged;

    let mut merged = outcome.findings();
    merged.extend(static_report.findings);
    let deduped = dedupe::dedupe_findings(merged);
    let clusters = &deduped.clusters;

    // Stage entry (DV-6), single site immediately after
    // dedupe: entered iff the run deadline has not expired
    // and the pooled finder-only countable spend has not
    // reached the pooled pre-gate cap below (L3 quantity via
    // the one `countable_tokens`). Past the cap the gate
    // stays off — zero verifier sends, findings publish
    // GateOff/provisional — and the L5 sum below includes
    // the same finder spend against its pooled cap.
    let finder_only_tokens: u64 = outcome
        .usage_responses
        .iter()
        .filter_map(|u| u.as_ref())
        .map(|u| {
            r#loop::weighted_countable_tokens(
                u,
                leg_weights.finder_read_milli,
                leg_weights.finder_write_milli,
            )
        })
        .fold(0u64, u64::saturating_add);
    // Pooled pre-gate cap (J1/CAD-118 shape): the finder-only
    // sum is POOLED across lanes, so it is compared against
    // the pooled cap `min(ceiling − V, wall × N)` — never a
    // single lane's wall (#636: three clean lanes pooling
    // 1.42M starved the verifier against the 1.3M B0 lane
    // wall). V is the verifier minimum reserve; the review
    // ceiling remains the hard outer bound at the verifier
    // and synth caps. A zero ceiling defers to the pooled
    // wall; both zero disables the gate-off (uncapped).
    let pooled_finder_cap = match (review_token_ceiling_weighted, lane_wall_weighted) {
        (0, 0) => None,
        (0, wall) => Some(wall.saturating_mul(lanes::LANES.len() as u64)),
        (ceiling, 0) => Some(ceiling.saturating_sub(verifier_minimum_weighted)),
        (ceiling, wall) => Some(
            ceiling
                .saturating_sub(verifier_minimum_weighted)
                .min(wall.saturating_mul(lanes::LANES.len() as u64)),
        ),
    };
    // `None` = uncapped (both bounds zero); `Some(0)` = the
    // ceiling is already consumed by the verifier reserve, so
    // any positive finder spend gates off. Zero finder spend
    // (blind gateway) always enters — fail-open.
    let token_ceiling_pre_gate =
        pooled_finder_cap.is_some_and(|cap| finder_only_tokens > 0 && finder_only_tokens >= cap);
    // USD pre-gate (CAD-119): the same finder responses judged
    // at standard rates against the USD ceiling; either
    // ceiling keeps the gate off.
    let mut finder_usd = usd::UsdAccumulator::with_leg_weights(
        leg_weights.finder_read_milli,
        leg_weights.finder_write_milli,
    );
    finder_usd.accumulate(&outcome.usage_responses, finder_rates);
    let usd_ceiling_pre_gate = usd_ceiling_micro
        .is_some_and(|ceiling| finder_usd.micro_usd >= ceiling && finder_usd.micro_usd > 0);
    let ceiling_pre_gate = token_ceiling_pre_gate || usd_ceiling_pre_gate;
    let gate_entered = !ceiling_pre_gate
        && !inputs
            .budgets
            .deadline
            .is_some_and(|d| std::time::Instant::now() >= d);
    let pres: Vec<PreGate> = clusters
        .iter()
        .map(|cluster| {
            if cluster.representative.legacy {
                PreGate::Legacy
            } else if dedupe::exemption_applies(cluster.static_tier) {
                PreGate::StaticExempt
            } else if !gate_entered
                || salvaged_lanes.contains(cluster.representative.source_finder.as_str())
            {
                // GateOff arm doubles as the L4 S4 salvage
                // stamp: a representative the failed lane
                // produced publishes provisional, exactly
                // like a ceiling gate-off.
                PreGate::GateOff
            } else {
                PreGate::Verifiable
            }
        })
        .collect();

    // The verifier runs only over Verifiable clusters; its
    // rows map back by cluster index over that subset. A
    // terminal error propagates before any assembly.
    let verifiable_reps: Vec<FindingV3> = clusters
        .iter()
        .zip(pres.iter())
        .filter(|(_, pre)| **pre == PreGate::Verifiable)
        .map(|(cluster, _)| cluster.representative.clone())
        .collect();
    // H0-ECHO verifier stage wall: whole `verify_clusters`
    // call (assembly incl. span reads, sends, decode, repair);
    // taken only when the stage is entered.
    let mut verifier_ms: Option<u64> = None;
    let verified_subset = if verifiable_reps.is_empty() {
        Vec::new()
    } else {
        let verifier_start = std::time::Instant::now();
        let verified = verifier::verify_clusters(
            client,
            &inputs.verifier_model,
            &verifiable_reps,
            prep,
            tools,
            &verifier::VerifierInputs {
                voice_cfg: inputs.voice_cfg,
                secret: inputs.secret.clone(),
                cancel: inputs.cancel.clone(),
                deadline: inputs.budgets.deadline,
                // L4 (J1(b)) + D6: verifier accumulation is
                // checked against the run token ceiling with
                // finder spend seeded as `stage_before`, so
                // finder+verifier share one cap. The cap is the
                // tighter of tier+finder (the verifier alone
                // bounded by the tier wall, exactly as before
                // this wiring) and the review ceiling; a zero
                // wall on either side defers to the other, and
                // both zero stays uncapped (the pre-D6 meaning).
                token_cap: match (lane_wall_weighted, review_token_ceiling_weighted) {
                    (0, 0) => 0,
                    (0, review) => review,
                    (tier, 0) => tier.saturating_add(finder_only_tokens),
                    (tier, review) => tier.saturating_add(finder_only_tokens).min(review),
                },
                stage_before: finder_only_tokens,
                leg_weights,
            },
        )
        .await?;
        verifier_ms = Some(u64::try_from(verifier_start.elapsed().as_millis()).unwrap_or(u64::MAX));
        verified
    };
    debug_assert_eq!(
        verified_subset.len(),
        verifiable_reps.len(),
        "verifier rows align with verifiable clusters"
    );
    let mut verified_all: Vec<verifier::VerifiedCluster> = Vec::with_capacity(clusters.len());
    let mut subset_iter = verified_subset.into_iter();
    for pre in &pres {
        if *pre == PreGate::Verifiable {
            verified_all.push(subset_iter.next().expect("aligned verifier row"));
        } else {
            verified_all.push(no_verifier_row());
        }
    }

    // Gate + apply per cluster; drops omit the row. Gate
    // inputs join the finder capture by representative id
    // (the same join capture assembly performs).
    let mut decisions: Vec<GateDecision> = Vec::with_capacity(clusters.len());
    let mut findings: Vec<FindingV3> = Vec::new();
    for (cluster, (pre, verified)) in clusters.iter().zip(pres.iter().zip(verified_all.iter())) {
        let rep = &cluster.representative;
        let joined = outcome.captures.iter().find(|c| c.finding.id == rep.id);
        let finder_confidence = joined.map_or_else(
            || rep.finder_confidence.unwrap_or(rep.confidence),
            |c| c.finder_confidence,
        );
        let representative_resolved = joined
            .map(|c| c.evidence_resolved)
            .unwrap_or_else(|| !rep.evidence.is_empty());
        let input = GateInput {
            pre: *pre,
            effective_severity: rep.severity,
            finder_confidence,
            verifier: match pre {
                PreGate::Verifiable => Some(verified.half),
                _ => None,
            },
            evidence: GateEvidence {
                representative_resolved,
                union_n: rep.evidence.len(),
            },
            category: rep.category,
        };
        let mut decision = crate::review::gate::gate(&input, crate::review::gate::PRODUCTION_BANDS);
        if let Some(applied) =
            crate::review::gate::apply_decision(rep, verified.outcome.as_ref(), &decision)
        {
            findings.push(applied);
        }
        // Producer marking for the static path guard, after
        // `apply_decision` so findings bytes never depend on
        // it: only the capture-bound decision copy changes.
        // `proposed` resolves through the representative's
        // chain (joined capture stamp, then the finding's
        // own proposal, then effective), mirroring the
        // former capture-side heuristic verbatim.
        let proposed_severity = joined.map_or_else(
            || rep.proposed_severity.unwrap_or(rep.severity),
            |c| c.proposed_severity,
        );
        if static_path_guard_applies(&rep.source_finder, proposed_severity, rep.severity) {
            decision.reason = GateReason::StaticPathGuard;
        }
        decisions.push(decision);
    }
    debug_assert_eq!(
        verified_all.len(),
        clusters.len(),
        "verified rows align with clusters"
    );
    debug_assert_eq!(
        decisions.len(),
        clusters.len(),
        "decision rows align with clusters"
    );

    // Verdict derives from persisted rows only (after gate).
    let verdict = derive_verdict_v3(&findings);

    // Synth stage (2.3 slices 3–5): the F5/F6 pre-launch
    // short-circuits live here; the call and acceptance
    // hygiene live in `synth.rs`. L5 quantity (J1(b)): the
    // finder+verifier countable sum over the usage vecs
    // accumulated so far, via the one `countable_tokens`.
    let pre_synth_tokens: u64 = outcome
        .usage_responses
        .iter()
        .filter_map(|u| u.as_ref())
        .map(|u| {
            r#loop::weighted_countable_tokens(
                u,
                leg_weights.finder_read_milli,
                leg_weights.finder_write_milli,
            )
        })
        .fold(0u64, u64::saturating_add)
        .saturating_add(
            verified_all
                .iter()
                .flat_map(|v| v.usage.iter())
                .filter_map(|u| u.as_ref())
                .map(|u| {
                    r#loop::weighted_countable_tokens(
                        u,
                        leg_weights.verifier_read_milli,
                        leg_weights.verifier_write_milli,
                    )
                })
                .fold(0u64, u64::saturating_add),
        );
    // Pooled pre-synth cap: finder (≤ wall × N) plus verifier
    // (≤ wall) legitimately reach wall × (N+1) pooled; the
    // review ceiling bounds the total when tighter. A zero
    // wall defers to the ceiling; both zero never fires.
    let pooled_total_cap = match (lane_wall_weighted, review_token_ceiling_weighted) {
        (0, 0) => 0,
        (0, ceiling) => ceiling,
        (wall, 0) => wall.saturating_mul(lanes::LANES.len() as u64 + 1),
        (wall, ceiling) => wall
            .saturating_mul(lanes::LANES.len() as u64 + 1)
            .min(ceiling),
    };
    let token_ceiling_fired =
        pooled_total_cap > 0 && pre_synth_tokens >= pooled_total_cap && pre_synth_tokens > 0;
    // USD pre-synth launch check (CAD-119): finder + verifier
    // judged spend (each stage at its own model's standard
    // rates) against the pooled USD ceiling.
    let mut verifier_usd = usd::UsdAccumulator::with_leg_weights(
        leg_weights.verifier_read_milli,
        leg_weights.verifier_write_milli,
    );
    for verified in &verified_all {
        verifier_usd.accumulate(&verified.usage, verifier_rates);
    }
    let pre_synth_usd_micro = finder_usd.micro_usd.saturating_add(verifier_usd.micro_usd);
    let usd_ceiling_fired = usd_ceiling_micro
        .is_some_and(|ceiling| pre_synth_usd_micro >= ceiling && pre_synth_usd_micro > 0);
    let ceiling_fired = token_ceiling_fired || usd_ceiling_fired;
    let synth_deadline_expired = inputs
        .budgets
        .deadline
        .is_some_and(|d| std::time::Instant::now() >= d);
    // H0-ECHO synth stage wall: around the `run_synth` call
    // only (both `no_call` short-circuits leave it `None`).
    let mut synth_ms: Option<u64> = None;
    let synth_stage = if findings.is_empty() {
        synth::SynthStageResult::no_call(synth::SynthOutcome::FallbackF5)
    } else if synth_deadline_expired || ceiling_fired {
        synth::SynthStageResult::no_call(synth::SynthOutcome::FallbackF6)
    } else {
        let synth_start = std::time::Instant::now();
        let stage = match synth::run_synth_with_deadline(
            client,
            &inputs.model,
            &findings,
            inputs.secret.as_deref(),
            inputs.voice_cfg,
            inputs.cancel.clone(),
            inputs.budgets.deadline,
        )
        .await
        {
            Ok(result) => result,
            Err(CaduceusError::Cancelled) => return Err(CaduceusError::Cancelled),
            // Unreachable by `run_synth`'s contract (only
            // Cancelled propagates); degrade to the template
            // rather than aborting a gated run.
            Err(_) => synth::SynthStageResult::no_call(synth::SynthOutcome::FallbackF1),
        };
        synth_ms = Some(u64::try_from(synth_start.elapsed().as_millis()).unwrap_or(u64::MAX));
        stage
    };
    let ceiling_line = ceiling_fired.then(|| {
        if usd_ceiling_fired && !token_ceiling_fired {
            // USD is the sole binder: name it (and the judged
            // basis) instead of the token figures.
            return "USD ceiling reached at standard rates.".to_string();
        }
        "Token ceiling reached.".to_string()
    });

    // Usage stage-join: finder responses plus every verifier
    // response in cluster order, plus the synth response in
    // `all_stages` only (T12; `finder_only` sums never see it).
    let mut all_responses = outcome.usage_responses.clone();
    for verified in &verified_all {
        all_responses.extend(verified.usage.iter().cloned());
    }
    // Keyed on outcome, not attempts alone (L2): an F1 launch
    // errored in transport — no response exists to count
    // (WA-1's unit is a response). Blind completed responses
    // (usage None, attempts 1, outcome != F1) still count.
    // The Err-shaped refusal shares F1's no-response shape
    // (usage/model both None) and is excluded the same way;
    // a completed refusal response carries the response's
    // usage/model and still counts.
    let synth_no_response = synth_stage.outcome == synth::SynthOutcome::FallbackF1
        || (synth_stage.outcome == synth::SynthOutcome::FallbackRefused
            && synth_stage.usage.is_none()
            && synth_stage.model.is_none());
    if synth_stage.attempts > 0 && !synth_no_response {
        all_responses.push(synth_stage.usage.clone());
    }
    let (usage, counts) = synth::aggregate_usage_and_counts(&all_responses);

    // Verifier-model stamp: last completed response wins.
    let verifier_model = verified_all
        .iter()
        .rev()
        .find_map(|v| v.model_reported.clone());

    // Degraded join (R-G5): the finder note wins; else the
    // gate-stage note when the stage did not fully run. Both
    // flow through the same scrub composition; an
    // all-scrubbed-away note degrades to `None`, never `""`.
    let gate_stage_note = if !gate_entered {
        // Cause-split (B1): the note is persisted provenance
        // (meta/capture/sticky) — an L3 ceiling gate-off must
        // never read as a deadline expiry that did not happen.
        Some(if token_ceiling_pre_gate {
            "verifier gate incomplete: token_ceiling_pre_gate"
        } else if usd_ceiling_pre_gate {
            "verifier gate incomplete: usd_ceiling_pre_gate"
        } else {
            "verifier gate incomplete: pre_entry_deadline"
        })
    } else if verified_all.iter().zip(pres.iter()).any(|(v, pre)| {
        *pre == PreGate::Verifiable
            && v.half == VerifierHalf::Error(GateErrorClass::BudgetExhausted)
    }) {
        Some("verifier gate incomplete: budget_exhausted_mid_batch")
    } else {
        None
    };
    // USD missing-coverage accounting (CAD-119 rung 5): blind
    // responses judge $0 but must never silently defeat a set
    // ceiling — counted across stages and surfaced below.
    // Operator-declared $0 rates judge Computed and never count.
    let mut synth_usd = usd::UsdAccumulator::with_leg_weights(
        leg_weights.finder_read_milli,
        leg_weights.finder_write_milli,
    );
    if synth_stage.attempts > 0 && !synth_no_response {
        synth_usd.add(synth_stage.usage.as_ref(), finder_rates);
    }
    let usd_missing_responses = finder_usd
        .missing
        .saturating_add(verifier_usd.missing)
        .saturating_add(synth_usd.missing);
    let usd_coverage_note = (usd_ceiling_micro.is_some() && usd_missing_responses > 0).then(|| {
        "USD ceiling: some responses reported no usable usage (judged $0, missing coverage)"
            .to_string()
    });
    let degraded_reason = outcome
        .degraded
        .as_deref()
        .or(gate_stage_note)
        .map(|note| synth::scrub_blob_field(note, inputs.secret.as_deref()))
        .filter(|note| !note.is_empty());
    let degraded_reason = match (degraded_reason, &usd_coverage_note) {
        (Some(base), Some(note)) => {
            let note = synth::scrub_blob_field(note, inputs.secret.as_deref());
            if note.is_empty() {
                Some(base)
            } else {
                Some(format!("{base}; {note}"))
            }
        }
        (Some(base), None) => Some(base),
        (None, Some(note)) => {
            let note = synth::scrub_blob_field(note, inputs.secret.as_deref());
            (!note.is_empty()).then_some(note)
        }
        (None, None) => None,
    };
    let capture_degraded = degraded_reason.is_some();
    // The summary carries the same scrubbed note as the wire
    // `degraded_reason` (M1): the blob summary is a persisted
    // field under the D7-27 composition, never the raw note.
    let summary_degraded = degraded_reason.clone();

    // Billed-equivalent reporting figure (telemetry only):
    // each stage's responses converted at its own model's
    // catalogue ratios. Nothing here feeds a wall, pool, or
    // ceiling — the figure surfaces in the spend footer only.
    let mut billed_equiv_tokens: Option<u64> = None;
    let mut billed_equiv_incomplete_n: u32 = 0;
    let mut fold_billed =
        |responses: &[Option<TokenUsage>], rates: Option<&crate::infra::config::UsdRates>| {
            for response in responses {
                let (equiv, incomplete) = usd::billed_equivalent_tokens(response.as_ref(), rates);
                if let Some(equiv) = equiv {
                    billed_equiv_tokens =
                        Some(billed_equiv_tokens.unwrap_or(0).saturating_add(equiv));
                }
                if incomplete {
                    billed_equiv_incomplete_n = billed_equiv_incomplete_n.saturating_add(1);
                }
            }
        };
    fold_billed(&outcome.usage_responses, finder_rates);
    for verified in &verified_all {
        fold_billed(&verified.usage, verifier_rates);
    }
    if synth_stage.attempts > 0 && !synth_no_response {
        fold_billed(std::slice::from_ref(&synth_stage.usage), finder_rates);
    }
    // Slice B presentation figures (§1g): exact face counted
    // total, summed cache-read legs, and the leg-weighted
    // total actually charged — folded over the same stage
    // responses. Counted stays exact regardless of stage.
    let mut counted_face_tokens: u64 = 0;
    let mut weighted_charged_tokens: u64 = 0;
    let mut cached_read_tokens: u64 = 0;
    let mut cached_read_incomplete_n: u32 = 0;
    let mut fold_presentation =
        |responses: &[Option<TokenUsage>], read_milli: u32, write_milli: u32| {
            for response in responses.iter().flatten() {
                counted_face_tokens =
                    counted_face_tokens.saturating_add(r#loop::countable_tokens(response));
                weighted_charged_tokens = weighted_charged_tokens.saturating_add(
                    r#loop::weighted_countable_tokens(response, read_milli, write_milli),
                );
                cached_read_tokens =
                    cached_read_tokens.saturating_add(response.cache_read.unwrap_or(0));
                if response.cache_read.is_none() {
                    cached_read_incomplete_n = cached_read_incomplete_n.saturating_add(1);
                }
            }
        };
    fold_presentation(
        &outcome.usage_responses,
        leg_weights.finder_read_milli,
        leg_weights.finder_write_milli,
    );
    for verified in &verified_all {
        fold_presentation(
            &verified.usage,
            leg_weights.verifier_read_milli,
            leg_weights.verifier_write_milli,
        );
    }
    if synth_stage.attempts > 0 && !synth_no_response {
        fold_presentation(
            std::slice::from_ref(&synth_stage.usage),
            leg_weights.finder_read_milli,
            leg_weights.finder_write_milli,
        );
    }
    let counted_face_arg = if counts.calls_total > 0 {
        Some(counted_face_tokens)
    } else {
        None
    };
    let weighted_charged_arg = if counts.calls_total > 0 {
        Some(weighted_charged_tokens)
    } else {
        None
    };
    // Per-stage token/USD legs for the spend footer (#682):
    // the same response lists the pooled aggregates fold,
    // aggregated per stage by `synth::stage_legs`.
    let verifier_responses: Vec<Option<TokenUsage>> = verified_all
        .iter()
        .flat_map(|v| v.usage.iter().cloned())
        .collect();
    let synth_leg_response = if synth_stage.attempts > 0 && !synth_no_response {
        synth_stage.usage.as_ref()
    } else {
        None
    };
    let stage_legs = synth::stage_legs(
        &outcome.usage_responses,
        &verifier_responses,
        synth_leg_response,
        finder_usd.micro_usd,
        verifier_usd.micro_usd,
        synth_usd.micro_usd,
    );
    let meta = synth::build_meta(
        finder_model,
        verifier_model,
        synth_stage.model.clone(),
        gate_entered,
        usage,
        counts,
        degraded_reason,
        outcome.tool_calls,
        inputs.started_at,
        // Callers pass `None` to have the run stamped at
        // completion here — never sampled before the run (M6).
        inputs.finished_at.or_else(|| Some(chrono::Utc::now())),
        lane_failure_records,
        usd_ceiling_micro.unwrap_or(0),
        finder_usd
            .micro_usd
            .saturating_add(verifier_usd.micro_usd)
            .saturating_add(synth_usd.micro_usd),
        finder_usd
            .upstream_micro
            .saturating_add(verifier_usd.upstream_micro)
            .saturating_add(synth_usd.upstream_micro),
        finder_usd
            .computed_micro
            .saturating_add(verifier_usd.computed_micro)
            .saturating_add(synth_usd.computed_micro),
        finder_usd
            .estimated_micro
            .saturating_add(verifier_usd.estimated_micro)
            .saturating_add(synth_usd.estimated_micro),
        billed_equiv_tokens,
        billed_equiv_incomplete_n,
        counted_face_arg,
        weighted_charged_arg,
        cached_read_tokens,
        cached_read_incomplete_n,
        stage_legs,
    );

    // Drop histogram: finder drops merged with gate drops
    // (slice-0 reason strings, single source), kept sorted.
    let mut drop_histogram = outcome.drop_histogram();
    for decision in &decisions {
        if decision.action == GateAction::Drop {
            let reason = decision.reason.as_str().to_string();
            match drop_histogram.iter_mut().find(|(r, _)| *r == reason) {
                Some((_, n)) => *n += 1,
                None => drop_histogram.push((reason, 1)),
            }
        }
    }
    drop_histogram.sort_by(|a, b| a.0.cmp(&b.0));

    // Summary assembly (2.3 slice 4): accepted synth text
    // ships with the daemon footer plus the full template
    // provenance (B2); every fallback publishes the template
    // byte-identically (plus the ceiling provenance line when
    // a launch check fired). Coverage (CAD-94) is assembled
    // here, where the ceiling launch-point facts live, so its
    // partial reason agrees with the #619 ceiling labelling.
    let coverage = synth::CoverageReport::new(
        prep,
        &examined_paths,
        &lane_stops,
        ceiling_pre_gate || ceiling_fired,
        ok_count,
        lane_unavailable,
        synth::priority_set_size(prep.changed_files.len(), inputs.budgets.max_calls),
    );
    let summary = match &synth_stage.accepted_text {
        Some(text) => synth::build_accepted_summary(
            text,
            prep,
            &findings,
            summary_degraded.as_deref(),
            is_provisional(&meta, &findings),
            &drop_histogram,
            deduped.truncated.count,
            &coverage,
        ),
        None => {
            let template = synth::build_summary(
                prep,
                &findings,
                &drop_histogram,
                summary_degraded.as_deref(),
                is_provisional(&meta, &findings),
                deduped.truncated.count,
                &coverage,
            );
            match &ceiling_line {
                Some(line) => {
                    let appended = if template.ends_with('\n') {
                        format!("{template}{line}")
                    } else {
                        format!("{template}\n{line}")
                    };
                    // Re-truncate after appending (L3): the
                    // template alone can sit at the 64 KiB cap,
                    // and an over-cap summary fails v3 validation.
                    synth::truncate_bytes(&appended, crate::review::MAX_REVIEW_SUMMARY_BYTES)
                }
                _ => template,
            }
        }
    };
    let result = ReviewResultV3 {
        schema_version: REVIEW_SCHEMA_VERSION_V3,
        status: ExecutionStatus::Success,
        review: Some(ReviewV3 {
            verdict,
            summary,
            findings,
        }),
        meta,
    };

    // T5c remainder (#737): the synth usage list mirrors the
    // retained completed-call row (a `None` placeholder when
    // no launched send produced a usable usage row — all
    // failed before a response, or the response carried no
    // usage); empty when synth never launched. The meta
    // pooling above is unchanged.
    let synth_usage_responses = if synth_stage.attempts == 0 {
        Vec::new()
    } else {
        vec![synth_stage.usage.clone()]
    };
    let capture = capture::assemble_capture(capture::CaptureAssembly {
        run_id: ulid::Ulid::generate().to_string(),
        meta_stamp: &result.meta,
        degraded: capture_degraded,
        degraded_reason: summary_degraded,
        finder_outcome: &outcome,
        clusters,
        verified: &verified_all,
        decisions: &decisions,
        truncated: &deduped.truncated,
        suspect_decode_failures: outcome.suspect_decode_failures,
        secret: inputs.secret.as_deref(),
        lane_usage: &lane_usage,
        lane_failures: &result.meta.lane_failures,
        lane_skips: &lane_skips,
        lane_loop_stats: &lane_loop_stats,
        review_token_ceiling,
        bucket_token_wall: inputs.budgets.max_tokens,
        synth_outcome: Some(synth_stage.outcome.as_str().to_string()),
        synth_attempts: synth_stage.attempts,
        ceiling_pre_gate,
        review_usd_ceiling_micro: usd_ceiling_micro.unwrap_or(0),
        pooled_judged_micro_usd: finder_usd
            .micro_usd
            .saturating_add(verifier_usd.micro_usd)
            .saturating_add(synth_usd.micro_usd),
        prep_facts: capture::CapturePrepFacts {
            changed_files: (prep.changed_files.len() + prep.skipped_files.len()) as u32,
            reviewable_files: prep.changed_files.len() as u32,
            total_churn: prep.reviewable_churn() as u32,
            priority_set_size: coverage.priority_set as u32,
            sampled: coverage.sampled,
        },
        leg_weight_stage: r#loop::LEG_WEIGHT_STAGE.stamp().to_string(),
        leg_weight_stamp: capture::leg_weight_stamp(finder_rates, verifier_rates),
        synth_usage_responses,
        // T5 echoes (#737): resolved preset + prep target trio,
        // recorded verbatim (visibility only). The T5b diff-size
        // echoes ride the v12 prep facts above (same prep values
        // under their shorter names — deduped on rebase to v13).
        budget_preset: crate::infra::config::review_budget_preset(inputs.voice_cfg)
            .as_str()
            .to_string(),
        pull_request: prep.target.pull_request,
        head_sha: prep.target.head_sha.clone(),
        merge_base_sha: prep.target.merge_base.clone(),
        prep_timings: inputs.prep_timings,
        verifier_ms,
        synth_ms,
        route_class: crate::llm::client::route_class(inputs.voice_cfg.llm.base_url.as_deref()),
    });

    validate_review_result_v3(&result).map_err(|e| {
        crate::infra::error::CaduceusError::Other(format!(
            "engine produced an invalid v3 result: {e}"
        ))
    })?;
    Ok((result, capture))
}
