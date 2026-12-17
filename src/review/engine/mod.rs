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
pub mod tools;
pub mod verifier;

use prep::PrepBundle;
use tools::RepoTools;

use crate::infra::config::Config;
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::llm::client::ChatClient;
use crate::review::gate::{
    GateAction, GateDecision, GateErrorClass, GateEvidence, GateInput, PreGate, VerifierHalf,
};
use crate::review::{
    derive_verdict_v3, is_provisional, validate_review_result_v3, ExecutionStatus, FindingV3,
    ReviewResultV3, ReviewV3, Verification, REVIEW_SCHEMA_VERSION_V3,
};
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
    }
}

/// Internal per-lane result of the fan-out (step-1 shapes:
/// failure isolation and usage carry-out land with the lane
/// outcome plumbing slice; here a failure keeps today's
/// propagation semantics).
enum LaneOutcome {
    Ok(finder::FinderOutcome),
    Failed(CaduceusError),
    Skipped(lanes::LaneSkip),
}

async fn wait_cancelled(token: &Option<CancellationToken>) {
    match token {
        Some(token) => token.cancelled().await,
        None => std::future::pending::<()>().await,
    }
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
    let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(lanes::LANES.len()));
    let lane_futures: Vec<_> = lanes::LANES
        .iter()
        .map(|lane| {
            let semaphore = std::sync::Arc::clone(&semaphore);
            async move {
                if inputs
                    .cancel
                    .as_ref()
                    .is_some_and(|token| token.is_cancelled())
                {
                    return LaneOutcome::Failed(CaduceusError::Cancelled);
                }
                // Cancellable permit acquire BEFORE any finder
                // work: a lane cancelled while queued never sends.
                let permit = tokio::select! {
                    permitted = semaphore.acquire_owned() => match permitted {
                        Ok(permit) => permit,
                        Err(_) => {
                            return LaneOutcome::Failed(CaduceusError::Other(
                                "lane semaphore closed".to_string(),
                            ));
                        }
                    },
                    _ = wait_cancelled(&inputs.cancel) => {
                        return LaneOutcome::Failed(CaduceusError::Cancelled);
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
                    return LaneOutcome::Skipped(lanes::LaneSkip::Deadline);
                }
                let _permit = permit;
                let finder_inputs = finder::FinderInputs {
                    voice_cfg: inputs.voice_cfg,
                    secret: inputs.secret.clone(),
                    cancel: inputs.cancel.clone(),
                    instruction: inputs.instruction.clone(),
                    deadline: inputs.budgets.deadline,
                };
                let result = if inputs.use_tools {
                    r#loop::run_finder_loop(
                        client,
                        &inputs.model,
                        prep,
                        tools,
                        &finder_inputs,
                        inputs.budgets,
                        lane,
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
                    Ok(outcome) => LaneOutcome::Ok(outcome),
                    Err(err) => LaneOutcome::Failed(err),
                }
            }
        })
        .collect();
    let lane_outcomes = futures_util::future::join_all(lane_futures).await;

    // Reap (lane-definition order): Cancelled is never
    // isolated — after every lane future has been reaped the
    // run aborts with it and nothing publishes. Any other
    // failure keeps today's propagation (first failure in
    // lane order). All-skipped never publishes an empty pass.
    let mut ok_outcomes: Vec<finder::FinderOutcome> = Vec::new();
    let mut first_failure: Option<CaduceusError> = None;
    let mut saw_cancelled = false;
    let mut skipped_notes: Vec<String> = Vec::new();
    for (lane, outcome) in lanes::LANES.iter().zip(lane_outcomes) {
        match outcome {
            LaneOutcome::Ok(outcome) => ok_outcomes.push(outcome),
            LaneOutcome::Failed(CaduceusError::Cancelled) => saw_cancelled = true,
            LaneOutcome::Failed(err) => {
                if first_failure.is_none() {
                    first_failure = Some(err);
                }
            }
            LaneOutcome::Skipped(skip) => {
                skipped_notes.push(format!("lane {} skipped ({})", lane.id, skip.as_str()));
            }
        }
    }
    if saw_cancelled {
        return Err(CaduceusError::Cancelled);
    }
    if let Some(err) = first_failure {
        return Err(err);
    }
    if ok_outcomes.is_empty() {
        // No lane ran (every lane skipped pre-launch): preserve
        // the pre-2.2 degrade contract — an empty pass with the
        // shipped incomplete-review note, never a hang. The
        // WA-3 no-publish Err for this shape is a later slice
        // (test-spec P13).
        ok_outcomes.push(finder::FinderOutcome {
            captures: Vec::new(),
            drops: Vec::new(),
            usage_responses: Vec::new(),
            model_used: inputs.model.clone(),
            tool_calls: 0,
            degraded: Some("incomplete review: wall-clock deadline reached".to_string()),
            suspect_decode_failures: 0,
        });
    }

    // Merge Ok lanes in lane-definition order into the single
    // outcome the downstream stages consume.
    let model_used = ok_outcomes
        .first()
        .map(|o| o.model_used.clone())
        .unwrap_or_default();
    let mut degraded_notes: Vec<String> = ok_outcomes
        .iter()
        .filter_map(|o| o.degraded.clone())
        .collect();
    degraded_notes.extend(skipped_notes);
    let mut merged = finder::FinderOutcome {
        captures: Vec::new(),
        drops: Vec::new(),
        usage_responses: Vec::new(),
        model_used,
        tool_calls: 0,
        degraded: None,
        suspect_decode_failures: 0,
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
    if !degraded_notes.is_empty() {
        merged.degraded = Some(degraded_notes.join("; "));
    }
    let outcome = merged;

    let static_report = static_analysis::run_static(prep);
    let mut merged = outcome.findings();
    merged.extend(static_report.findings);
    let deduped = dedupe::dedupe_findings(merged);
    let clusters = &deduped.clusters;

    // Stage entry (DV-6), single site immediately after
    // dedupe: entered iff the run deadline has not expired.
    let gate_entered = !inputs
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
            } else if !gate_entered {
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
    let verified_subset = if verifiable_reps.is_empty() {
        Vec::new()
    } else {
        verifier::verify_clusters(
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
            },
        )
        .await?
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
        let decision = crate::review::gate::gate(&input, crate::review::gate::PRODUCTION_BANDS);
        if let Some(applied) =
            crate::review::gate::apply_decision(rep, verified.outcome.as_ref(), &decision)
        {
            findings.push(applied);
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

    // Usage stage-join: finder responses plus every verifier
    // response in cluster order (unit = `complete()` responses).
    let mut all_responses = outcome.usage_responses.clone();
    for verified in &verified_all {
        all_responses.extend(verified.usage.iter().cloned());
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
        Some("verifier gate incomplete: pre_entry_deadline")
    } else if verified_all.iter().zip(pres.iter()).any(|(v, pre)| {
        *pre == PreGate::Verifiable
            && v.half == VerifierHalf::Error(GateErrorClass::BudgetExhausted)
    }) {
        Some("verifier gate incomplete: budget_exhausted_mid_batch")
    } else {
        None
    };
    let degraded_reason = outcome
        .degraded
        .as_deref()
        .or(gate_stage_note)
        .map(|note| synth::scrub_blob_field(note, inputs.secret.as_deref()))
        .filter(|note| !note.is_empty());
    let capture_degraded = degraded_reason.is_some();
    // The summary carries the same scrubbed note as the wire
    // `degraded_reason` (M1): the blob summary is a persisted
    // field under the D7-27 composition, never the raw note.
    let summary_degraded = degraded_reason.clone();

    let meta = synth::build_meta(
        Some(outcome.model_used.clone()),
        verifier_model,
        gate_entered,
        usage,
        counts,
        degraded_reason,
        outcome.tool_calls,
        inputs.started_at,
        // Callers pass `None` to have the run stamped at
        // completion here — never sampled before the run (M6).
        inputs.finished_at.or_else(|| Some(chrono::Utc::now())),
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

    let summary = synth::build_summary(
        prep,
        &findings,
        &drop_histogram,
        summary_degraded.as_deref(),
        is_provisional(&meta, &findings),
        deduped.truncated.count,
    );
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

    let capture = capture::assemble_capture(capture::CaptureAssembly {
        run_id: ulid::Ulid::generate().to_string(),
        meta_stamp: &result.meta,
        degraded: capture_degraded,
        finder_outcome: &outcome,
        clusters,
        verified: &verified_all,
        decisions: &decisions,
        truncated: &deduped.truncated,
        suspect_decode_failures: outcome.suspect_decode_failures,
        secret: inputs.secret.as_deref(),
    });

    validate_review_result_v3(&result).map_err(|e| {
        crate::infra::error::CaduceusError::Other(format!(
            "engine produced an invalid v3 result: {e}"
        ))
    })?;
    Ok((result, capture))
}
