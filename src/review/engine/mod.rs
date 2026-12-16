//! Phase 1 in-daemon static review engine (spec
//! `docs/architecture/caduceus-3.md` Phase 1).
//!
//! The engine runs finder-only over a daemon-built prep bundle:
//! prep (this module's `prep`) + the deterministic static lane
//! (`static_analysis`) feed one LLM finder (`finder`, with the
//! budgeted tool loop in `loop` over `tools`), evidence resolves
//! against the mirror (`RepoTools`), findings dedupe (`dedupe`),
//! and the result is a `ReviewResultV2` the finalizer publishes
//! through the v2 sticky renderer. No verifier, gate, or synthesis
//! model runs in Phase 1 — verdicts are daemon-derived and the
//! summary is a template.

pub mod dedupe;
pub mod finder;
pub mod r#loop;
pub mod prep;
pub mod static_analysis;
pub mod synth;
pub mod tools;

use prep::PrepBundle;
use tools::RepoTools;

use crate::infra::config::Config;
use crate::infra::error::CaduceusResult;
use crate::llm::client::ChatClient;
use crate::review::{
    derive_verdict, validate_review_result_v2, ExecutionStatus, ReviewResultV2, ReviewV2,
    REVIEW_SCHEMA_VERSION_V2,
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
            .field("use_tools", &self.use_tools)
            .field("started_at", &self.started_at)
            .field("finished_at", &self.finished_at)
            .finish_non_exhaustive()
    }
}

/// Run the Phase 1 finder slice over a prep bundle: LLM finder
/// (single call in 1.4; tool loop in 1.5) + static lane, merged
/// through dedupe, verdict derived daemon-side, summary from
/// the template. The returned document validates against the
/// v2 contract or the run is an execution failure.
pub async fn run_engine<C: ChatClient>(
    client: &C,
    prep: &PrepBundle,
    tools: &RepoTools,
    inputs: &EngineInputs<'_>,
) -> CaduceusResult<ReviewResultV2> {
    let finder_inputs = finder::FinderInputs {
        voice_cfg: inputs.voice_cfg,
        secret: inputs.secret.clone(),
        cancel: inputs.cancel.clone(),
        instruction: inputs.instruction.clone(),
        deadline: inputs.budgets.deadline,
    };
    let outcome = if inputs.use_tools {
        r#loop::run_finder_loop(
            client,
            &inputs.model,
            prep,
            tools,
            &finder_inputs,
            inputs.budgets,
        )
        .await?
    } else {
        finder::run_finder_single(client, &inputs.model, prep, tools, &finder_inputs).await?
    };

    let static_report = static_analysis::run_static(prep);
    let mut merged = outcome.findings();
    merged.extend(static_report.findings);
    let findings = dedupe::dedupe_findings(merged);
    let verdict = derive_verdict(&findings);
    let summary = synth::build_summary(
        prep,
        &findings,
        &outcome.drop_histogram(),
        outcome.degraded.as_deref(),
    );
    let meta = synth::build_meta(
        Some(outcome.model_used),
        synth::aggregate_usage(&outcome.usage_responses),
        outcome.tool_calls,
        inputs.started_at,
        // Callers pass `None` to have the run stamped at
        // completion here — never sampled before the run (M6).
        inputs.finished_at.or_else(|| Some(chrono::Utc::now())),
    );
    let result = ReviewResultV2 {
        schema_version: REVIEW_SCHEMA_VERSION_V2,
        status: ExecutionStatus::Success,
        review: Some(ReviewV2 {
            verdict,
            summary,
            findings,
        }),
        meta,
    };
    validate_review_result_v2(&result).map_err(|e| {
        crate::infra::error::CaduceusError::Other(format!(
            "engine produced an invalid v2 result: {e}"
        ))
    })?;
    Ok(result)
}
