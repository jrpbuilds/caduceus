//! Blinded single-shot verifier (2.1 Step C): a fresh-context
//! model re-reads the cited code and tries to disprove one
//! deduped finding. The request is assembled from a closed
//! inventory — stored evidence pointers' snippets, a re-read
//! cited span, the diff hunk, and the labelled claim JSON
//! last — with no severity, no finder confidence, and the
//! claimed category confined to the claim fence. Every datum
//! passes the shared scrub composition (secret value, name
//! scrub, credential-pattern redaction) before truncation.
//! Wiring into `run_engine` lands in a later slice; this
//! module is deliberately not called yet.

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
    category_wire_name, FindingV3, TokenUsage, VerifierOutcomeV3, MAX_MODEL_NAME_BYTES,
};

/// Per-context-fence body cap (R-G1).
pub const VERIFIER_CONTEXT_FENCE_BYTES: usize = 8 * 1024;
/// Total user-message budget (R-G1); the claim fence is built
/// first and always appended whole after the budgeted context.
pub const VERIFIER_USER_MESSAGE_BUDGET_BYTES: usize = 32 * 1024;
/// Persisted rationale cap (R-G1).
pub const VERIFIER_RATIONALE_BYTES: usize = 2048;

/// Trusted schema section appended after the verifier pack,
/// mirroring the finder's `SCHEMA_SECTION` shape. Names no
/// category values — the claimed category travels only inside
/// the untrusted claim fence.
const VERIFIER_SCHEMA_SECTION: &str = "\n\n## Output schema (trusted)\n\
Reply with exactly one JSON object and nothing else:\n\
{\"verdict\": \"confirmed\"|\"refuted\"|\"uncertain\", \"confidence\": 0-100, \
\"rationale\": string, \"category_agrees\": bool}\n\
`category_agrees` states whether the claimed category is correct.";

/// Per-cluster verifier inputs. Deliberately no instruction
/// field: the verifier has no operator-instruction surface.
#[derive(Clone)]
pub struct VerifierInputs<'a> {
    pub voice_cfg: &'a Config,
    /// LLM API key value for egress redaction, if any.
    pub secret: Option<String>,
    pub cancel: Option<CancellationToken>,
    /// Wall-clock deadline; checked before assembly and
    /// before every send, and raced against in-flight
    /// sends (`complete_with_deadline`, #835).
    pub deadline: Option<Instant>,
    /// Verifier-stage token ceiling (L4, J1(b) per-stage
    /// counters): the stage's own countable accumulation
    /// across clusters; 0 disables the check. Remaining
    /// clusters publish `BudgetExhausted` rows unsent once
    /// the accumulation reaches the cap.
    pub token_cap: u64,
    /// Countable tokens already spent by earlier clusters in
    /// this stage run (L4): `verify_clusters` sets it on a
    /// cloned copy per cluster, and seeds its accumulator
    /// from the incoming value; direct `verify_cluster`
    /// callers leave it 0. The repair-send guard sums it
    /// with the current cluster's usage.
    pub stage_before: u64,
    /// Leg weights in force (Slice B): verifier-stage counting
    /// weights stage-cap accumulation at these ratios.
    pub leg_weights: super::r#loop::LegWeights,
}

impl std::fmt::Debug for VerifierInputs<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VerifierInputs")
            .field("secret", &self.secret.as_ref().map(|_| "<redacted>"))
            .field("cancel", &self.cancel.is_some())
            .field("deadline", &self.deadline)
            .field("token_cap", &self.token_cap)
            .field("stage_before", &self.stage_before)
            .finish_non_exhaustive()
    }
}

/// Outcome of the verifier's cited-span re-read, computed
/// once at assembly. `NotAttempted` covers every path that
/// never ran the read (no path/line, pre-assembly deadline,
/// non-verifiable wiring); a post-assembly deadline row
/// instead carries the computed outcome. Externally tagged
/// so capture writes `"read" | "empty" | "partial" |
/// "not_attempted" | {"failed": <leg>}` with no custom
/// serialization.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpanReadOutcome {
    Read,
    Empty,
    Partial,
    Failed(SpanReadFailure),
    NotAttempted,
}

/// One cluster's verifier result: the gate half plus the
/// accounting the capture rows need. `attempts` counts decode
/// tries (0 when the deadline stopped the cluster before any
/// send); `sends` counts `complete()` calls at this layer;
/// `usage` records one entry per answered send, including
/// decode-failed replies.
#[derive(Debug)]
pub struct VerifiedCluster {
    pub half: VerifierHalf,
    pub outcome: Option<VerifierOutcomeV3>,
    pub attempts: u8,
    pub sends: u32,
    pub usage: Vec<Option<TokenUsage>>,
    pub model_reported: Option<String>,
    pub span_read: SpanReadOutcome,
    /// Reasoning effort actually sent, recorded by the
    /// producing constructor: `Some(High)` once a send
    /// happened, `None` on rows that never sent.
    pub effort: Option<ReasoningEffort>,
}

fn fence_datum(heading: String, body: &str, secret: Option<&str>) -> String {
    // The fence bound applies to the emitted body: fence
    // sanitisation expands backtick runs, so scrub with
    // headroom, escape, then truncate to the bound.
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

/// Assemble the blinded request: pack + schema system zone;
/// evidence fences, re-read span, diff hunk (budgeted, in
/// that order); claim fence last. The category is read only
/// in the claim builder. Returns the messages plus the
/// span-read outcome computed once during assembly (the
/// repair round reuses the messages). No request bytes
/// depend on the outcome: a failed read simply leaves the
/// span fence out, exactly as before.
async fn build_verifier_messages(
    rep: &FindingV3,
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
                // `Ok` implies `end >= start` (the range leg
                // rejects otherwise), so the window cannot wrap.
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
    // The claim datum gets the same shared scrub composition
    // as every context datum, but no truncation cap: the
    // claim's size drives the context budget instead.
    let claim_json = scrub_blob_field_capped(&claim_json, secret, usize::MAX);
    let claim = untrusted_block("Claim to disprove", &claim_json, secret);

    // Reserve the closing separator so sections plus the
    // separator plus the claim never exceed the budget.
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
            // Cut inside the fenced body, but terminate the
            // fence within budget so a later fence (the
            // claim) never pairs with a dangling opener.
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

fn verifier_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "verdict": {"type": "string", "enum": ["confirmed", "refuted", "uncertain"]},
            "confidence": {"type": "integer", "minimum": 0, "maximum": 100},
            "rationale": {"type": "string"},
            "category_agrees": {"type": "boolean"}
        },
        "required": ["verdict", "confidence", "rationale", "category_agrees"],
        "additionalProperties": false
    })
}

fn verifier_response_format() -> ResponseFormat {
    ResponseFormat::JsonSchemaStrict {
        name: "caduceus_verifier_reply".to_string(),
        schema: verifier_schema(),
    }
}

fn verifier_request(model: &str, messages: Vec<ChatMessage>) -> ChatRequest {
    let mut request = ChatRequest::new(model, messages);
    request.response_format = Some(verifier_response_format());
    // Every verifier send reasons at High, repair included.
    request.reasoning_effort = Some(ReasoningEffort::High);
    request
}

/// Strict decode: unfence, parse the required-field outcome,
/// bound confidence, scrub-cap the rationale, then the voice
/// gate (a voice failure is decode-class, never transport).
fn decode_outcome(content: &str, inputs: &VerifierInputs<'_>) -> Result<VerifierOutcomeV3, String> {
    let trimmed = content.trim();
    let unfenced = match trimmed.strip_prefix("```") {
        Some(rest) => {
            let body = rest.strip_prefix("json").unwrap_or(rest);
            body.strip_suffix("```").unwrap_or(body).trim()
        }
        None => trimmed,
    };
    let mut outcome: VerifierOutcomeV3 = serde_json::from_str(unfenced)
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

/// Transient send failures become per-finding rows; every
/// other send error is terminal (cancelled, not-configured,
/// 401, residual 4xx, envelope `Json`, `Other`) and propagates
/// with batch partials discarded — a contract fault must not
/// degrade into verdict-looking rows.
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

/// One `complete()` plus exactly one resend when the first
/// outcome is a transient provider failure (the class the
/// client already retried internally and the daemon would
/// requeue as Infrastructure). Every launched send increments
/// `sends`; decode-attempt accounting is untouched — the resend
/// is transport recovery, not a new decode try. Non-transient
/// errors (terminal, refusal-typed, cancelled) return as-is.
/// Both sends race the wall-clock deadline via the finder's
/// `complete_with_deadline` (S4 helper): a send still in
/// flight at the deadline drops rather than running to
/// completion past it. The resend honours the caller's
/// deadline like every send: once it has passed, the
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

/// Verify one deduped cluster representative. Terminal send
/// errors propagate as `Err`; deadline, transient, and
/// decode failures return per-finding rows.
pub async fn verify_cluster<C: ChatClient>(
    client: &C,
    model: &str,
    rep: &FindingV3,
    prep: &PrepBundle,
    tools: &RepoTools,
    inputs: &VerifierInputs<'_>,
) -> CaduceusResult<VerifiedCluster> {
    if deadline_expired(inputs) {
        return Ok(budget_row());
    }
    let (messages, span_read) = build_verifier_messages(rep, prep, tools, inputs).await;
    if deadline_expired(inputs) {
        // Assembly already ran the read, so the computed
        // outcome is known and attaches; attempts/sends stay 0.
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
    // typed refusal, never a repair round (which would refuse
    // again) or a DecodeFailed row that mislabels the cause.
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
            // One repair round: bounded validation feedback
            // only — the failed reply is never echoed back.
            // L4 edge: once the stage accumulation (earlier
            // clusters plus this send) reaches the cap, the
            // repair send must not fire either; the loop-top
            // check in `verify_clusters` stops later clusters.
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

/// Verify clusters sequentially. The deadline is re-checked
/// at the loop top before any assembly for the next cluster;
/// a terminal error discards all partials. L4 (J1(b)): the
/// verifier stage accumulates its own countable spend (the
/// one `countable_tokens`) over answered sends; at the cap,
/// remaining clusters publish `budget_row()` unsent — the
/// same row shape as the deadline stop.
pub async fn verify_clusters<C: ChatClient>(
    client: &C,
    model: &str,
    reps: &[FindingV3],
    prep: &PrepBundle,
    tools: &RepoTools,
    inputs: &VerifierInputs<'_>,
) -> CaduceusResult<Vec<VerifiedCluster>> {
    let mut out = Vec::with_capacity(reps.len());
    let mut verifier_tokens: u64 = inputs.stage_before;
    for rep in reps {
        if inputs.token_cap > 0 && verifier_tokens >= inputs.token_cap && verifier_tokens > 0 {
            out.push(budget_row());
            continue;
        }
        if deadline_expired(inputs) {
            out.push(budget_row());
            continue;
        }
        let mut per_cluster = inputs.clone();
        per_cluster.stage_before = verifier_tokens;
        let row = verify_cluster(client, model, rep, prep, tools, &per_cluster).await?;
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
        out.push(row);
    }
    Ok(out)
}
