//! OCI worker-run entrypoint (slice 2/5, #711).
//!
//! `caduceus worker-run` is the container-side engine: it reads
//! the host-written input envelope plus the slice-1 contract
//! env vars, runs [`super::run_engine`] in-process over the
//! read-only mirror checkout, and writes the output envelope
//! to the result path. No shell, no harness, no daemon state:
//! the binary IS the engine (design addendum v3, V2a).
//!
//! Contract env (all required, all fail-loud by name):
//! - `CADUCEUS_INPUT_PATH` — input envelope JSON (slice-3 host
//!   tail writes it to the `/output` mount).
//! - `CADUCEUS_RESULT_PATH` — output envelope destination
//!   (canonical sandbox contract env; see the reserved-name
//!   list in `executor::sandbox_spec`).
//! - `CADUCEUS_REPO_PATH` — bare mirror path for `RepoTools`.
//! - `CADUCEUS_SANDBOX_MODEL` / `CADUCEUS_SANDBOX_BASE_URL` /
//!   `CADUCEUS_SANDBOX_VERIFIER_MODEL` — stanza vars emitted by
//!   slice 1 (#710); verifier absent-or-empty falls back to the
//!   model.
//! - `CADUCEUS_WORKER_LLM_API_KEY` — the dedicated worker key
//!   (same-name `pass_env` leg). The host key
//!   (`CADUCEUS_LLM_API_KEY`) is never read here and never
//!   satisfies the worker slot.
//!
//! C1 ruling (#710, omit-and-disclose): the redaction secret
//! NEVER enters the container in OCI mode, so exact-value
//! tool-result redaction stays host-side and the engine runs
//! with `secret: None`. This is a disclosed parity delta vs
//! the in-process path, pinned in
//! `tests/worker/worker_run_test.rs` and documented for
//! operators in `docs/auto-review.md`. Amendment (#775): the
//! secret-independent credential-pattern layer runs
//! in-container, so credential-shaped values are masked in
//! both modes; the residual delta is exact-value only.
//!
//! Binding semantics: the output envelope echoes the input
//! envelope's `run_id` (the host dispatch identity slice 3
//! verifies against) and `head_sha`. The `run_id` inside the
//! capture record is the engine-minted capture file stem — a
//! distinct identifier, preserved verbatim.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::Utc;
use serde::{Deserialize, Serialize};

use super::prep::PrepBundle;
use super::r#loop::LoopBudgets;
use super::tools::RepoTools;
use super::{run_engine, EngineInputs};
use crate::infra::config::{Config, LlmConfig};
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::llm::client::{ReqwestChatClient, LLM_REQUEST_TIMEOUT};
use crate::repo::mirror::BareMirror;
use crate::review::{ReviewResultV3, REVIEW_SCHEMA_VERSION_V3};
use crate::worktree::GitRunner;

/// Input envelope path env (slice-3 host tail writes the file).
pub const ENV_INPUT_PATH: &str = "CADUCEUS_INPUT_PATH";
/// Output envelope path env (canonical sandbox contract env).
pub const ENV_RESULT_PATH: &str = "CADUCEUS_RESULT_PATH";
/// Bare mirror path env for `RepoTools`.
pub const ENV_REPO_PATH: &str = "CADUCEUS_REPO_PATH";
/// Stanza model var emitted by slice 1.
pub const ENV_MODEL: &str = "CADUCEUS_SANDBOX_MODEL";
/// Stanza gateway base-URL var emitted by slice 1.
pub const ENV_BASE_URL: &str = "CADUCEUS_SANDBOX_BASE_URL";
/// Stanza verifier-model var emitted by slice 1 (optional;
/// falls back to [`ENV_MODEL`]).
pub const ENV_VERIFIER_MODEL: &str = "CADUCEUS_SANDBOX_VERIFIER_MODEL";
/// Dedicated worker LLM key env (same-name `pass_env` leg).
pub const ENV_WORKER_KEY: &str = "CADUCEUS_WORKER_LLM_API_KEY";

fn missing_var(name: &str) -> CaduceusError {
    CaduceusError::Other(format!(
        "worker-run: required environment variable {name} is not set (or is empty)"
    ))
}

/// Voice subset carried by the input envelope: only the
/// forbidden-strings list crosses the container boundary
/// (matrix I3); every other voice setting takes the code
/// default inside the worker, exactly as a fresh daemon
/// config would.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerVoiceWire {
    pub forbidden_strings: Vec<String>,
}

/// Budgets wire form. The engine's `Instant` deadline is
/// never serialized: the envelope carries an optional
/// seconds-from-launch span and the worker rebuilds the
/// `Instant` at launch (checked arithmetic; overflow refuses
/// the envelope instead of panicking — matrix B6).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerBudgetsWire {
    pub max_rounds: u64,
    pub max_calls: u64,
    pub max_tool_bytes: u64,
    pub max_tokens: u64,
    pub diet_retain_keys: u64,
    pub deadline_secs: Option<u64>,
    /// Host-resolved USD posture (CAD-119 parity): the ceiling
    /// and standard-rate cards ride the wire like every other
    /// budget so the worker engine stamps the same USD meta the
    /// trusted-host path would. `None`/empty = governor off —
    /// the worker then stamps zeros exactly as pre-fix envelopes
    /// did (visible, never silently invented host-side). The
    /// `skip_serializing_if`s keep no-posture envelopes
    /// byte-identical to the pre-USD wire, so an older
    /// `deny_unknown_fields` worker image still accepts them;
    /// a posture-bearing envelope requires the matching worker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usd_ceiling_micro: Option<u64>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub usd_rates: std::collections::BTreeMap<String, crate::infra::config::UsdRates>,
    /// PR-H1 execution-only batching switch, host-resolved
    /// like the USD posture: the worker engine must run the
    /// same dispatch the host flag selects. The
    /// `skip_serializing_if` keeps flag-off envelopes
    /// byte-identical to the pre-H1 wire, so an older worker
    /// image still accepts them; a flag-on envelope requires
    /// the matching worker.
    #[serde(default, skip_serializing_if = "is_false")]
    pub tool_batching: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl WorkerBudgetsWire {
    /// Rebuild engine budgets anchored at `now` (worker
    /// launch). Refuses (never panics, never saturates) on
    /// platform-range overflow or a deadline span that
    /// overflows `Instant` checked addition.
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
        Ok(LoopBudgets {
            max_rounds: conv(self.max_rounds, "max_rounds")?,
            max_calls: conv(self.max_calls, "max_calls")?,
            max_tool_bytes: conv(self.max_tool_bytes, "max_tool_bytes")?,
            max_tokens: self.max_tokens,
            diet_retain_keys: conv(self.diet_retain_keys, "diet_retain_keys")?,
            // Lab-only prototype switch (B3): the worker
            // envelope carries no such field, so it stays off.
            coverage_nudge_prototype: false,
            tool_batching: self.tool_batching,
            deadline,
        })
    }
}

/// Host-to-worker input envelope (slice 3 writes it; this
/// slice reads it). `deny_unknown_fields` makes the
/// top-level allowlist exact: a field the worker does not
/// know refuses the run loudly instead of being silently
/// dropped (matrix I2). No credential field exists by
/// construction — the substring sweep in the tests pins that
/// no `*api_key*` / `CADUCEUS_LLM_*` text can ride along.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerInputEnvelope {
    pub prep: PrepBundle,
    pub voice: WorkerVoiceWire,
    /// `None` (absent) and `Some("")` stay distinct on the
    /// wire (matrix I5); the host's empty-instruction
    /// collapse already happened host-side.
    pub instruction: Option<String>,
    pub budgets: WorkerBudgetsWire,
    pub merge_base_sha: String,
    pub head_sha: String,
    /// Resolved model/verifier strings as dispatched by the
    /// host; the worker cross-checks them against the env
    /// resolution and refuses on disagreement (§7.7).
    pub model: String,
    pub verifier_model: String,
    /// Host dispatch identity, echoed onto the output
    /// envelope for slice 3's binding check.
    pub run_id: String,
    /// Host-resolved ladder seeds (#905): effective rung per
    /// dispatched model, derived host-side from persisted
    /// capability rows. `default` + `skip_serializing_if`
    /// keep a no-seed envelope byte-identical to the pre-#905
    /// wire, so an older `deny_unknown_fields` worker still
    /// accepts it; a seed-bearing envelope requires the
    /// matching worker.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub llm_ladder_levels: Vec<(String, u8)>,
}

/// Worker-to-host output envelope. `run_id` + `head_sha`
/// echo the input envelope (the binding slice 3 verifies
/// against the dispatched run); `capture` is the engine's
/// `CaptureRecord` serialized as a JSON value — a typed
/// capture parse is slice 3's F5 intake decision, and the
/// record's own `capture_schema_version` field pins its
/// version inside the passthrough.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerOutputEnvelope {
    pub schema_version: u32,
    pub run_id: String,
    pub head_sha: String,
    pub result: ReviewResultV3,
    pub capture: serde_json::Value,
}

/// Build the worker [`LlmConfig`] from an env snapshot.
///
/// Fail-loud by variable name (matrix L4–L6): a missing or
/// blank model/base-URL/worker-key is a hard error naming
/// the exact `CADUCEUS_SANDBOX_*` / worker-key var — never a
/// silent default and never a fallback to the client-side
/// "not configured" error, which would name the wrong
/// (host-side) variables. The verifier falls back to the
/// model when absent OR blank (slice-1 resolution semantics,
/// matrix L2/L3). `CADUCEUS_LLM_API_KEY` is deliberately
/// never consulted: the host key must not satisfy the
/// worker slot (slice-1 C3 refuses key equality at host
/// load; this side refuses substitution at launch).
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

/// Defense in depth (C5 audit residual): envelope SHAs are
/// host-supplied but cross a serialization boundary, so the
/// worker validates the object-id shape before they reach
/// `RepoTools` argument positions. Full or SHA-256-length
/// lowercase/uppercase hex only.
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

/// Env-vs-envelope coherence (§7.7): the env vars are
/// authoritative for the client config, and the envelope's
/// resolved model strings must agree with the env
/// resolution exactly. Disagreement refuses loudly — it
/// means the host tail and the stanza emission drifted,
/// and running the wrong model silently is worse than not
/// running. Model names are not secrets and are safe to
/// name in the error.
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

/// Seed the worker client's ladder from the envelope's
/// host-resolved levels (#905). Absent/empty seeds nothing:
/// the client walks the ladder in-call exactly as pre-#905
/// workers did.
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

/// One worker-run: read envelope + env, run the engine,
/// write the output envelope. Every refusal names the
/// missing variable/field/path (never a value that could be
/// a credential) so container stderr — the diagnosability
/// surface slice 3's host tail reads — is actionable
/// (#704).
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

    let llm_config = llm_config_from_env(get)?;
    check_model_coherence(&envelope, &llm_config)?;

    let client = ReqwestChatClient::new(&llm_config, LLM_REQUEST_TIMEOUT)?;
    seed_client_from_envelope(&client, &envelope);

    // Voice config: code defaults plus the carried
    // forbidden-strings vec (matrix I3). `test_defaults` is
    // the full-default literal `GitRunner::new` already
    // consumes in production paths; its token ceiling
    // resolves through `review_token_ceiling`'s no-block
    // fallback and it carries no GitHub credential (the
    // mirror is local; see C5 audit).
    let mut voice_cfg = Config::test_defaults(Path::new(&repo_path));
    voice_cfg.comment_forbidden_strings = envelope.voice.forbidden_strings.clone();
    // USD posture transplant: only when the host actually
    // dispatched one, so an absent posture leaves the worker
    // config byte-identical to the pre-fix shape.
    if envelope.budgets.usd_ceiling_micro.is_some() || !envelope.budgets.usd_rates.is_empty() {
        voice_cfg.apply_usd_posture(
            envelope.budgets.usd_ceiling_micro,
            envelope.budgets.usd_rates.clone(),
        );
    }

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
        // C1 omit-and-disclose (#710 ruling): the redaction
        // secret never enters the container; tool-result
        // redaction is host-side only. Pinned by the parity
        // test in tests/worker/worker_run_test.rs.
        secret: None,
        instruction: envelope.instruction.clone(),
        model: envelope.model.clone(),
        verifier_model: envelope.verifier_model.clone(),
        cancel: None,
        use_tools: true,
        budgets,
        started_at: Some(Utc::now()),
        finished_at: None,
        // Prep ran host-side; its timings are host-stamped at
        // envelope intake, never container-reported.
        prep_timings: None,
    };

    let (result, capture) = run_engine(&client, &envelope.prep, &tools, &inputs).await?;

    let output = WorkerOutputEnvelope {
        schema_version: REVIEW_SCHEMA_VERSION_V3,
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
