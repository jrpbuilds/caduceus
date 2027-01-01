//! OCI worker-run entrypoint: `caduceus worker-run` is the
//! container-side engine. It reads the host-written input
//! envelope and contract env vars, runs the engine in-process
//! over the read-only mirror, and writes the output envelope.
//! No shell, harness, or daemon state. The redaction secret
//! never enters the container, so exact-value tool-result
//! redaction stays host-side (credential-pattern masking runs
//! in-container); the output echoes the input `run_id`/`head_sha`.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::Utc;
use serde::{Deserialize, Serialize};

use super::prep::{PrepBundle, PREP_BUNDLE_SCHEMA_VERSION};
use super::r#loop::LoopBudgets;
use super::tools::RepoTools;
use super::{run_engine, EngineInputs};
use crate::infra::config::{Config, LlmConfig};
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::llm::client::{ReqwestChatClient, LLM_REQUEST_TIMEOUT};
use crate::repo::mirror::BareMirror;
use crate::review::gate::GateMode;
use crate::review::{ReviewResult, REVIEW_SCHEMA_VERSION};
use crate::worktree::GitRunner;

pub const ENV_INPUT_PATH: &str = "CADUCEUS_INPUT_PATH";
pub const ENV_RESULT_PATH: &str = "CADUCEUS_RESULT_PATH";
pub const ENV_REPO_PATH: &str = "CADUCEUS_REPO_PATH";
pub const ENV_MODEL: &str = "CADUCEUS_SANDBOX_MODEL";
pub const ENV_BASE_URL: &str = "CADUCEUS_SANDBOX_BASE_URL";
/// Falls back to [`ENV_MODEL`] when absent or empty.
pub const ENV_VERIFIER_MODEL: &str = "CADUCEUS_SANDBOX_VERIFIER_MODEL";
/// Dedicated worker key env; host key never satisfies this slot.
pub const ENV_WORKER_KEY: &str = "CADUCEUS_WORKER_LLM_API_KEY";

fn missing_var(name: &str) -> CaduceusError {
    CaduceusError::Other(format!(
        "worker-run: required environment variable {name} is not set (or is empty)"
    ))
}

/// Voice subset carried by the input envelope: only the
/// forbidden-strings list crosses the container boundary;
/// every other voice setting takes the code default in-worker.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerVoiceWire {
    pub forbidden_strings: Vec<String>,
}

/// Budgets wire form: the `Instant` deadline is never serialized;
/// the envelope carries a seconds-from-launch span the worker
/// rebuilds at launch (overflow refuses, never panics).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerBudgetsWire {
    pub max_rounds: u64,
    pub max_calls: u64,
    pub max_tool_bytes: u64,
    pub max_tokens: u64,
    /// Optional per-send prompt-token limit override; absent uses
    /// `DEFAULT_MAX_PROMPT_TOKENS`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_prompt_tokens: Option<u64>,
    pub diet_retain_keys: u64,
    /// Optional override for the cumulative verbatim tool-result byte
    /// budget; absent derives the bucket default from `diet_retain_keys`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diet_retain_bytes: Option<u64>,
    pub deadline_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_token_ceiling: Option<u64>,
    /// Host-resolved USD posture: absent = governor off (worker
    /// stamps zeros, as pre-existing envelopes did). A posture-
    /// bearing envelope requires the matching worker; the
    /// `skip_serializing_if`s keep no-posture envelopes wire-identical.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usd_ceiling_micro: Option<u64>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub usd_rates: std::collections::BTreeMap<String, crate::infra::config::UsdRates>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub usd_pricing_lookup: bool,
    /// Host-resolved batching switch: the worker runs the dispatch
    /// the host flag selects. Flag-off envelopes stay byte-identical
    /// to the pre-existing wire; flag-on requires the matching worker.
    #[serde(default, skip_serializing_if = "is_false")]
    pub tool_batching: bool,
    /// Host-resolved coverage posture: token-keyed
    /// inventory nudges and the saturation clean-exit guard.
    /// Flag-off envelopes stay byte-identical to the
    /// pre-existing wire; flag-on requires the matching worker.
    #[serde(default, skip_serializing_if = "is_false")]
    pub coverage_token_nudge: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub saturation_clean_exit_guard: bool,
    /// Host-resolved gate mode. Absent = `severity_verdict` (the
    /// default), so default envelopes stay wire-identical; a
    /// mode-bearing envelope requires the matching worker, which
    /// refuses unknown values rather than gating blind.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "crate::infra::config::de_reject_null"
    )]
    pub gate_mode: Option<String>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl WorkerBudgetsWire {
    /// Rebuild engine budgets anchored at `now`; refuses (never
    /// panics/saturates) on overflow.
    pub fn rebuild(&self, now: Instant) -> CaduceusResult<LoopBudgets> {
        let conv = |value: u64, field: &str| -> CaduceusResult<usize> {
            usize::try_from(value).map_err(|_| {
                CaduceusError::Other(format!(
                    "worker-run: budgets.{field} value {value} exceeds the platform range; refusing envelope"
                ))
            })
        };
        let deadline = match self.deadline_secs {
            None => None,
            Some(secs) => Some(now.checked_add(Duration::from_secs(secs)).ok_or_else(|| {
                CaduceusError::Other(format!(
                    "worker-run: budgets.deadline_secs {secs} overflows the run deadline; refusing envelope"
                ))
            })?),
        };
        let diet_retain_keys = conv(self.diet_retain_keys, "diet_retain_keys")?;
        let diet_retain_bytes = match self.diet_retain_bytes {
            Some(value) => conv(value, "diet_retain_bytes")?,
            None => crate::review::engine::r#loop::diet_retain_bytes_for_keys(diet_retain_keys),
        };
        Ok(LoopBudgets {
            max_rounds: conv(self.max_rounds, "max_rounds")?,
            max_calls: conv(self.max_calls, "max_calls")?,
            max_tool_bytes: conv(self.max_tool_bytes, "max_tool_bytes")?,
            max_tokens: self.max_tokens,
            max_prompt_tokens: self
                .max_prompt_tokens
                .unwrap_or(crate::review::engine::finder::DEFAULT_MAX_PROMPT_TOKENS),
            diet_retain_keys,
            diet_retain_bytes,
            coverage_token_nudge: self.coverage_token_nudge,
            saturation_clean_exit_guard: self.saturation_clean_exit_guard,
            tool_batching: self.tool_batching,
            deadline,
        })
    }

    /// Resolve the host gate mode: absent = `severity_verdict`;
    /// any other value outside the closed set refuses the envelope.
    pub fn gate_mode(&self) -> CaduceusResult<GateMode> {
        match self.gate_mode.as_deref() {
            None => Ok(GateMode::SeverityVerdict),
            Some(value) => GateMode::parse_wire(value).ok_or_else(|| {
                CaduceusError::Other(format!(
                    "worker-run: budgets.gate_mode {value:?} is outside the closed set; \
                     refusing envelope"
                ))
            }),
        }
    }
}

/// Host-to-worker input envelope. `deny_unknown_fields` makes the
/// allowlist exact: unknown fields refuse loudly. No credential field.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerInputEnvelope {
    pub prep: PrepBundle,
    pub voice: WorkerVoiceWire,
    /// `None` (absent) and `Some("")` stay distinct on the wire;
    /// the host's empty-instruction collapse already happened host-side.
    pub instruction: Option<String>,
    pub budgets: WorkerBudgetsWire,
    pub merge_base_sha: String,
    pub head_sha: String,
    /// Resolved model/verifier strings as dispatched by the host;
    /// cross-checked against env resolution, refusal on disagreement.
    pub model: String,
    pub verifier_model: String,
    /// Host dispatch identity, echoed onto the output envelope.
    pub run_id: String,
    /// Host-resolved ladder seeds (effective rung per model).
    /// Empty keeps the envelope byte-identical to the pre-seed wire;
    /// a seed-bearing envelope requires the matching worker.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub llm_ladder_levels: Vec<(String, u8)>,
}

/// Worker-to-host output envelope: `run_id` + `head_sha` echo the
/// input (host binding check); `capture` is the engine's capture
/// record as a JSON value, version-pinned by its own field.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerOutputEnvelope {
    pub schema_version: u32,
    pub run_id: String,
    pub head_sha: String,
    pub result: ReviewResult,
    pub capture: serde_json::Value,
}

/// Build the worker `LlmConfig` from an env snapshot, fail-loud by
/// variable name (missing/blank model, base URL, or key names the
/// exact var; never a silent default, and never the client-side
/// not-configured error naming the wrong vars). The verifier falls
/// back to the model when absent/blank; host key never fills this slot.
pub fn llm_config_from_env(get: &dyn Fn(&str) -> Option<String>) -> CaduceusResult<LlmConfig> {
    let present = |name: &str| -> Option<String> {
        get(name)
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
    };
    let model = present(ENV_MODEL).ok_or_else(|| missing_var(ENV_MODEL))?;
    let base_url = present(ENV_BASE_URL).ok_or_else(|| missing_var(ENV_BASE_URL))?;
    let verifier_model = present(ENV_VERIFIER_MODEL).unwrap_or_else(|| model.clone());
    let api_key = present(ENV_WORKER_KEY).ok_or_else(|| missing_var(ENV_WORKER_KEY))?;
    Ok(LlmConfig {
        base_url: Some(base_url),
        model: Some(model),
        verifier_model: Some(verifier_model),
        api_key: Some(api_key),
    })
}

/// Envelope SHAs cross a serialization boundary from the host, so
/// validate object-id shape before `RepoTools` use: 40/64 hex.
fn sha_shape_ok(sha: &str) -> bool {
    (sha.len() == 40 || sha.len() == 64) && sha.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn check_sha_shape(field: &str, sha: &str) -> CaduceusResult<()> {
    if sha_shape_ok(sha) {
        Ok(())
    } else {
        Err(CaduceusError::Other(format!(
            "worker-run: envelope field {field} is not a 40- or 64-char hex object id; refusing envelope"
        )))
    }
}

/// Env-vs-envelope coherence: env vars are authoritative for client
/// config, and envelope model strings must agree exactly — running
/// the wrong model silently is worse than refusing.
fn check_model_coherence(envelope: &WorkerInputEnvelope, cfg: &LlmConfig) -> CaduceusResult<()> {
    let env_model = cfg.model.as_deref().unwrap_or_default();
    if envelope.model != env_model {
        Err(CaduceusError::Other(format!(
            "worker-run: envelope model {:?} does not match {ENV_MODEL} resolution {:?}; refusing envelope",
            envelope.model, env_model
        )))
    } else {
        let env_verifier = cfg.verifier_model.as_deref().unwrap_or_default();
        if envelope.verifier_model != env_verifier {
            Err(CaduceusError::Other(format!(
                "worker-run: envelope verifier_model {:?} does not match {ENV_VERIFIER_MODEL} resolution {:?}; refusing envelope",
                envelope.verifier_model, env_verifier
            )))
        } else {
            Ok(())
        }
    }
}

/// Seed the client ladder from envelope levels. Absent/empty seeds
/// nothing; the client walks the ladder in-call.
pub fn seed_client_from_envelope(client: &ReqwestChatClient, envelope: &WorkerInputEnvelope) {
    for (model, level) in &envelope.llm_ladder_levels {
        client.seed_model_level(model, *level);
    }
}

fn required_path_env(get: &dyn Fn(&str) -> Option<String>, name: &str) -> CaduceusResult<PathBuf> {
    match get(name)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
    {
        Some(value) => Ok(PathBuf::from(value)),
        None => Err(missing_var(name)),
    }
}

/// Read envelope + env, run the engine, write the output envelope.
/// Every refusal names the missing variable/field/path, never a
/// credential-shaped value, so container stderr stays actionable.
pub async fn run_worker_run() -> CaduceusResult<()> {
    let get = |name: &str| std::env::var(name).ok();
    run_worker_run_with(&get).await
}

async fn run_worker_run_with(get: &dyn Fn(&str) -> Option<String>) -> CaduceusResult<()> {
    let input_path = required_path_env(get, ENV_INPUT_PATH)?;
    let result_path = required_path_env(get, ENV_RESULT_PATH)?;
    let repo_path = required_path_env(get, ENV_REPO_PATH)?;

    let text = tokio::fs::read_to_string(&input_path)
        .await
        .map_err(|err| {
            CaduceusError::Other(format!(
                "worker-run: cannot read input envelope at {ENV_INPUT_PATH}={}: {err}",
                input_path.display()
            ))
        })?;
    let envelope: WorkerInputEnvelope = serde_json::from_str(&text).map_err(|err| {
        CaduceusError::Other(format!(
            "worker-run: invalid input envelope at {}: {err}",
            input_path.display()
        ))
    })?;

    check_sha_shape("merge_base_sha", &envelope.merge_base_sha)?;
    check_sha_shape("head_sha", &envelope.head_sha)?;
    if envelope.prep.schema_version != PREP_BUNDLE_SCHEMA_VERSION {
        return Err(CaduceusError::Other(format!(
            "worker-run: prep bundle schema_version {} is not the supported {}",
            envelope.prep.schema_version, PREP_BUNDLE_SCHEMA_VERSION
        )));
    }

    let llm_config = llm_config_from_env(get)?;
    check_model_coherence(&envelope, &llm_config)?;
    let gate_mode = envelope.budgets.gate_mode()?;

    let client = ReqwestChatClient::new(&llm_config, LLM_REQUEST_TIMEOUT)?;
    seed_client_from_envelope(&client, &envelope);

    let mut voice_cfg = Config::test_defaults(Path::new(&repo_path));
    voice_cfg.comment_forbidden_strings = envelope.voice.forbidden_strings.clone();
    if let Some(ceiling) = envelope.budgets.review_token_ceiling {
        if ceiling == 0 {
            return Err(CaduceusError::Other(
                "worker-run: budgets.review_token_ceiling must be positive; refusing envelope"
                    .to_string(),
            ));
        }
        voice_cfg.apply_token_ceiling(ceiling);
    }
    // Transplant USD posture only when the host dispatched one, so
    // an absent posture leaves the worker config unchanged.
    if envelope.budgets.usd_ceiling_micro.is_some()
        || !envelope.budgets.usd_rates.is_empty()
        || envelope.budgets.usd_pricing_lookup
    {
        voice_cfg.apply_usd_posture(
            envelope.budgets.usd_ceiling_micro,
            envelope.budgets.usd_rates.clone(),
            envelope.budgets.usd_pricing_lookup,
        );
    }
    // Gate-mode parity: the worker always applies the host-resolved
    // mode so worker authority is independent of Config::test_defaults.
    voice_cfg.apply_gate_mode(gate_mode);

    let budgets = envelope.budgets.rebuild(Instant::now())?;

    let mirror = BareMirror::new(
        repo_path.clone(),
        String::new(),
        envelope.prep.target.repository.clone(),
    );
    let tools = RepoTools::new(
        mirror,
        GitRunner::new(&voice_cfg),
        &envelope.merge_base_sha,
        &envelope.head_sha,
    )
    .await?;

    let inputs = EngineInputs {
        voice_cfg: &voice_cfg,
        // The redaction secret never enters the container; exact-value
        // redaction is host-side only.
        secret: None,
        instruction: envelope.instruction.clone(),
        model: envelope.model.clone(),
        verifier_model: envelope.verifier_model.clone(),
        cancel: None,
        use_tools: true,
        budgets,
        coverage_nudge_prototype: false,
        started_at: Some(Utc::now()),
        finished_at: None,
        // Prep ran host-side; timings are host-stamped at intake.
        prep_timings: None,
    };

    let (result, capture) = run_engine(&client, &envelope.prep, &tools, &inputs).await?;

    let output = WorkerOutputEnvelope {
        schema_version: REVIEW_SCHEMA_VERSION,
        run_id: envelope.run_id.clone(),
        head_sha: envelope.head_sha.clone(),
        result,
        capture: serde_json::to_value(&capture)?,
    };
    let body = serde_json::to_string(&output)?;
    tokio::fs::write(&result_path, body).await.map_err(|err| {
        CaduceusError::Other(format!(
            "worker-run: cannot write result envelope at {ENV_RESULT_PATH}={}: {err}",
            result_path.display()
        ))
    })?;
    Ok(())
}
