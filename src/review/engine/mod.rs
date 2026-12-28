//! In-daemon review engine over a daemon-built prep bundle:
//! prep + static lane feed one LLM finder over mirror tools, findings dedupe, then the
//! blinded verifier and banded gate run at the deadline
//! stage-entry check. Verdicts derive from persisted rows only.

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
    derive_verdict, is_provisional, validate_review_result, ExecutionStatus, Finding, Review,
    ReviewResult, TokenUsage, Verification, REVIEW_SCHEMA_VERSION,
};
use futures_util::FutureExt;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub struct EngineInputs<'a> {
    pub voice_cfg: &'a Config,
    /// LLM key for egress redaction; never rendered by `Debug`.
    pub secret: Option<String>,
    pub instruction: Option<String>,
    pub model: String,
    pub verifier_model: String,
    pub cancel: Option<CancellationToken>,
    pub use_tools: bool,
    pub budgets: r#loop::LoopBudgets,
    /// Coverage-nudge prototype switch (lab-soak posture):
    /// when true, the finder loop fires a one-shot
    /// changed-coverage inventory nudge once at least 75% of
    /// the round budget has run, with under half of changed
    /// files examined. Lab prototype only — production
    /// construction always passes `false`, and firing is not
    /// capture-recorded until the landing rides its
    /// schema bump.
    pub coverage_nudge_prototype: bool,
    pub started_at: Option<chrono::DateTime<chrono::Utc>>,
    pub finished_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Prep timings sidecar from the caller's `build_prep_timed`
    /// call. `None` = unmeasured (capture carries no prep echoes).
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

/// Join a deduped cluster representative back to its originating
/// `CandidateCapture`. Matches exact representative fields first
/// (so same-fingerprint collisions across lanes or within one lane
/// never substitute another capture's confidence or severity),
/// then falls back to `(id, source_finder)` only.
pub(crate) fn join_representative_capture<'a>(
    captures: &'a [finder::CandidateCapture],
    rep: &Finding,
) -> Option<&'a finder::CandidateCapture> {
    captures
        .iter()
        .find(|c| {
            c.finding.id == rep.id
                && c.finding.source_finder == rep.source_finder
                && c.finding.confidence == rep.confidence
                && c.finding.severity == rep.severity
                && c.finding.title == rep.title
        })
        .or_else(|| {
            captures
                .iter()
                .find(|c| c.finding.id == rep.id && c.finding.source_finder == rep.source_finder)
        })
}

/// Placeholder verifier row for clusters the verifier never ran
/// on: capture reads no verifier half and no error, attempts/sends 0.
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

/// Internal per-lane result: the lane travels with its result so
/// the reap never re-pairs positionally. Deliberately distinct
/// from the wire record (`LaneFailureRecord`).
pub(crate) struct LaneOutcome {
    pub lane: &'static lanes::LaneDef,
    pub result: LaneResult,
}

pub(crate) enum LaneResult {
    Ok(finder::FinderOutcome),
    Failed(LaneFailure),
    Skipped(lanes::LaneSkip),
}

/// One lane's failure with the usage it accrued before failing,
/// carried into run totals. Salvage (`captures`/`drops`) rides
/// flagged lane-unavailable: GateOff/provisional, never
/// verifier-confirmed (tool-loop error paths only; the single-shot
/// path carries none). The reap maps this onto the wire record.
pub struct LaneFailure {
    pub error: CaduceusError,
    pub usage_responses: Vec<Option<crate::review::TokenUsage>>,
    pub tool_calls: u32,
    pub captures: Vec<finder::CandidateCapture>,
    pub drops: Vec<finder::CapturedDrop>,
    pub suspect_decode_failures: u32,
}

/// Counts-only rendering: error text and captures can embed
/// model-supplied content that never belongs in logs via `Debug`.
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

    /// Catch-unwind conversion: the panic payload is classified
    /// and discarded unread (payloads can embed request fragments).
    /// A panicking lane salvages nothing; its carry is empty.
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

async fn wait_cancelled(token: &Option<CancellationToken>) {
    match token {
        Some(token) => token.cancelled().await,
        None => std::future::pending::<()>().await,
    }
}

/// Verifier minimum reserve, defined in `loop` beside its pool
/// and re-exported here (both paths kept working).
pub use r#loop::VERIFIER_MINIMUM_TOKENS;

/// Lane token wall after the review-ceiling clamp: zero ceiling
/// leaves the wall; zero wall takes the ceiling; else the tighter.
/// Single definition shared by lane budgets and the pool's wall.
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

/// Collapse identical per-lane notes to first occurrence, with a
/// `(n lanes)` suffix for repeats (`head (2 lanes); consequence
/// tail`). First-seen order preserved, so distinct reasons keep order.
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

/// Run the engine over a prep bundle: LLM finder + static lane
/// merged through dedupe, then verifier/gate. Returns the v3
/// document plus the capture assembled from pre-gate inputs (never
/// blob-derived); terminal verifier errors abort before assembly.
pub async fn run_engine<C: ChatClient>(
    client: &C,
    prep: &PrepBundle,
    tools: &RepoTools,
    inputs: &EngineInputs<'_>,
) -> CaduceusResult<(ReviewResult, capture::CaptureRecord)> {
    // Parallel lane fan-out: one finder future per lane over the
    // same prep, collected in lane-definition order. The fresh
    // per-run semaphore is non-binding at 3 lanes/3 permits; lanes
    // must never acquire the scheduler pool (self-deadlock at
    // worker_parallelism = 1); the host-wide bound stays the pool
    // permit the caller already holds. The review ceiling is
    // resolved once per run and consulted only at launch points.
    let review_token_ceiling = crate::infra::config::review_token_ceiling(inputs.voice_cfg);
    // USD ceiling judged at the same launch points, at standard
    // undiscounted rates. Lanes launch with ~0 spent, so the lane
    // conversion uses the conservative max-rate fallback; later
    // launch points convert at the accumulated mix.
    let usd_ceiling_micro = crate::infra::config::review_usd_ceiling_micro(inputs.voice_cfg);
    let review_usd_pricing_lookup = crate::infra::config::usd_pricing_lookup(inputs.voice_cfg);
    let usd_rates = crate::infra::config::review_usd_rates(inputs.voice_cfg);
    let finder_rates = usd_rates.and_then(|rates| rates.get(inputs.model.as_str()));
    let verifier_rates = usd_rates.and_then(|rates| rates.get(inputs.verifier_model.as_str()));
    // Leg weights resolved once per run; ceiling, verifier carve,
    // USD lane cap, and lane wall all convert at the same resolved
    // factor, so units never mix. (Identity at reporting stage.)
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
    // Shared finder pool, sized once per run from the same ceiling
    // and effective lane wall the lanes launch against. `None`
    // when the cap is 0: the pool then never nudges. Floors size
    // from the effective wall, never the raw bucket wall (a raw-wall
    // floor could exceed a lane's own borrowable share).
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
    let pool: Option<std::sync::Arc<r#loop::FinderPool>> =
        (pool_cap > 0 || usd_ceiling_micro.is_some()).then(|| {
            std::sync::Arc::new(
                r#loop::FinderPool::new(pool_cap, effective_wall, lanes::LANES.len())
                    .with_usd_ceiling(usd_ceiling_micro),
            )
        });
    let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(lanes::LANES.len()));
    // One run-owned tool executor + execution semaphore per run,
    // from a single tools clone; lanes draw execution permits per
    // launch. Width is the TOOL_BATCH_WIDTH placeholder for now.
    let tool_executor = std::sync::Arc::new(tool_exec::RepoToolExecutor {
        tools: tools.clone(),
    });
    let tool_batch_sema =
        std::sync::Arc::new(tokio::sync::Semaphore::new(tool_exec::TOOL_BATCH_WIDTH));
    let tool_batching = crate::infra::config::tool_batching(inputs.voice_cfg);
    let coverage_token_nudge = crate::infra::config::coverage_token_nudge(inputs.voice_cfg);
    let saturation_clean_exit_guard =
        crate::infra::config::saturation_clean_exit_guard(inputs.voice_cfg);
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
                // Catch-unwind: a panicking lane becomes a class-only
                // `LaneFailure`; the payload is discarded unread.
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
                    // Cancellable acquire before any finder work.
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
                    // Pre-launch deadline check after acquire, on the shared
                    // absolute Instant (copied verbatim): expired => skipped.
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
                    // This lane now holds its pool floor via the RAII guard
                    // (after the deadline skip, so skipped lanes never register).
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
                    // Lane wall capped at the review ceiling (spend ~0 at
                    // concurrent launch); a zero (unlimited) tier wall takes
                    // the ceiling as its wall.
                    let mut lane_budgets = inputs.budgets;
                    // Resolved once per run; lane copies carry it verbatim.
                    lane_budgets.tool_batching = tool_batching;
                    // OR semantics (unlike tool_batching's
                    // host assignment above): the worker path
                    // rebuilds budgets from the envelope under
                    // a test-defaults voice config, so a plain
                    // assignment would clobber the envelope's
                    // host-resolved posture; OR keeps lab and
                    // envelope opt-ins while host config still
                    // decides on the trusted-host path (tiered
                    // budgets arrive false).
                    lane_budgets.coverage_token_nudge |= coverage_token_nudge;
                    lane_budgets.saturation_clean_exit_guard |= saturation_clean_exit_guard;
                    lane_budgets.max_tokens =
                        clamped_lane_wall(review_token_ceiling_weighted, lane_wall_weighted);
                    // USD lane cap in parallel: full ceiling converted at the
                    // finder model's standard rates (spent ~0 here).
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
                            inputs.coverage_nudge_prototype,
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

    // Reap in lane-definition order (each outcome carries its lane,
    // never completion order): first Cancelled aborts after the
    // full reap; other failures isolate, contributing carried
    // usage/tool calls at the single merge site below. Skips
    // collect, never failures; degraded-Ok stays in the Ok set.
    // Zero-Ok publish shapes fall through below, not the reap's.
    let mut ok_outcomes: Vec<finder::FinderOutcome> = Vec::new();
    let mut failures: Vec<(&'static lanes::LaneDef, LaneFailure)> = Vec::new();
    let mut skips: Vec<(&'static lanes::LaneDef, lanes::LaneSkip)> = Vec::new();
    let mut saw_cancelled = false;
    let mut ok_count = 0usize;
    let mut ok_notes: Vec<String> = Vec::new();
    let mut lane_usage: Vec<capture::CaptureLaneUsage> = Vec::new();
    let mut lane_skips: Vec<capture::CaptureLaneSkip> = Vec::new();
    let mut lane_loop_stats: Vec<capture::CaptureLaneLoopStats> = Vec::new();
    // Coverage inputs at the same reap site: union of tap-read
    // paths over Ok lanes plus each launched lane's stop label.
    let mut examined_paths: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut lane_stops: Vec<(String, &'static str)> = Vec::new();
    // Priority set (same cap coverage judges against) for examined counts.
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
    // Wire records from the single mapping fn.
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
    // Zero Ok lanes publish an honest partial (degraded aggregate
    // names each failure/skip; salvage rides GateOff) instead of
    // refusing. Static-only publish is the same fall-through.

    // Merge Ok lanes in lane-definition order. Failed lanes'
    // usage/tool calls/salvage join here only — the single
    // addition point for failed-carried totals (Ok usage vectors
    // first, then failed lanes' in lane order; no placeholders).
    let model_used = finder_model.clone().unwrap_or_default();
    let mut merged = finder::FinderOutcome {
        captures: Vec::new(),
        drops: Vec::new(),
        usage_responses: Vec::new(),
        model_used,
        tool_calls: 0,
        degraded: None,
        suspect_decode_failures: 0,
        // Synthetic merge; per-lane stats ride the reap rows.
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
    // Salvage-carrying failed lanes' findings classify GateOff
    // below: the producing lane is unavailable, so claims stay provisional.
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
    // Degraded aggregate: lane-ordered failure/skip clauses, deduped
    // Ok-notes tail, and the `findings from N of M lanes` trailer,
    // composed before the single downstream scrub.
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

    // Stage entry, single site after dedupe: entered iff the deadline
    // has not expired and pooled finder spend is below the pooled
    // pre-gate cap. Past it, findings publish GateOff/provisional.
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
    // Pooled cap `min(ceiling - V, wall x N)` against the pooled
    // finder sum (never a single lane's wall); V is the verifier
    // reserve. Zero ceiling defers to pooled wall; both zero uncapped.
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
    // `None` = uncapped; `Some(0)` = ceiling already consumed by the
    // reserve. Zero finder spend always enters (fail-open).
    let token_ceiling_pre_gate =
        pooled_finder_cap.is_some_and(|cap| finder_only_tokens > 0 && finder_only_tokens >= cap);
    // USD pre-gate: same finder responses at standard rates against
    // the USD ceiling; either ceiling keeps the gate off.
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
                // GateOff arm doubles as the salvage stamp: a failed
                // lane's representative publishes provisional here too.
                PreGate::GateOff
            } else {
                PreGate::Verifiable
            }
        })
        .collect();

    // Verifier runs only over verifiable clusters, mapped back by
    // cluster index. A terminal error propagates before assembly.
    let verifiable_reps: Vec<Finding> = clusters
        .iter()
        .zip(pres.iter())
        .filter(|(_, pre)| **pre == PreGate::Verifiable)
        .map(|(cluster, _)| cluster.representative.clone())
        .collect();
    // Verifier wall around the whole `verify_clusters` call, taken
    // only when the stage is entered.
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
                // Verifier cap shares the run ceiling with finder spend
                // seeded as `stage_before`; it is the tighter of tier+finder
                // and the review ceiling (zero on a side defers to the other;
                // both zero stays uncapped).
                token_cap: match (lane_wall_weighted, review_token_ceiling_weighted) {
                    (0, 0) => 0,
                    (0, review) => review,
                    (tier, 0) => tier.saturating_add(finder_only_tokens),
                    (tier, review) => tier.saturating_add(finder_only_tokens).min(review),
                },
                stage_before: finder_only_tokens,
                leg_weights,
                usd_ceiling_micro,
                usd_spent_before_micro: finder_usd.micro_usd,
                verifier_rates: verifier_rates.cloned(),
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

    // Gate + apply per cluster; drops omit the row. Gate inputs join
    // the finder capture by representative identity.
    let mut decisions: Vec<GateDecision> = Vec::with_capacity(clusters.len());
    let mut findings: Vec<Finding> = Vec::new();
    for (cluster, (pre, verified)) in clusters.iter().zip(pres.iter().zip(verified_all.iter())) {
        let rep = &cluster.representative;
        let joined = join_representative_capture(&outcome.captures, rep);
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
        // Producer marking after `apply_decision`, so findings bytes
        // never depend on it: only the capture-bound copy changes.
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

    let verdict = derive_verdict(&findings);

    // Synth stage: F5/F6 pre-launch short-circuits live here; call and
    // acceptance hygiene live in `synth`. Pooled finder+verifier sum
    // is the pre-synth launch quantity.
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
    // Pooled pre-synth cap: finder plus verifier can reach
    // wall x (N+1); the review ceiling bounds the total when tighter.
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
    // USD pre-synth check: finder + verifier judged spend at each
    // stage model's standard rates against the pooled USD ceiling.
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
    // Synth wall around `run_synth` only; short-circuits leave it `None`.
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
            // Unreachable by `run_synth`'s contract; degrade to the
            // template rather than aborting a gated run.
            Err(_) => synth::SynthStageResult::no_call(synth::SynthOutcome::FallbackF1),
        };
        synth_ms = Some(u64::try_from(synth_start.elapsed().as_millis()).unwrap_or(u64::MAX));
        stage
    };
    let ceiling_line = ceiling_fired.then(|| {
        if usd_ceiling_fired && !token_ceiling_fired {
            // USD is the sole binder: name it and its basis.
            return "USD ceiling reached at standard rates.".to_string();
        }
        "Token ceiling reached.".to_string()
    });

    // Usage join: finder + verifier responses in cluster order, plus
    // synth response in `all_stages` only.
    let mut all_responses = outcome.usage_responses.clone();
    for verified in &verified_all {
        all_responses.extend(verified.usage.iter().cloned());
    }
    // Keyed on outcome: an F1 launch errored in transport (no response
    // to count), and the Err-shaped refusal shares that shape. Blind
    // completed responses still count.
    let synth_no_response = synth_stage.outcome == synth::SynthOutcome::FallbackF1
        || (synth_stage.outcome == synth::SynthOutcome::FallbackRefused
            && synth_stage.usage.is_none()
            && synth_stage.model.is_none());
    if synth_stage.attempts > 0 && !synth_no_response {
        all_responses.push(synth_stage.usage.clone());
    }
    let (usage, counts) = synth::aggregate_usage_and_counts(&all_responses);

    let verifier_model = verified_all
        .iter()
        .rev()
        .find_map(|v| v.model_reported.clone());

    // Degraded join: finder note wins, else the gate-stage note; an
    // all-scrubbed note degrades to `None`, never `""`.
    let gate_stage_note = if !gate_entered {
        // Cause-split: an L3 ceiling gate-off must never read as a
        // deadline expiry that did not happen.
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
    // Blind responses judge $0 but must never silently defeat a set
    // ceiling: counted across stages and surfaced below.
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
    // Rates-cause count across stages is always persisted; the
    // degraded note stamps only under a ceiling or lookup, so
    // default ceiling-less runs stay clean PASS.
    let usd_unavailable_n: u32 = finder_usd
        .unavailable_n
        .saturating_add(verifier_usd.unavailable_n)
        .saturating_add(synth_usd.unavailable_n);
    let usd_rates_note = ((usd_ceiling_micro.is_some() || review_usd_pricing_lookup)
        && usd_unavailable_n > 0)
        .then(|| {
            "USD pricing unavailable: some responses had usage but no resolvable \
         rate card (judged $0)"
                .to_string()
        });
    let usd_note = [usd_coverage_note, usd_rates_note]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    let usd_note = (!usd_note.is_empty()).then(|| usd_note.join("; "));
    let degraded_reason = outcome
        .degraded
        .as_deref()
        .or(gate_stage_note)
        .map(|note| synth::scrub_blob_field(note, inputs.secret.as_deref()))
        .filter(|note| !note.is_empty());
    let degraded_reason = match (degraded_reason, &usd_note) {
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
    // `degraded_reason`, never the raw note.
    let summary_degraded = degraded_reason.clone();

    // Billed-equivalent reporting figure (telemetry only; feeds no
    // wall, pool, or ceiling): per-stage catalogue-ratio conversions.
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
    // Presentation figures folded over the same stage responses:
    // exact face total, cache-read legs, leg-weighted total charged.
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
    // Per-stage token/USD legs for the footer, aggregated per stage
    // by `synth::stage_legs` over the same response lists.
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
        // Stamped at completion here when the caller passes `None`.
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
        usd_unavailable_n,
        billed_equiv_tokens,
        billed_equiv_incomplete_n,
        counted_face_arg,
        weighted_charged_arg,
        cached_read_tokens,
        cached_read_incomplete_n,
        stage_legs,
    );

    // Drop histogram: finder drops merged with dedupe absorptions and gate drops, sorted.
    let mut drop_histogram = outcome.drop_histogram();
    if deduped.absorbed_count > 0 {
        let count = u64::from(deduped.absorbed_count);
        match drop_histogram
            .iter_mut()
            .find(|(r, _)| r == "dedupe_absorbed")
        {
            Some((_, n)) => *n = n.saturating_add(count),
            None => drop_histogram.push(("dedupe_absorbed".to_string(), count)),
        }
    }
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

    // Summary assembly: accepted synth ships with the daemon footer
    // and provenance; every fallback publishes the template
    // byte-identically (plus the ceiling line when a check fired).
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
                    // Re-truncate after appending: the template alone can sit
                    // at the cap, and an over-cap summary fails validation.
                    synth::truncate_bytes(&appended, crate::review::MAX_REVIEW_SUMMARY_BYTES)
                }
                _ => template,
            }
        }
    };
    let result = ReviewResult {
        schema_version: REVIEW_SCHEMA_VERSION,
        status: ExecutionStatus::Success,
        review: Some(Review {
            verdict,
            summary,
            findings,
        }),
        meta,
    };

    // Synth usage list mirrors the retained completed-call row
    // (`None` placeholder when no launched send produced usable
    // usage); empty when synth never launched.
    let synth_usage_responses = if synth_stage.attempts == 0 {
        Vec::new()
    } else {
        vec![synth_stage.usage.clone()]
    };
    let budget_preset = crate::infra::config::review_budget_preset(inputs.voice_cfg)
        .as_str()
        .to_string();
    let engine_wire = match inputs
        .voice_cfg
        .review()
        .map(|ar| ar.engine)
        .unwrap_or_default()
    {
        crate::infra::config::ReviewEngine::InProcess => "in_process",
        crate::infra::config::ReviewEngine::Oci => "oci",
    };
    let config_posture_sha256 = capture::compute_config_posture_sha256(&capture::ConfigPosture {
        budget_preset: &budget_preset,
        coverage_token_nudge: inputs.budgets.coverage_token_nudge || coverage_token_nudge,
        engine: engine_wire,
        finder_model: &inputs.model,
        gate_signal: capture::GATE_SIGNAL_CONFIDENCE_BANDS,
        max_changed_files: crate::infra::config::review_max_changed_files(inputs.voice_cfg),
        min_display_confidence: inputs
            .voice_cfg
            .review()
            .and_then(|ar| ar.min_display_confidence),
        saturation_clean_exit_guard: inputs.budgets.saturation_clean_exit_guard
            || saturation_clean_exit_guard,
        token_ceiling: review_token_ceiling,
        tool_batching,
        usd_ceiling_micro,
        verifier_model: &inputs.verifier_model,
    });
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
        usd_unavailable_n,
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
        // Resolved preset + prep target trio, recorded verbatim
        // (visibility only).
        budget_preset,
        pull_request: prep.target.pull_request,
        head_sha: prep.target.head_sha.clone(),
        merge_base_sha: prep.target.merge_base.clone(),
        prep_timings: inputs.prep_timings,
        verifier_ms,
        synth_ms,
        route_class: crate::llm::client::route_class(inputs.voice_cfg.llm.base_url.as_deref()),
        repository: prep.target.repository.full_name(),
        config_posture_sha256,
        gate_signal: Some(capture::GATE_SIGNAL_CONFIDENCE_BANDS.to_string()),
    });

    validate_review_result(&result).map_err(|e| {
        crate::infra::error::CaduceusError::Other(format!(
            "engine produced an invalid v3 result: {e}"
        ))
    })?;
    Ok((result, capture))
}
