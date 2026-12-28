//! Blinded verifier: a fresh-context model re-reads the cited code
//! and tries to disprove one deduped finding. The request is a
//! closed inventory (evidence snippets, re-read span, diff hunk,
//! claim JSON last) with no severity or finder confidence, and
//! every datum passes the shared scrub before truncation.

use serde::Serialize;
use std::time::Instant;

use tokio_util::sync::CancellationToken;

use super::finder::{
    complete_with_deadline, heading_safe_path, untrusted_block, MAX_REPAIR_NOTE_BYTES,
};
use super::prep::PrepBundle;
use super::r#loop::weighted_countable_tokens;
use super::synth::{scrub_blob_field_capped, truncate_bytes};
use super::tools::{RepoTools, SpanReadFailure, MAX_READ_LINES_COLLECTED};
use crate::github::client::voice::{check_voice_or_error, VoiceChannel};
use crate::infra::config::Config;
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::llm::client::ChatClient;
use crate::llm::types::{ChatMessage, ChatRequest, ChatResponse, ReasoningEffort, ResponseFormat};
use crate::review::gate::{GateErrorClass, VerifierHalf};
use crate::review::packs::CORE_PACK;
use crate::review::{
    category_wire_name, Finding, TokenUsage, VerifierOutcome, MAX_MODEL_NAME_BYTES,
};

pub const VERIFIER_CONTEXT_FENCE_BYTES: usize = 8 * 1024;
/// Total user-message budget; claim fence first, always appended whole.
pub const VERIFIER_USER_MESSAGE_BUDGET_BYTES: usize = 32 * 1024;
pub const VERIFIER_RATIONALE_BYTES: usize = 2048;

/// Trusted schema section after the pack; names no category
/// values — the claimed category stays in the claim fence.
const VERIFIER_SCHEMA_SECTION: &str = "\n\n## Output schema (trusted)\n\
Reply with exactly one JSON object and nothing else:\n\
{\"verdict\": \"confirmed\"|\"refuted\"|\"uncertain\", \"confidence\": 0-100, \
\"rationale\": string, \"category_agrees\": bool}\n\
`category_agrees` states whether the claimed category is correct.";

/// Per-cluster inputs; deliberately no instruction field.
#[derive(Clone)]
pub struct VerifierInputs<'a> {
    pub voice_cfg: &'a Config,
    pub secret: Option<String>,
    pub cancel: Option<CancellationToken>,
    /// Wall-clock deadline; checked before assembly and
    /// before every send, and raced against in-flight sends.
    pub deadline: Option<Instant>,
    /// Verifier-stage token ceiling: 0 disables the check; once
    /// stage accumulation reaches it, remaining clusters publish
    /// `BudgetExhausted` rows unsent.
    pub token_cap: u64,
    /// Countable tokens already spent by earlier clusters in this
    /// stage run; `verify_clusters` seeds/updates it per cluster,
    /// direct `verify_cluster` callers leave it 0.
    pub stage_before: u64,
    /// Leg weights for verifier-stage counting ratios.
    pub leg_weights: super::r#loop::LegWeights,
    /// Run-wide USD ceiling in micro-USD (`None` falls back to
    /// `voice_cfg`'s configured ceiling, if any). Once judged
    /// spend reaches it, remaining clusters publish unsent
    /// `BudgetExhausted` rows and repairs are suppressed.
    pub usd_ceiling_micro: Option<u64>,
    /// Judged micro-USD already spent before this stage/cluster
    /// (seeded from finder spend by `run_engine`, updated per
    /// cluster by `verify_clusters`).
    pub usd_spent_before_micro: u64,
    /// Pricing card for the verifier model (`None` falls back to
    /// `voice_cfg`'s resolved card for the verifier model).
    pub verifier_rates: Option<crate::infra::config::UsdRates>,
}

impl std::fmt::Debug for VerifierInputs<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VerifierInputs")
            .field("secret", &self.secret.as_ref().map(|_| "<redacted>"))
            .field("cancel", &self.cancel.is_some())
            .field("deadline", &self.deadline)
            .field("token_cap", &self.token_cap)
            .field("stage_before", &self.stage_before)
            .field("usd_ceiling_micro", &self.usd_ceiling_micro)
            .field("usd_spent_before_micro", &self.usd_spent_before_micro)
            .finish_non_exhaustive()
    }
}

/// Cited-span re-read outcome, computed once at assembly.
/// `NotAttempted` covers paths that never ran the read; a
/// post-assembly deadline row carries the computed outcome.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpanReadOutcome {
    Read,
    Empty,
    Partial,
    Failed(SpanReadFailure),
    NotAttempted,
}

/// One cluster's verifier result: gate half plus capture
/// accounting (`attempts` decode tries, `sends` sends).
#[derive(Debug)]
pub struct VerifiedCluster {
    pub half: VerifierHalf,
    pub outcome: Option<VerifierOutcome>,
    pub attempts: u8,
    pub sends: u32,
    pub usage: Vec<Option<TokenUsage>>,
    pub model_reported: Option<String>,
    pub span_read: SpanReadOutcome,
    /// Effort actually sent: `Some(High)` once a send happened,
    /// `None` on rows that never sent.
    pub effort: Option<ReasoningEffort>,
}

fn fence_datum(heading: String, body: &str, secret: Option<&str>) -> String {
    // Scrub with headroom, then escape: sanitisation expands
    // backtick runs, so the bound applies to the emitted body.
    let scrubbed = scrub_blob_field_capped(body, secret, VERIFIER_CONTEXT_FENCE_BYTES * 2);
    let escaped = crate::worker::prompt::sanitise_fences(&scrubbed);
    let capped = truncate_bytes(&escaped, VERIFIER_CONTEXT_FENCE_BYTES);
    untrusted_block(&heading, &capped, secret)
}

fn budget_row() -> VerifiedCluster {
    VerifiedCluster {
        half: VerifierHalf::Error(GateErrorClass::BudgetExhausted),
        outcome: None,
        attempts: 0,
        sends: 0,
        usage: Vec::new(),
        model_reported: None,
        span_read: SpanReadOutcome::NotAttempted,
        effort: None,
    }
}

fn error_row(
    class: GateErrorClass,
    attempts: u8,
    sends: u32,
    usage: Vec<Option<TokenUsage>>,
    model_reported: Option<String>,
    span_read: SpanReadOutcome,
) -> VerifiedCluster {
    VerifiedCluster {
        half: VerifierHalf::Error(class),
        outcome: None,
        attempts,
        sends,
        usage,
        model_reported,
        span_read,
        effort: (sends > 0).then_some(ReasoningEffort::High),
    }
}

fn deadline_expired(inputs: &VerifierInputs<'_>) -> bool {
    matches!(inputs.deadline, Some(d) if Instant::now() >= d)
}

/// Assemble the blinded request in inventory order: pack and
/// schema, evidence fences, re-read span, diff hunk, claim last.
/// Returns the messages plus the span-read outcome computed once.
async fn build_verifier_messages(
    rep: &Finding,
    prep: &PrepBundle,
    tools: &RepoTools,
    inputs: &VerifierInputs<'_>,
) -> (Vec<ChatMessage>, SpanReadOutcome) {
    let secret = inputs.secret.as_deref();
    let mut span_read = SpanReadOutcome::NotAttempted;
    let mut sections: Vec<String> = Vec::new();
    for ev in &rep.evidence {
        let heading = format!(
            "{}:{}-{}",
            heading_safe_path(&ev.path),
            ev.line_start,
            ev.line_end
        );
        sections.push(fence_datum(heading, &ev.snippet, secret));
    }
    if let (Some(path), Some(line)) = (&rep.path, rep.line) {
        let start = line.saturating_sub(10).max(1);
        let end = rep.line_end.unwrap_or(line).saturating_add(10);
        match tools.read_lines(path, start, end).await {
            Ok((lines, total)) => {
                let heading = format!("cited span ±10: {}:{start}-{end}", heading_safe_path(path));
                sections.push(fence_datum(heading, &lines.join("\n"), secret));
                // `Ok` implies `end >= start`, so the window cannot wrap.
                let window = u64::from(end - start + 1);
                let cap = MAX_READ_LINES_COLLECTED as u64;
                span_read = if lines.is_empty() {
                    SpanReadOutcome::Empty
                } else if lines.len() == MAX_READ_LINES_COLLECTED
                    && window > cap
                    && u64::from(total) >= u64::from(start) + cap
                {
                    SpanReadOutcome::Partial
                } else {
                    SpanReadOutcome::Read
                };
            }
            Err(error) => {
                span_read = SpanReadOutcome::Failed(error.span_read_failure());
            }
        }
    }
    if let Some(path) = &rep.path {
        if let Some(file) = prep.changed_files.iter().find(|f| &f.path == path) {
            let heading = format!("diff: {}", heading_safe_path(&file.path));
            sections.push(fence_datum(heading, &file.diff, secret));
        }
    }

    let claim_json = serde_json::to_string(&serde_json::json!({
        "title": rep.title,
        "body": rep.body,
        "claimed_category": category_wire_name(rep.category),
    }))
    .unwrap_or_else(|_| "{}".to_string());
    // Same shared scrub as every context datum, but uncapped:
    // the claim's size drives the context budget instead.
    let claim_json = scrub_blob_field_capped(&claim_json, secret, usize::MAX);
    let claim = untrusted_block("Claim to disprove", &claim_json, secret);

    // Reserve the closing separator within the budget.
    let mut budget = VERIFIER_USER_MESSAGE_BUDGET_BYTES
        .saturating_sub(claim.len())
        .saturating_sub(2);
    let mut user = String::new();
    for section in sections {
        if budget == 0 {
            break;
        }
        let piece = if user.is_empty() {
            section
        } else {
            format!("\n\n{section}")
        };
        if piece.len() <= budget {
            budget -= piece.len();
            user.push_str(&piece);
        } else if budget > 4 {
            // Cut inside the fenced body, but terminate the fence
            // within budget so no later fence pairs with a dangling opener.
            let mut cut = truncate_bytes(&piece, budget - 4);
            cut.push_str("\n```");
            user.push_str(&cut);
            break;
        } else {
            break;
        }
    }
    if !user.is_empty() {
        user.push_str("\n\n");
    }
    user.push_str(&claim);

    let system = format!("{}{VERIFIER_SCHEMA_SECTION}", CORE_PACK.verifier_markdown);
    (
        vec![ChatMessage::system(system), ChatMessage::user(user)],
        span_read,
    )
}

// No minimum/maximum anywhere: Anthropic strict schemas reject
// numeric bounds on integer types (HTTP 400); the 0..=100
// confidence range is enforced by Rust validation at decode.
fn verifier_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "verdict": {"type": "string", "enum": ["confirmed", "refuted", "uncertain"]},
            "confidence": {"type": "integer"},
            "rationale": {"type": "string"},
            "category_agrees": {"type": "boolean"}
        },
        "required": ["verdict", "confidence", "rationale", "category_agrees"],
        "additionalProperties": false
    })
}

#[cfg(test)]
#[path = "../../../tests/review/verifier_schema_test.rs"]
mod tests;

fn verifier_response_format() -> ResponseFormat {
    ResponseFormat::JsonSchemaStrict {
        name: "caduceus_verifier_reply".to_string(),
        schema: verifier_schema(),
    }
}

/// Output-token cap for verifier stage requests (generous for
/// `ReasoningEffort::High`).
pub const VERIFIER_MAX_OUTPUT_TOKENS: u32 = 16_384;

fn verifier_request(model: &str, messages: Vec<ChatMessage>) -> ChatRequest {
    let mut request = ChatRequest::new(model, messages);
    request.response_format = Some(verifier_response_format());
    request.reasoning_effort = Some(ReasoningEffort::High);
    request.max_tokens = Some(VERIFIER_MAX_OUTPUT_TOKENS);
    request
}

/// Strict decode: unfence, parse, bound confidence, scrub-cap
/// rationale, then the voice gate (decode-class, never transport).
fn decode_outcome(content: &str, inputs: &VerifierInputs<'_>) -> Result<VerifierOutcome, String> {
    let trimmed = content.trim();
    let unfenced = match trimmed.strip_prefix("```") {
        Some(rest) => {
            let body = rest.strip_prefix("json").unwrap_or(rest);
            body.strip_suffix("```").unwrap_or(body).trim()
        }
        None => trimmed,
    };
    let mut outcome: VerifierOutcome = serde_json::from_str(unfenced)
        .map_err(|e| truncate_bytes(&format!("invalid verifier JSON: {e}"), 512))?;
    if outcome.confidence > 100 {
        return Err("verifier confidence above 100".to_string());
    }
    outcome.rationale = scrub_blob_field_capped(
        &outcome.rationale,
        inputs.secret.as_deref(),
        VERIFIER_RATIONALE_BYTES,
    );
    if outcome.rationale.trim().is_empty() {
        return Err("verifier rationale empty after scrub".to_string());
    }
    check_voice_or_error(&outcome.rationale, inputs.voice_cfg, VoiceChannel::Comment)
        .map_err(|e| truncate_bytes(&format!("verifier rationale failed voice check: {e}"), 512))?;
    Ok(outcome)
}

/// Transient send failures become per-finding rows; every other
/// send error is terminal and propagates, discarding partials —
/// a contract fault must not degrade into verdict-looking rows.
pub(super) fn is_transient(error: &CaduceusError) -> bool {
    matches!(
        error,
        CaduceusError::LlmApi { status: 429, .. }
            | CaduceusError::LlmApi {
                status: 500..=599,
                ..
            }
            | CaduceusError::Http(_)
    )
}

/// One `complete()` plus exactly one resend on a transient
/// failure. The resend is transport recovery, not a new decode
/// try. Both sends race the wall-clock deadline via the
/// finder's `complete_with_deadline`; once it has passed, the
/// transient error stands and no second launch fires.
async fn send_with_transient_resend<C: ChatClient>(
    client: &C,
    request: ChatRequest,
    cancel: Option<CancellationToken>,
    deadline: Option<Instant>,
    sends: &mut u32,
) -> CaduceusResult<ChatResponse> {
    *sends += 1;
    match complete_with_deadline(client, request.clone(), cancel.clone(), deadline).await {
        Err(error) if is_transient(&error) => {
            if matches!(deadline, Some(d) if Instant::now() >= d) {
                return Err(error);
            }
            *sends += 1;
            complete_with_deadline(client, request, cancel, deadline).await
        }
        other => other,
    }
}

/// Verify one deduped cluster representative. Terminal errors
/// propagate; deadline/transient/decode failures return rows.
pub async fn verify_cluster<C: ChatClient>(
    client: &C,
    model: &str,
    rep: &Finding,
    prep: &PrepBundle,
    tools: &RepoTools,
    inputs: &VerifierInputs<'_>,
) -> CaduceusResult<VerifiedCluster> {
    verify_cluster_inner(client, model, rep, prep, tools, inputs, 0).await
}

async fn verify_cluster_inner<C: ChatClient>(
    client: &C,
    model: &str,
    rep: &Finding,
    prep: &PrepBundle,
    tools: &RepoTools,
    inputs: &VerifierInputs<'_>,
    blind_before: usize,
) -> CaduceusResult<VerifiedCluster> {
    if deadline_expired(inputs) {
        return Ok(budget_row());
    }
    let (messages, span_read) = build_verifier_messages(rep, prep, tools, inputs).await;
    if deadline_expired(inputs) {
        // Computed outcome attaches; attempts/sends stay 0.
        let mut row = budget_row();
        row.span_read = span_read;
        return Ok(row);
    }
    let mut usage: Vec<Option<TokenUsage>> = Vec::new();
    let mut model_reported: Option<String> = None;
    let mut sends: u32 = 0;
    let response = match send_with_transient_resend(
        client,
        verifier_request(model, messages.clone()),
        inputs.cancel.clone(),
        inputs.deadline,
        &mut sends,
    )
    .await
    {
        Ok(response) => response,
        Err(CaduceusError::Cancelled) => return Err(CaduceusError::Cancelled),
        Err(_error) if deadline_expired(inputs) => {
            // The send raced the wall-clock deadline (or the
            // deadline passed while it was in flight): same
            // BudgetExhausted classification as the pre-send
            // checks above, with the launched send counted —
            // finder-loop parity (any non-cancellation send
            // error landing past the deadline reclassifies).
            return Ok(error_row(
                GateErrorClass::BudgetExhausted,
                0,
                sends,
                usage,
                None,
                span_read,
            ));
        }
        Err(error) if is_transient(&error) => {
            return Ok(error_row(
                GateErrorClass::TransportTransient,
                0,
                sends,
                usage,
                None,
                span_read,
            ));
        }
        Err(error) => return Err(error),
    };
    // A model refusal is deterministic for this prompt: terminal
    // typed refusal, never a repair round or a mislabelled decode row.
    if let Some(error) = response.refusal_error(inputs.secret.as_deref()) {
        return Err(error);
    }
    if !response.model.is_empty() {
        model_reported = Some(truncate_bytes(&response.model, MAX_MODEL_NAME_BYTES));
    }
    let mut first_usage = response.usage;
    if let Some(usage_row) = first_usage.as_mut() {
        usage_row.stamp_transport(response.http_attempts, response.retry_sleep_ms);
    }
    usage.push(first_usage);
    let mut attempts: u8 = 1;
    let outcome = match decode_outcome(response.content.as_deref().unwrap_or_default(), inputs) {
        Ok(outcome) => outcome,
        Err(error) => {
            // One repair round with bounded validation feedback only;
            // never echo the failed reply. Once stage accumulation
            // reaches the cap, the repair send must not fire either.
            let cluster_tokens: u64 = usage
                .iter()
                .filter_map(|u| u.as_ref())
                .map(|u| {
                    weighted_countable_tokens(
                        u,
                        inputs.leg_weights.verifier_read_milli,
                        inputs.leg_weights.verifier_write_milli,
                    )
                })
                .fold(0u64, u64::saturating_add);
            if inputs.token_cap > 0
                && inputs.stage_before.saturating_add(cluster_tokens) >= inputs.token_cap
            {
                return Ok(error_row(
                    GateErrorClass::BudgetExhausted,
                    1,
                    sends,
                    usage,
                    model_reported,
                    span_read,
                ));
            }
            let effective_usd_ceiling = inputs
                .usd_ceiling_micro
                .or_else(|| crate::infra::config::review_usd_ceiling_micro(inputs.voice_cfg));
            let effective_rates = inputs.verifier_rates.as_ref().or_else(|| {
                crate::infra::config::review_usd_rates(inputs.voice_cfg)
                    .and_then(|rates| rates.get(model))
            });
            let cluster_usd_micro: u64 = usage
                .iter()
                .map(|u| super::usd::judge_response(u.as_ref(), effective_rates).0)
                .fold(0u64, u64::saturating_add);
            let cluster_blind = usage
                .iter()
                .filter(|u| super::usd::is_blind_usage(u.as_ref()))
                .count();
            let ceiling_active = inputs.token_cap > 0 || effective_usd_ceiling.is_some();
            // `cluster_blind` already includes this cluster's first send.
            // `>` keeps that last permitted response eligible for one
            // repair; the outer loop still budget-rows anything past
            // `MAX_BLIND_RESPONSES_VERIFIER`.
            if ceiling_active
                && blind_before.saturating_add(cluster_blind)
                    > super::usd::MAX_BLIND_RESPONSES_VERIFIER
            {
                return Ok(error_row(
                    GateErrorClass::BudgetExhausted,
                    1,
                    sends,
                    usage,
                    model_reported,
                    span_read,
                ));
            }
            let total_usd_micro = inputs
                .usd_spent_before_micro
                .saturating_add(cluster_usd_micro);
            if effective_usd_ceiling
                .is_some_and(|ceiling| total_usd_micro > 0 && total_usd_micro >= ceiling)
            {
                return Ok(error_row(
                    GateErrorClass::BudgetExhausted,
                    1,
                    sends,
                    usage,
                    model_reported,
                    span_read,
                ));
            }
            if deadline_expired(inputs) {
                return Ok(error_row(
                    GateErrorClass::BudgetExhausted,
                    1,
                    sends,
                    usage,
                    model_reported,
                    span_read,
                ));
            }
            attempts = 2;
            let note = truncate_bytes(&error, MAX_REPAIR_NOTE_BYTES);
            let mut repair_messages = messages;
            repair_messages.push(ChatMessage::user(format!(
                "## Repair note (trusted)\n{note}\n\
                 Reply again with exactly one JSON object matching the schema."
            )));
            let response = match send_with_transient_resend(
                client,
                verifier_request(model, repair_messages),
                inputs.cancel.clone(),
                inputs.deadline,
                &mut sends,
            )
            .await
            {
                Ok(response) => response,
                Err(CaduceusError::Cancelled) => return Err(CaduceusError::Cancelled),
                Err(_error) if deadline_expired(inputs) => {
                    // Repair send raced the wall-clock deadline:
                    // BudgetExhausted, mirroring the first-send
                    // conversion and the attempts=1 accounting
                    // of the transient row below.
                    return Ok(error_row(
                        GateErrorClass::BudgetExhausted,
                        1,
                        sends,
                        usage,
                        model_reported,
                        span_read,
                    ));
                }
                Err(error) if is_transient(&error) => {
                    return Ok(error_row(
                        GateErrorClass::TransportTransient,
                        1,
                        sends,
                        usage,
                        model_reported,
                        span_read,
                    ));
                }
                Err(error) => return Err(error),
            };
            if let Some(error) = response.refusal_error(inputs.secret.as_deref()) {
                return Err(error);
            }
            if !response.model.is_empty() {
                model_reported = Some(truncate_bytes(&response.model, MAX_MODEL_NAME_BYTES));
            }
            let mut repair_usage = response.usage;
            if let Some(usage_row) = repair_usage.as_mut() {
                usage_row.stamp_transport(response.http_attempts, response.retry_sleep_ms);
            }
            usage.push(repair_usage);
            match decode_outcome(response.content.as_deref().unwrap_or_default(), inputs) {
                Ok(outcome) => outcome,
                Err(_error) => {
                    return Ok(error_row(
                        GateErrorClass::DecodeFailed,
                        attempts,
                        sends,
                        usage,
                        model_reported,
                        span_read,
                    ));
                }
            }
        }
    };
    Ok(VerifiedCluster {
        half: VerifierHalf::Outcome {
            verdict: outcome.verdict,
            confidence: outcome.confidence,
            category_agrees: outcome.category_agrees,
        },
        outcome: Some(outcome),
        attempts,
        sends,
        usage,
        model_reported,
        span_read,
        effort: Some(ReasoningEffort::High),
    })
}

/// Verify clusters sequentially, re-checking the deadline,
/// token cap, and USD ceiling at the loop top. At any cap,
/// remaining clusters publish `budget_row()` unsent; a
/// terminal error discards partials.
pub async fn verify_clusters<C: ChatClient>(
    client: &C,
    model: &str,
    reps: &[Finding],
    prep: &PrepBundle,
    tools: &RepoTools,
    inputs: &VerifierInputs<'_>,
) -> CaduceusResult<Vec<VerifiedCluster>> {
    let mut out = Vec::with_capacity(reps.len());
    let mut verifier_tokens: u64 = inputs.stage_before;
    let mut verifier_usd_micro: u64 = inputs.usd_spent_before_micro;
    let mut blind_responses: usize = 0;
    let effective_usd_ceiling = inputs
        .usd_ceiling_micro
        .or_else(|| crate::infra::config::review_usd_ceiling_micro(inputs.voice_cfg));
    let effective_rates = inputs.verifier_rates.as_ref().or_else(|| {
        crate::infra::config::review_usd_rates(inputs.voice_cfg).and_then(|rates| rates.get(model))
    });
    let ceiling_active = inputs.token_cap > 0 || effective_usd_ceiling.is_some();
    for rep in reps {
        if inputs.token_cap > 0 && verifier_tokens >= inputs.token_cap && verifier_tokens > 0 {
            out.push(budget_row());
            continue;
        }
        if effective_usd_ceiling
            .is_some_and(|ceiling| verifier_usd_micro > 0 && verifier_usd_micro >= ceiling)
        {
            out.push(budget_row());
            continue;
        }
        if ceiling_active && blind_responses >= super::usd::MAX_BLIND_RESPONSES_VERIFIER {
            out.push(budget_row());
            continue;
        }
        if deadline_expired(inputs) {
            out.push(budget_row());
            continue;
        }
        let mut per_cluster = inputs.clone();
        per_cluster.stage_before = verifier_tokens;
        per_cluster.usd_spent_before_micro = verifier_usd_micro;
        let row = verify_cluster_inner(
            client,
            model,
            rep,
            prep,
            tools,
            &per_cluster,
            blind_responses,
        )
        .await?;
        verifier_tokens = row
            .usage
            .iter()
            .filter_map(|u| u.as_ref())
            .map(|u| {
                weighted_countable_tokens(
                    u,
                    inputs.leg_weights.verifier_read_milli,
                    inputs.leg_weights.verifier_write_milli,
                )
            })
            .fold(verifier_tokens, u64::saturating_add);
        for u in &row.usage {
            let (micro, _, _) = super::usd::judge_response(u.as_ref(), effective_rates);
            verifier_usd_micro = verifier_usd_micro.saturating_add(micro);
            if super::usd::is_blind_usage(u.as_ref()) {
                blind_responses = blind_responses.saturating_add(1);
            }
        }
        out.push(row);
    }
    Ok(out)
}
