//! `doctor --llm-probe` runner: actively probes the configured
//! gateway + model(s) with synthetic tiny-schema requests, judges
//! every tier by typed decode (never by status alone), and
//! persists capability rows for later ticks.
//!
//! Accounting: `attempts` counts actual HTTP sends (the client
//! send counter's delta), never logical calls and never usage
//! aggregates — the usage unit is completed `complete()`
//! responses, a different denominator by design. Each tier runs
//! on a fresh client so a ladder bump earned testing one tier
//! cannot contaminate the next tier's verdict. A hard cap of
//! [`MAX_ATTEMPTS_PER_MODEL`] sends per model aborts the matrix
//! between logical calls (partial row still written); a single
//! in-flight call remains bounded by the client's own retry and
//! ladder budgets.
//!
//! Hygiene: probe requests are synthetic constants only — no
//! repo, file, diff, or finder content is ever sent. Output
//! surfaces carry enums, counts, and attempt numbers only; no
//! gateway error text and no key material reaches the row file,
//! stdout, or stderr.

use std::path::Path;
use std::time::Duration;

use serde_json::{json, Value};

use crate::infra::config::LlmConfig;
use crate::llm::capabilities::{
    capabilities_path, display_origin, key_fingerprint, load_capabilities, normalise_origin,
    row_key, sanitise_dropped_params, save_capabilities, AutoToolsVerdict, CapabilityRow,
    RowSource, StructuredVerdicts, ThinkingClass, TierVerdict, ToolsVerdicts, UsageShape,
};
use crate::llm::client::{ChatClient, ReqwestChatClient};
use crate::llm::types::{
    ChatMessage, ChatRequest, ChatResponse, ReasoningEffort, ResponseFormat, ToolDef,
};

/// Hard per-model send cap for one probe run.
pub const MAX_ATTEMPTS_PER_MODEL: u64 = 24;
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
const TINY_SCHEMA_NAME: &str = "probe_answer";
const SYSTEM_PROMPT: &str = "You are a capability probe. Reply in JSON only.";
const STRUCTURED_PROMPT: &str =
    "Reply with a JSON object of the form {\"answer\": \"...\", \"confidence\": 0} and nothing else.";
const AUTO_TOOL_PROMPT: &str = "Call the probe_answer tool.";
const EFFORT_PROMPT: &str = "Reply with the single word: ok";
/// Every probe request is bounded (`max_tokens <= 200`).
const PROBE_MAX_TOKENS: u32 = 200;

fn tiny_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "answer": {"type": "string"},
            "confidence": {"type": "integer"}
        },
        "required": ["answer", "confidence"],
        "additionalProperties": false
    })
}

fn tiny_tool() -> ToolDef {
    ToolDef {
        name: "probe_answer".to_string(),
        description: "Answer the probe question".to_string(),
        parameters: tiny_schema(),
    }
}

/// The probe judge for structured tiers: content must strict-JSON
/// parse and validate against the tiny schema. Prose that merely
/// contains JSON-ish text fails — validate-then-count, never
/// status- or substring-based.
pub fn judge_tiny_content(content: Option<&str>) -> bool {
    let Some(content) = content else {
        return false;
    };
    let Ok(value) = serde_json::from_str::<Value>(content.trim()) else {
        return false;
    };
    let Some(object) = value.as_object() else {
        return false;
    };
    object.len() == 2
        && object.get("answer").is_some_and(Value::is_string)
        && object
            .get("confidence")
            .is_some_and(|confidence| confidence.is_i64() || confidence.is_u64())
}

/// Text-tier criterion: pass ⟺ trimmed content strict-JSON parses
/// and validates (same judge, no response_format shaping).
#[doc(hidden)]
pub fn judge_text_content(content: Option<&str>) -> bool {
    judge_tiny_content(content)
}

fn now_rfc3339() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// Per-model section of a probe report. Carries only enums,
/// counts, and labels — safe to print verbatim.
#[derive(Clone, Debug)]
pub struct ModelProbeReport {
    pub model: String,
    pub origin_display: String,
    /// `None` when nothing trustworthy was learned (unreachable /
    /// unauthorized gateway): no row is written.
    pub ladder_level: Option<u8>,
    pub structured: StructuredVerdicts,
    pub dropped_params: Vec<String>,
    /// Count of param names rejected by the shape allowlist
    /// before persist (the probe records only its own constant
    /// param name, so this is normally 0 — the field exists so
    /// the display surface matches the allowlist contract).
    pub dropped_params_dropped: u64,
    pub tools: ToolsVerdicts,
    pub effort_ok: Vec<String>,
    pub usage_shape: UsageShape,
    pub thinking: ThinkingClass,
    pub attempts: u64,
    /// Strike state of the loaded pre-probe row (the fresh probe
    /// resets the persisted row to zeroed strikes; the exit
    /// classification never reads these).
    pub suspect_strikes: u8,
    pub suspect_first_at: Option<String>,
    pub suspect_last_at: Option<String>,
    pub probed_at: Option<String>,
}

/// Full probe report: the `llm-probe/1` JSON envelope's payload.
#[derive(Clone, Debug)]
pub struct ProbeReport {
    pub diagnostic: Option<String>,
    /// Invalid capabilities rows dropped at load this run
    /// (`LoadedCapabilities::dropped_rows`). Run-level (the load
    /// is run-level) and always present, zero included.
    pub capabilities_dropped_rows: u64,
    pub models: Vec<ModelProbeReport>,
    pub warnings: Vec<String>,
}

impl ProbeReport {
    pub fn to_json(&self) -> Value {
        json!({
            "schema": "llm-probe/1",
            "diagnostic": self.diagnostic,
            "capabilities_dropped_rows": self.capabilities_dropped_rows,
            "models": self.models.iter().map(model_to_json).collect::<Vec<_>>(),
            "warnings": self.warnings,
        })
    }

    /// Deterministic plain human table for library callers and tests.
    /// CLI handlers call [`Self::render_human_with_caps`] for TTY-styled output.
    pub fn render_human(&self) -> String {
        self.render_human_with_caps(crate::ui::StreamCaps::plain(
            crate::ui::caps::FALLBACK_WIDTH,
        ))
    }

    /// Render the probe report using explicit [`crate::ui::StreamCaps`].
    ///
    /// Plain mode keeps the exact legacy layout; Rich mode renders Rule & Rail
    /// sections with semantic tier verdict colors.
    pub fn render_human_with_caps(&self, caps: crate::ui::StreamCaps) -> String {
        if caps.layout == crate::ui::LayoutMode::Plain {
            return self.render_human_plain();
        }
        self.render_human_rich(caps)
    }

    fn render_human_plain(&self) -> String {
        use crate::ui::sanitize::neutralize_controls;

        let mut out = String::from("LLM capability probe\n");
        for model in &self.models {
            out.push_str(&format!(
                "- model {} @ {}\n",
                neutralize_controls(&model.model),
                neutralize_controls(&model.origin_display)
            ));
            if model.ladder_level.is_none() {
                out.push_str("  gateway unreachable or unauthorized; no row written\n");
                continue;
            }
            out.push_str(&format!(
                "  level: {}\n",
                model
                    .ladder_level
                    .map(|l| l.to_string())
                    .unwrap_or_else(|| "-".to_string())
            ));
            out.push_str(&format!(
                "  structured: strict={} non_strict={} json_object={} forced_tool={}\n",
                tier_name(model.structured.strict),
                tier_name(model.structured.non_strict),
                tier_name(model.structured.json_object),
                tier_name(model.structured.forced_tool)
            ));
            out.push_str(&format!(
                "  tools: auto={} forced={} parallel={}\n",
                auto_name(model.tools.auto),
                tier_name(model.tools.forced),
                parallel_name(model.tools.parallel)
            ));
            out.push_str(&format!(
                "  effort_ok: [{}] usage: {} thinking: {}\n",
                neutralize_controls(&model.effort_ok.join(", ")),
                usage_name(model.usage_shape),
                thinking_name(model.thinking)
            ));
            out.push_str(&format!(
                "  dropped_params: [{}] (rejected {})\n",
                neutralize_controls(&model.dropped_params.join(", ")),
                model.dropped_params_dropped
            ));
            out.push_str(&format!(
                "  attempts: {} strikes: {} (first {}, last {}) probed_at: {}\n",
                model.attempts,
                model.suspect_strikes,
                neutralize_controls(model.suspect_first_at.as_deref().unwrap_or("-")),
                neutralize_controls(model.suspect_last_at.as_deref().unwrap_or("-")),
                neutralize_controls(model.probed_at.as_deref().unwrap_or("-"))
            ));
        }
        out.push_str(&format!(
            "capabilities dropped rows: {}\n",
            self.capabilities_dropped_rows
        ));
        match &self.diagnostic {
            Some(diagnostic) => out.push_str(&format!(
                "diagnostic: {}\n",
                neutralize_controls(diagnostic)
            )),
            None => out.push_str("diagnostic: none\n"),
        }
        out
    }

    fn render_human_rich(&self, caps: crate::ui::StreamCaps) -> String {
        use crate::ui::layout::{rail_block, section_header, KvBlock};
        use crate::ui::sanitize::neutralize_controls;
        use crate::ui::Theme;

        let theme = Theme::for_stream(caps);
        let mut out = section_header("LLM capability probe", None, caps, &theme);

        let paint_tier = |verdict: TierVerdict| -> String {
            let name = tier_name(verdict);
            let style = match verdict {
                TierVerdict::Pass => theme.ok,
                TierVerdict::FailDrop => theme.warn,
                TierVerdict::FailLoud => theme.error,
                TierVerdict::Unprobed => theme.neutral,
            };
            theme.paint(style, name)
        };
        let paint_auto = |verdict: AutoToolsVerdict| -> String {
            let name = auto_name(verdict);
            let style = match verdict {
                AutoToolsVerdict::Pass => theme.ok,
                AutoToolsVerdict::Fail => theme.error,
                AutoToolsVerdict::Unprobed => theme.neutral,
            };
            theme.paint(style, name)
        };

        for model in &self.models {
            let name = neutralize_controls(&model.model);
            let origin = neutralize_controls(&model.origin_display);
            out.push_str(&format!(
                "{} {}\n",
                theme.paint(theme.title, &name),
                theme.paint(theme.neutral, &format!("@ {origin}"))
            ));
            if model.ladder_level.is_none() {
                out.push_str(&rail_block(
                    theme.error,
                    &[theme.paint(
                        theme.error,
                        "gateway unreachable or unauthorized; no row written",
                    )],
                    caps,
                    &theme,
                ));
                out.push('\n');
                continue;
            }
            let mut kv = KvBlock::new(2);
            kv.push(
                "level",
                model
                    .ladder_level
                    .map(|l| l.to_string())
                    .unwrap_or_else(|| "-".to_string()),
                None,
            );
            kv.push(
                "structured",
                format!(
                    "strict={} non_strict={} json_object={} forced_tool={}",
                    paint_tier(model.structured.strict),
                    paint_tier(model.structured.non_strict),
                    paint_tier(model.structured.json_object),
                    paint_tier(model.structured.forced_tool),
                ),
                None,
            );
            kv.push(
                "tools",
                format!(
                    "auto={} forced={} parallel={}",
                    paint_auto(model.tools.auto),
                    paint_tier(model.tools.forced),
                    parallel_name(model.tools.parallel),
                ),
                None,
            );
            kv.push(
                "effort_ok",
                format!("[{}]", neutralize_controls(&model.effort_ok.join(", "))),
                None,
            );
            kv.push("usage", usage_name(model.usage_shape), None);
            kv.push("thinking", thinking_name(model.thinking), None);
            kv.push(
                "dropped_params",
                format!(
                    "[{}] (rejected {})",
                    neutralize_controls(&model.dropped_params.join(", ")),
                    model.dropped_params_dropped
                ),
                None,
            );
            kv.push(
                "attempts",
                format!(
                    "{}  strikes: {} (first {}, last {})  probed_at: {}",
                    model.attempts,
                    model.suspect_strikes,
                    neutralize_controls(model.suspect_first_at.as_deref().unwrap_or("-")),
                    neutralize_controls(model.suspect_last_at.as_deref().unwrap_or("-")),
                    neutralize_controls(model.probed_at.as_deref().unwrap_or("-")),
                ),
                None,
            );
            out.push_str(&kv.render(caps, &theme));
            out.push('\n');
        }

        let mut summary = KvBlock::new(0);
        summary.push(
            "capabilities dropped rows",
            self.capabilities_dropped_rows.to_string(),
            None,
        );
        match &self.diagnostic {
            Some(diagnostic) => {
                let style = if diagnostic == "fail_drop" {
                    theme.warn
                } else {
                    theme.error
                };
                summary.push("diagnostic", neutralize_controls(diagnostic), Some(style));
            }
            None => summary.push("diagnostic", "none", Some(theme.ok)),
        }
        out.push_str(&summary.render(caps, &theme));
        out
    }
}

fn tier_name(verdict: TierVerdict) -> &'static str {
    match verdict {
        TierVerdict::Pass => "pass",
        TierVerdict::FailDrop => "fail_drop",
        TierVerdict::FailLoud => "fail_loud",
        TierVerdict::Unprobed => "unprobed",
    }
}

fn auto_name(verdict: AutoToolsVerdict) -> &'static str {
    match verdict {
        AutoToolsVerdict::Pass => "pass",
        AutoToolsVerdict::Fail => "fail",
        AutoToolsVerdict::Unprobed => "unprobed",
    }
}

fn parallel_name(verdict: crate::llm::capabilities::ParallelToolsVerdict) -> &'static str {
    match verdict {
        crate::llm::capabilities::ParallelToolsVerdict::OmittedOk => "omitted_ok",
        crate::llm::capabilities::ParallelToolsVerdict::FalseOk => "false_ok",
        crate::llm::capabilities::ParallelToolsVerdict::DropParallel => "drop_parallel",
        crate::llm::capabilities::ParallelToolsVerdict::Conflict => "conflict",
        crate::llm::capabilities::ParallelToolsVerdict::Unprobed => "unprobed",
    }
}

fn usage_name(shape: UsageShape) -> &'static str {
    match shape {
        UsageShape::Reported => "reported",
        UsageShape::Absent => "absent",
        UsageShape::Unprobed => "unprobed",
    }
}

fn thinking_name(class: ThinkingClass) -> &'static str {
    match class {
        ThinkingClass::Safe => "safe",
        ThinkingClass::NeedsPreservation => "needs_preservation",
        ThinkingClass::SilentOff => "silent_off",
        ThinkingClass::Incompatible => "incompatible",
        ThinkingClass::NaThinking => "n_a_thinking",
        ThinkingClass::Unprobed => "unprobed",
    }
}

fn model_to_json(model: &ModelProbeReport) -> Value {
    json!({
        "model": model.model,
        "origin": model.origin_display,
        "ladder_level": model.ladder_level,
        "structured": {
            "strict": tier_name(model.structured.strict),
            "non_strict": tier_name(model.structured.non_strict),
            "json_object": tier_name(model.structured.json_object),
            "forced_tool": tier_name(model.structured.forced_tool),
        },
        "dropped_params": model.dropped_params,
        "dropped_params_dropped": model.dropped_params_dropped,
        "tools": {
            "auto": auto_name(model.tools.auto),
            "forced": tier_name(model.tools.forced),
            "parallel": parallel_name(model.tools.parallel),
        },
        "effort_ok": model.effort_ok,
        "usage_shape": usage_name(model.usage_shape),
        "thinking": thinking_name(model.thinking),
        "attempts": model.attempts,
        "suspect_strikes": model.suspect_strikes,
        "suspect_first_at": model.suspect_first_at,
        "suspect_last_at": model.suspect_last_at,
        "probed_at": model.probed_at,
    })
}

/// Probe outcome: the report plus the exact process exit class
/// (0 clean/pass, 1 probe failure, 2 config fault). A failed
/// persist after successful sends is exit 1 — never exit 0
/// claiming a level that was not persisted.
#[derive(Clone, Debug)]
pub struct ProbeOutcome {
    pub report: ProbeReport,
    pub exit_code: i32,
}

fn fresh_client(
    llm: &LlmConfig,
    model: &str,
    seed_level: u8,
    base_delay: Duration,
) -> Result<ReqwestChatClient, crate::infra::error::CaduceusError> {
    let mut config = llm.clone();
    config.model = Some(model.to_string());
    let client = ReqwestChatClient::new(&config, PROBE_TIMEOUT)?.with_base_delay(base_delay);
    if seed_level > 0 {
        client.seed_model_level(model, seed_level);
    }
    Ok(client)
}

struct CallOutcome {
    response: Option<ChatResponse>,
    /// HTTP status when the call errored with one (0 for
    /// transport exhaustion surfaced as 503 by the client is
    /// reported as the client's status).
    error_status: Option<u16>,
    sends: u64,
}

async fn call(
    client: &ReqwestChatClient,
    mut request: ChatRequest,
    model: &str,
) -> (CallOutcome, u8) {
    request.model = model.to_string();
    let before = client.send_count();
    let result = client.complete(request, None).await;
    let sends = client.send_count() - before;
    let ladder_after = client.model_ladder_level(model);
    let outcome = match result {
        Ok(response) => CallOutcome {
            response: Some(response),
            error_status: None,
            sends,
        },
        Err(crate::infra::error::CaduceusError::LlmApi { status, .. }) => CallOutcome {
            response: None,
            error_status: Some(status),
            sends,
        },
        Err(_) => CallOutcome {
            response: None,
            error_status: None,
            sends,
        },
    };
    (outcome, ladder_after)
}

fn structured_request(format: ResponseFormat) -> ChatRequest {
    let mut request = ChatRequest::new(
        "",
        vec![
            ChatMessage::system(SYSTEM_PROMPT),
            ChatMessage::user(STRUCTURED_PROMPT),
        ],
    );
    request.response_format = Some(format);
    request.reasoning_effort = None;
    request.max_tokens = Some(PROBE_MAX_TOKENS);
    request
}

/// Judge one structured-tier call. A ladder bump during the call
/// means the gateway 400-rejected the tier shape (the client
/// internally downgraded and still returned 200) — `fail_loud`,
/// distinct from a silent 200 FAIL-DROP.
fn judge_tier(outcome: &CallOutcome, ladder_after: u8, seeded_level: u8) -> TierVerdict {
    match &outcome.response {
        Some(response) => {
            if response.refusal_reason().is_some() {
                // A refusal is loud and deterministic — never a
                // silent fail-drop capability row.
                TierVerdict::FailLoud
            } else if ladder_after > seeded_level {
                TierVerdict::FailLoud
            } else if judge_tiny_content(response.content.as_deref()) {
                TierVerdict::Pass
            } else {
                TierVerdict::FailDrop
            }
        }
        None => TierVerdict::FailLoud,
    }
}

fn tool_call_matches(response: &ChatResponse) -> bool {
    response.tool_calls.iter().any(|call| {
        call.name == "probe_answer" && serde_json::from_str::<Value>(&call.arguments).is_ok()
    })
}

struct ModelRun {
    report: ModelProbeReport,
    row: Option<CapabilityRow>,
    key: Option<String>,
    unavailable: bool,
    tools_unusable: bool,
    any_fail_drop: bool,
    /// Serving-tier FAIL-DROP: level 3 reached with a structured
    /// fail-drop verdict (drives the fail_drop diagnostic
    /// precedence over tools_unusable).
    serving_fail_drop: bool,
    /// Level 3 reached on loud structured failure: a structured
    /// tier refused loudly (no tier passed, none dropped
    /// silently — a fail-drop tier would have set
    /// `serving_fail_drop` instead). Names the exit-1 loud
    /// structured failure.
    structured_fail_loud: bool,
}

#[allow(clippy::too_many_arguments)]
async fn probe_model(
    llm: &LlmConfig,
    model: &str,
    origin_normalised: &str,
    fingerprint: &str,
    prior: Option<&CapabilityRow>,
    base_delay: Duration,
) -> ModelRun {
    let mut report = ModelProbeReport {
        model: model.to_string(),
        origin_display: display_origin(origin_normalised),
        ladder_level: None,
        structured: StructuredVerdicts::default(),
        dropped_params: Vec::new(),
        dropped_params_dropped: 0,
        tools: ToolsVerdicts::default(),
        effort_ok: Vec::new(),
        usage_shape: UsageShape::Unprobed,
        thinking: ThinkingClass::Unprobed,
        attempts: 0,
        suspect_strikes: prior.map(|row| row.suspect_strikes).unwrap_or(0),
        suspect_first_at: prior.and_then(|row| row.suspect_first_at.clone()),
        suspect_last_at: prior.and_then(|row| row.suspect_last_at.clone()),
        probed_at: None,
    };
    let mut usage_seen: Option<bool> = None;
    let mut record_usage = |response: &ChatResponse| {
        let present = response.usage.is_some();
        usage_seen = Some(usage_seen.unwrap_or(false) || present);
    };

    let mut aborted_unavailable = false;
    let mut saw_401 = false;
    let mut serving_level: Option<u8> = None;

    // Structured tiers, walk-down only on failure. Each tier runs
    // on a fresh client seeded at that tier's level so the shape
    // actually sent is the tier under test.
    let tier_plan: [(u8, ResponseFormat); 3] = [
        (
            0,
            ResponseFormat::JsonSchemaStrict {
                name: TINY_SCHEMA_NAME.to_string(),
                schema: tiny_schema(),
            },
        ),
        (
            1,
            ResponseFormat::JsonSchemaStrict {
                name: TINY_SCHEMA_NAME.to_string(),
                schema: tiny_schema(),
            },
        ),
        (
            2,
            ResponseFormat::JsonSchemaStrict {
                name: TINY_SCHEMA_NAME.to_string(),
                schema: tiny_schema(),
            },
        ),
    ];
    for (level, format) in &tier_plan {
        if serving_level.is_some() || report.attempts >= MAX_ATTEMPTS_PER_MODEL {
            break;
        }
        let client = match fresh_client(llm, model, *level, base_delay) {
            Ok(client) => client,
            Err(_) => {
                aborted_unavailable = true;
                break;
            }
        };
        let (outcome, ladder_after) =
            call(&client, structured_request(format.clone()), model).await;
        report.attempts += outcome.sends;
        let verdict = judge_tier(&outcome, ladder_after, *level);
        if let Some(response) = &outcome.response {
            record_usage(response);
        } else if outcome.error_status != Some(400) {
            // Transport/terminal failure: nothing further is
            // learned this run. A 401 at any point suppresses the
            // row outright: credential state is not
            // capability evidence, and earlier verdicts from this
            // run are discarded. Other terminal failures keep
            // any verdicts already recorded; the model is
            // unavailable only when no tier produced a verdict.
            if outcome.error_status == Some(401) {
                saw_401 = true;
                aborted_unavailable = true;
            } else {
                let any_verdict = report.structured.strict != TierVerdict::Unprobed
                    || report.structured.non_strict != TierVerdict::Unprobed
                    || report.structured.json_object != TierVerdict::Unprobed;
                if !any_verdict {
                    aborted_unavailable = true;
                }
            }
            break;
        }
        match level {
            0 => report.structured.strict = verdict,
            1 => report.structured.non_strict = verdict,
            _ => report.structured.json_object = verdict,
        }
        if verdict == TierVerdict::Pass {
            serving_level = Some(*level);
        }
    }

    let reachable = report.structured.strict != TierVerdict::Unprobed
        || report.structured.non_strict != TierVerdict::Unprobed
        || report.structured.json_object != TierVerdict::Unprobed;

    if !aborted_unavailable && reachable {
        // Auto tools.
        if report.attempts < MAX_ATTEMPTS_PER_MODEL {
            if let Ok(client) = fresh_client(llm, model, 0, base_delay) {
                let mut request = ChatRequest::new("", vec![ChatMessage::user(AUTO_TOOL_PROMPT)]);
                request.tools = vec![tiny_tool()];
                request.parallel_tool_calls = Some(false);
                request.tool_choice = Some("auto".to_string());
                request.reasoning_effort = None;
                request.max_tokens = Some(PROBE_MAX_TOKENS);
                let (outcome, _) = call(&client, request, model).await;
                report.attempts += outcome.sends;
                if outcome.error_status == Some(401) {
                    saw_401 = true;
                }
                if let Some(response) = &outcome.response {
                    record_usage(response);
                    report.tools.auto = if tool_call_matches(response) {
                        AutoToolsVerdict::Pass
                    } else {
                        AutoToolsVerdict::Fail
                    };
                } else {
                    report.tools.auto = AutoToolsVerdict::Fail;
                }
            }
        }
        // Forced tools are the fallback when auto fails.
        if !saw_401
            && report.tools.auto == AutoToolsVerdict::Fail
            && report.attempts < MAX_ATTEMPTS_PER_MODEL
        {
            if let Ok(client) = fresh_client(llm, model, 0, base_delay) {
                let mut request = ChatRequest::new("", vec![ChatMessage::user(AUTO_TOOL_PROMPT)]);
                request.tools = vec![tiny_tool()];
                request.parallel_tool_calls = Some(false);
                request.tool_choice = Some("required".to_string());
                request.reasoning_effort = None;
                request.max_tokens = Some(PROBE_MAX_TOKENS);
                let (outcome, _) = call(&client, request, model).await;
                report.attempts += outcome.sends;
                if outcome.error_status == Some(401) {
                    saw_401 = true;
                }
                report.tools.forced = match &outcome.response {
                    Some(response) if response.refusal_reason().is_some() => TierVerdict::FailLoud,
                    Some(response) if tool_call_matches(response) => TierVerdict::Pass,
                    Some(_) => TierVerdict::FailDrop,
                    None => TierVerdict::FailLoud,
                };
                if let Some(response) = &outcome.response {
                    record_usage(response);
                }
            }
        }
        report.structured.forced_tool = report.tools.forced;
        // Effort acceptance (subset recording; never a tier verdict).
        if !saw_401 && report.attempts < MAX_ATTEMPTS_PER_MODEL {
            if let Ok(client) = fresh_client(llm, model, 0, base_delay) {
                let mut request = ChatRequest::new("", vec![ChatMessage::user(EFFORT_PROMPT)]);
                request.reasoning_effort = Some(ReasoningEffort::High);
                request.max_tokens = Some(PROBE_MAX_TOKENS);
                let (outcome, _) = call(&client, request, model).await;
                report.attempts += outcome.sends;
                if outcome.error_status == Some(401) {
                    saw_401 = true;
                }
                if let Some(response) = &outcome.response {
                    record_usage(response);
                    report.effort_ok = vec!["high".to_string()];
                }
            }
        }
        // Text tier, only when no structured tier passed.
        if !saw_401 && serving_level.is_none() && report.attempts < MAX_ATTEMPTS_PER_MODEL {
            if let Ok(client) = fresh_client(llm, model, 0, base_delay) {
                let mut request = ChatRequest::new("", vec![ChatMessage::user(STRUCTURED_PROMPT)]);
                request.reasoning_effort = None;
                request.max_tokens = Some(PROBE_MAX_TOKENS);
                let (outcome, _) = call(&client, request, model).await;
                report.attempts += outcome.sends;
                if outcome.error_status == Some(401) {
                    saw_401 = true;
                }
                if let Some(response) = &outcome.response {
                    record_usage(response);
                }
            }
        }
    }

    report.usage_shape = match usage_seen {
        Some(true) => UsageShape::Reported,
        Some(false) => UsageShape::Absent,
        None => UsageShape::Unprobed,
    };

    if aborted_unavailable || saw_401 || !reachable {
        return ModelRun {
            report,
            row: None,
            key: None,
            unavailable: true,
            tools_unusable: false,
            any_fail_drop: false,
            serving_fail_drop: false,
            structured_fail_loud: false,
        };
    }

    let ladder_level = serving_level.unwrap_or(3);
    report.ladder_level = Some(ladder_level);

    let mut dropped: Vec<String> = Vec::new();
    for verdict in [
        report.structured.strict,
        report.structured.non_strict,
        report.structured.json_object,
    ] {
        if verdict == TierVerdict::FailDrop {
            dropped.push("response_format".to_string());
        }
    }
    let (dropped_params, dropped_count) = sanitise_dropped_params(&dropped);
    report.dropped_params = dropped_params.clone();
    report.dropped_params_dropped = dropped_count as u64;

    let tools_unusable =
        report.tools.auto != AutoToolsVerdict::Pass && report.tools.forced != TierVerdict::Pass;
    let any_fail_drop = [
        report.structured.strict,
        report.structured.non_strict,
        report.structured.json_object,
        report.structured.forced_tool,
    ]
    .contains(&TierVerdict::FailDrop);

    let probed_at = now_rfc3339();
    report.probed_at = Some(probed_at.clone());
    let row = CapabilityRow {
        origin: origin_normalised.to_string(),
        model: model.to_string(),
        structured: report.structured,
        dropped_params,
        ladder_level,
        live_level: ladder_level,
        tools: report.tools,
        effort_ok: report.effort_ok.clone(),
        thinking: ThinkingClass::Unprobed,
        usage_shape: report.usage_shape,
        source: RowSource::Probe,
        probed_at,
        live_bumped_at: None,
        attempts: report.attempts,
        suspect_strikes: 0,
        suspect_first_at: None,
        suspect_last_at: None,
    };
    let serving_fail_drop = ladder_level == 3
        && [
            report.structured.strict,
            report.structured.non_strict,
            report.structured.json_object,
        ]
        .contains(&TierVerdict::FailDrop);
    let structured_fail_loud = ladder_level == 3
        && [
            report.structured.strict,
            report.structured.non_strict,
            report.structured.json_object,
        ]
        .contains(&TierVerdict::FailLoud);
    ModelRun {
        report,
        row: Some(row),
        key: Some(row_key(origin_normalised, model, fingerprint)),
        unavailable: false,
        tools_unusable,
        any_fail_drop,
        serving_fail_drop,
        structured_fail_loud,
    }
}

/// Run the full probe for the configured model(s).
///
/// `engine_in_process` is the CLI-layer extraction of
/// `review.engine == in_process`; the probe is meaningless
/// under the OCI engine and reports a config fault (exit 2, zero
/// sends) there. `base_delay` is the retry backoff base for the
/// per-tier clients (production default; tests pass zero).
pub async fn run_probe(
    llm: &LlmConfig,
    engine_in_process: bool,
    state_dir: &Path,
    record_thinking: Option<ThinkingClass>,
    base_delay: Duration,
) -> ProbeOutcome {
    let mut warnings: Vec<String> = Vec::new();

    let config_fault = !engine_in_process
        || llm
            .model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .is_none()
        || llm
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .is_none()
        || llm.base_url.as_deref().and_then(normalise_origin).is_none()
        || ReqwestChatClient::new(llm, PROBE_TIMEOUT).is_err();
    if config_fault {
        if record_thinking.is_some() {
            warnings.push("no probed row available for thinking deposit".to_string());
        }
        return ProbeOutcome {
            report: ProbeReport {
                diagnostic: Some("config_fault".to_string()),
                capabilities_dropped_rows: 0,
                models: Vec::new(),
                warnings,
            },
            exit_code: 2,
        };
    }

    let origin_normalised =
        normalise_origin(llm.base_url.as_deref().unwrap_or_default()).unwrap_or_default();
    let primary = llm.model.as_deref().unwrap_or_default().trim().to_string();
    let verifier = llm
        .verifier_model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .unwrap_or(primary.as_str())
        .to_string();
    let mut models = vec![primary.clone()];
    if verifier != primary {
        models.push(verifier);
    }
    let fingerprint = key_fingerprint(llm.api_key.as_deref());

    let path = capabilities_path(state_dir);
    let loaded = load_capabilities(&path);
    if let Some(warning) = &loaded.warning {
        warnings.push(warning.clone());
    }
    let mut file = loaded.file.clone();

    let mut runs: Vec<ModelRun> = Vec::new();
    for model in &models {
        let key = row_key(&origin_normalised, model, &fingerprint);
        let prior = file.rows.get(&key);
        runs.push(
            probe_model(
                llm,
                model,
                &origin_normalised,
                &fingerprint,
                prior,
                base_delay,
            )
            .await,
        );
    }

    let mut record_write_failed = false;
    let any_row = runs.iter().any(|run| run.row.is_some());
    if loaded.unknown_schema {
        // Forward-schema protection: never overwrite a newer
        // binary's file with this cache.
        if any_row {
            record_write_failed = true;
            warnings.push(
                "capabilities file belongs to a newer schema; probe results not persisted"
                    .to_string(),
            );
        }
    } else if any_row {
        for run in &runs {
            if let (Some(row), Some(key)) = (&run.row, &run.key) {
                file.apply_probe_row(key.clone(), row.clone());
            }
        }
        if save_capabilities(&path, &file).is_err() {
            record_write_failed = true;
            warnings.push("failed to persist capability rows".to_string());
        }
    }

    // Thinking deposit: writes only into rows this probe just
    // persisted — never into incumbents (a 401-suppressed or
    // otherwise unrowed model keeps its incumbent untouched)
    // and never fabricates provenance for a model without a row.
    // The report may claim the class only for a run whose
    // deposit actually persisted (`deposited_persisted`): a
    // failed or refused deposit save, or a skipped model,
    // leaves the report at Unprobed — an incumbent's older
    // class is never presented as this run's deposit.
    let mut deposited_persisted = vec![false; runs.len()];
    if let Some(class) = record_thinking {
        let mut deposited = false;
        let mut skipped_any = false;
        let mut run_flags: Vec<bool> = Vec::with_capacity(runs.len());
        for run in &runs {
            let mut run_deposited = false;
            if run.row.is_some() {
                if let Some(key) = &run.key {
                    if let Some(row) = file.rows.get_mut(key) {
                        row.thinking = class;
                        run_deposited = true;
                    }
                }
            }
            run_flags.push(run_deposited);
            deposited |= run_deposited;
            skipped_any |= !run_deposited;
        }
        if deposited && (loaded.unknown_schema || save_capabilities(&path, &file).is_err()) {
            record_write_failed = true;
            warnings.push("failed to persist thinking deposit".to_string());
        } else if deposited {
            deposited_persisted = run_flags;
        }
        if skipped_any {
            warnings.push("no probed row available for thinking deposit".to_string());
        }
    }

    let mut exit_code = 0;
    let mut any_unavailable = false;
    let mut any_serving_fail_drop = false;
    let mut any_tools_unusable = false;
    let mut any_structured_fail_loud = false;
    let mut any_fail_drop = false;
    for (run, persisted) in runs.iter_mut().zip(deposited_persisted.iter().copied()) {
        if persisted {
            if let Some(class) = record_thinking {
                run.report.thinking = class;
            }
        }
        any_unavailable |= run.unavailable;
        any_serving_fail_drop |= run.serving_fail_drop;
        any_tools_unusable |= run.tools_unusable;
        any_structured_fail_loud |= run.structured_fail_loud;
        any_fail_drop |= run.any_fail_drop;
        if run.tools_unusable || run.report.ladder_level == Some(3) {
            exit_code = 1;
        }
    }
    // Diagnostic precedence: unavailable and record-write
    // failures name the transport/persist fault; a serving-tier
    // FAIL-DROP names the tier failure; tools_unusable names the
    // tools failure; all_structured_fail_loud names the level-3
    // loud structured failure (an exit-1 path must never
    // render `diagnostic: none`); a higher-tier FAIL-DROP alone
    // is the exit-0 loud warning.
    let mut diagnostic: Option<String> = None;
    if any_unavailable {
        exit_code = 1;
        diagnostic = Some("llm_unavailable".to_string());
    } else if any_serving_fail_drop {
        diagnostic = Some("fail_drop".to_string());
    } else if any_tools_unusable {
        diagnostic = Some("tools_unusable".to_string());
    } else if any_structured_fail_loud {
        diagnostic = Some("all_structured_fail_loud".to_string());
    } else if any_fail_drop {
        diagnostic = Some("fail_drop".to_string());
    }
    if record_write_failed {
        exit_code = 1;
        diagnostic = Some("record_write_failed".to_string());
    }

    ProbeOutcome {
        report: ProbeReport {
            diagnostic,
            capabilities_dropped_rows: loaded.dropped_rows as u64,
            models: runs.into_iter().map(|run| run.report).collect(),
            warnings,
        },
        exit_code,
    }
}
