//! OCI worker-run slice (#711): input/output envelope pins
//! (I/B matrix cases), env-adapter pins (L cases), the C1
//! omit-and-disclose parity pin, and binary smokes (W cases)
//! for `caduceus worker-run`.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use caduceus::config::Config;
use caduceus::infra::error::CaduceusResult;
use caduceus::llm::client::ChatClient;
use caduceus::llm::types::{ChatRequest, ChatResponse, ToolCall};
use caduceus::repo::mirror::BareMirror;
use caduceus::review::engine::capture::CAPTURE_SCHEMA_VERSION;
use caduceus::review::engine::prep::{ChangedFile, PrepBundle, PREP_BUNDLE_SCHEMA_VERSION};
use caduceus::review::engine::tools::RepoTools;
use caduceus::review::engine::worker_run::{
    llm_config_from_env, WorkerBudgetsWire, WorkerInputEnvelope, WorkerOutputEnvelope,
    WorkerVoiceWire, ENV_BASE_URL, ENV_MODEL, ENV_VERIFIER_MODEL, ENV_WORKER_KEY,
};
use caduceus::review::engine::{run_engine, EngineInputs};
use caduceus::review::{RepositoryId, ReviewTarget, REVIEW_SCHEMA_VERSION_V3};
use caduceus::worktree::GitRunner;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::tempdir;

const SHA_A: &str = "0123456789abcdef0123456789abcdef01234567";
const SHA_B: &str = "fedcba9876543210fedcba9876543210fedcba98";
const SECRET: &str = "sk-test-SECRET-DO-NOT-LEAK-12345";
/// Unshaped exact value: no credential pattern matches it, so
/// only the value layer can redact it — and only when it is
/// the engine secret. Pins the residual C1 delta (#775).
const PLAIN_MARKER: &str = "plain-host-value-canary-9876";
const DIFF: &str = "--- a/code.txt\n+++ b/code.txt\n@@ -1,2 +1,3 @@\n line one\n+sk-test-SECRET-DO-NOT-LEAK-12345\n line three\n";

fn budgets_wire() -> WorkerBudgetsWire {
    WorkerBudgetsWire {
        max_rounds: 40,
        max_calls: 120,
        max_tool_bytes: 2_000_000,
        max_tokens: 5_000_000,
        diet_retain_keys: 8,
        deadline_secs: Some(3600),
        usd_ceiling_micro: None,
        usd_rates: Default::default(),
        tool_batching: false,
    }
}

fn prep_fixture() -> PrepBundle {
    PrepBundle {
        schema_version: PREP_BUNDLE_SCHEMA_VERSION,
        target: ReviewTarget {
            repository: RepositoryId {
                owner: "octo".to_string(),
                repo: "demo".to_string(),
            },
            pull_request: 7,
            head_sha: SHA_B.to_string(),
            base_sha: SHA_A.to_string(),
            base_ref: "main".to_string(),
            merge_base: SHA_A.to_string(),
        },
        pr_title: "fixture title".to_string(),
        pr_body: String::new(),
        discussion: String::new(),
        changed_files: vec![ChangedFile {
            path: "code.txt".to_string(),
            orig_path: None,
            status: 'M',
            diff: DIFF.to_string(),
            added_lines: vec![],
        }],
        skipped_files: vec![],
        prior_findings: vec![],
    }
}

fn envelope_fixture() -> WorkerInputEnvelope {
    WorkerInputEnvelope {
        prep: prep_fixture(),
        voice: WorkerVoiceWire {
            forbidden_strings: vec!["never say this".to_string()],
        },
        instruction: None,
        budgets: budgets_wire(),
        merge_base_sha: SHA_A.to_string(),
        head_sha: SHA_B.to_string(),
        model: "fixture-model".to_string(),
        verifier_model: "fixture-verifier".to_string(),
        run_id: "dispatch-run-1".to_string(),
    }
}

fn env_snapshot(pairs: &[(&str, &str)]) -> HashMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

// ---------- env adapter (L cases) ----------

#[test]
fn adapter_all_set_is_field_equal() {
    let env = env_snapshot(&[
        (ENV_MODEL, "m1"),
        (ENV_BASE_URL, "http://127.0.0.1:9/v1"),
        (ENV_VERIFIER_MODEL, "v1"),
        (ENV_WORKER_KEY, "wk-1"),
    ]);
    let cfg = llm_config_from_env(&|k| env.get(k).cloned()).expect("adapter");
    assert_eq!(cfg.model.as_deref(), Some("m1"));
    assert_eq!(cfg.base_url.as_deref(), Some("http://127.0.0.1:9/v1"));
    assert_eq!(cfg.verifier_model.as_deref(), Some("v1"));
    assert_eq!(cfg.api_key.as_deref(), Some("wk-1"));
}

#[test]
fn adapter_verifier_absent_falls_back_to_model() {
    let env = env_snapshot(&[
        (ENV_MODEL, "m1"),
        (ENV_BASE_URL, "http://127.0.0.1:9/v1"),
        (ENV_WORKER_KEY, "wk-1"),
    ]);
    let cfg = llm_config_from_env(&|k| env.get(k).cloned()).expect("adapter");
    assert_eq!(cfg.verifier_model.as_deref(), Some("m1"));
}

#[test]
fn adapter_verifier_blank_falls_back_to_model() {
    for blank in ["", "   "] {
        let env = env_snapshot(&[
            (ENV_MODEL, "m1"),
            (ENV_BASE_URL, "http://127.0.0.1:9/v1"),
            (ENV_VERIFIER_MODEL, blank),
            (ENV_WORKER_KEY, "wk-1"),
        ]);
        let cfg = llm_config_from_env(&|k| env.get(k).cloned()).expect("adapter");
        assert_eq!(cfg.verifier_model.as_deref(), Some("m1"), "blank={blank:?}");
    }
}

#[test]
fn adapter_missing_model_names_sandbox_var() {
    let env = env_snapshot(&[
        (ENV_BASE_URL, "http://127.0.0.1:9/v1"),
        (ENV_WORKER_KEY, "wk-1"),
    ]);
    let err = llm_config_from_env(&|k| env.get(k).cloned()).expect_err("must refuse");
    assert!(err.to_string().contains(ENV_MODEL), "err: {err}");
}

#[test]
fn adapter_missing_base_url_names_sandbox_var() {
    let env = env_snapshot(&[(ENV_MODEL, "m1"), (ENV_WORKER_KEY, "wk-1")]);
    let err = llm_config_from_env(&|k| env.get(k).cloned()).expect_err("must refuse");
    assert!(err.to_string().contains(ENV_BASE_URL), "err: {err}");
}

#[test]
fn adapter_host_key_never_satisfies_worker_slot() {
    // Poison host key present, worker key absent: refuse
    // naming the worker var, and never echo the host value.
    let env = env_snapshot(&[
        (ENV_MODEL, "m1"),
        (ENV_BASE_URL, "http://127.0.0.1:9/v1"),
        ("CADUCEUS_LLM_API_KEY", "host-secret-poison"),
    ]);
    let err = llm_config_from_env(&|k| env.get(k).cloned()).expect_err("must refuse");
    let text = err.to_string();
    assert!(text.contains(ENV_WORKER_KEY), "err: {text}");
    assert!(!text.contains("host-secret-poison"), "err leaked host key");
}

#[test]
fn adapter_blank_model_is_refused() {
    let env = env_snapshot(&[
        (ENV_MODEL, "  "),
        (ENV_BASE_URL, "http://127.0.0.1:9/v1"),
        (ENV_WORKER_KEY, "wk-1"),
    ]);
    let err = llm_config_from_env(&|k| env.get(k).cloned()).expect_err("must refuse");
    assert!(err.to_string().contains(ENV_MODEL), "err: {err}");
}

#[test]
fn adapter_key_never_appears_in_debug() {
    let env = env_snapshot(&[
        (ENV_MODEL, "m1"),
        (ENV_BASE_URL, "http://127.0.0.1:9/v1"),
        (ENV_WORKER_KEY, "wk-super-secret-value"),
    ]);
    let cfg = llm_config_from_env(&|k| env.get(k).cloned()).expect("adapter");
    assert!(
        !format!("{cfg:?}").contains("wk-super-secret-value"),
        "Debug leaked the worker key"
    );
}

// ---------- budgets wire (B cases) ----------

#[test]
fn budgets_rebuild_converts_fields_and_zero_tokens() {
    let wire = WorkerBudgetsWire {
        max_tokens: 0,
        ..budgets_wire()
    };
    let budgets = wire.rebuild(Instant::now()).expect("rebuild");
    assert_eq!(budgets.max_rounds, 40);
    assert_eq!(budgets.max_calls, 120);
    assert_eq!(budgets.max_tool_bytes, 2_000_000);
    assert_eq!(budgets.max_tokens, 0);
    assert_eq!(budgets.diet_retain_keys, 8);
}

#[test]
fn budgets_deadline_rebuild_window() {
    let t0 = Instant::now();
    let budgets = budgets_wire().rebuild(t0).expect("rebuild");
    let t1 = Instant::now();
    let deadline = budgets.deadline.expect("deadline present");
    assert!(deadline >= t0 + Duration::from_secs(3599));
    assert!(deadline <= t1 + Duration::from_secs(3600));
}

#[test]
fn budgets_none_deadline_stays_none() {
    let wire = WorkerBudgetsWire {
        deadline_secs: None,
        ..budgets_wire()
    };
    let budgets = wire.rebuild(Instant::now()).expect("rebuild");
    assert!(budgets.deadline.is_none());
}

#[test]
fn budgets_zero_deadline_is_immediate_not_panic() {
    let wire = WorkerBudgetsWire {
        deadline_secs: Some(0),
        ..budgets_wire()
    };
    let before = Instant::now();
    let budgets = wire.rebuild(before).expect("rebuild");
    let deadline = budgets.deadline.expect("deadline present");
    assert!(deadline <= Instant::now() + Duration::from_millis(50));
}

#[test]
fn budgets_huge_deadline_refuses_envelope() {
    let wire = WorkerBudgetsWire {
        deadline_secs: Some(u64::MAX),
        ..budgets_wire()
    };
    let err = wire.rebuild(Instant::now()).expect_err("must refuse");
    assert!(err.to_string().contains("deadline_secs"), "err: {err}");
}

#[test]
fn budgets_negative_and_missing_fields_refuse_deserialize() {
    let negative = r#"{"max_rounds":-1,"max_calls":1,"max_tool_bytes":1,"max_tokens":0,"diet_retain_keys":1,"deadline_secs":null}"#;
    assert!(serde_json::from_str::<WorkerBudgetsWire>(negative).is_err());
    let missing = r#"{"max_rounds":1,"max_tool_bytes":1,"max_tokens":0,"diet_retain_keys":1,"deadline_secs":null}"#;
    assert!(serde_json::from_str::<WorkerBudgetsWire>(missing).is_err());
    // deadline_secs is optional on the wire: a missing key
    // deserializes as None, exactly like an explicit null
    // (serde Option semantics). The required scalars above
    // are the ones that refuse when absent.
    let missing_deadline =
        r#"{"max_rounds":1,"max_calls":1,"max_tool_bytes":1,"max_tokens":0,"diet_retain_keys":1}"#;
    let parsed: WorkerBudgetsWire =
        serde_json::from_str(missing_deadline).expect("missing deadline_secs parses as None");
    assert_eq!(parsed.deadline_secs, None);
}

// ---------- input envelope (I cases) ----------

#[test]
fn envelope_prep_round_trip_eq() {
    let fixture = envelope_fixture();
    let text = serde_json::to_string(&fixture).expect("serialize");
    let back: WorkerInputEnvelope = serde_json::from_str(&text).expect("deserialize");
    assert_eq!(back, fixture);
    assert_eq!(back.prep, fixture.prep);
}

#[test]
fn envelope_top_level_allowlist_and_no_credential_text() {
    let fixture = envelope_fixture();
    let text = serde_json::to_string(&fixture).expect("serialize");
    let value: serde_json::Value = serde_json::from_str(&text).expect("value");
    let keys: std::collections::BTreeSet<&str> = value
        .as_object()
        .expect("object")
        .keys()
        .map(String::as_str)
        .collect();
    let expected: std::collections::BTreeSet<&str> = [
        "prep",
        "voice",
        "instruction",
        "budgets",
        "merge_base_sha",
        "head_sha",
        "model",
        "verifier_model",
        "run_id",
    ]
    .into_iter()
    .collect();
    assert_eq!(keys, expected);
    let lowered = text.to_lowercase();
    assert!(!lowered.contains("api_key"), "credential text in envelope");
    assert!(!text.contains("CADUCEUS_LLM"), "host env text in envelope");

    // An unknown top-level field refuses, loudly.
    let mut tampered: serde_json::Value = serde_json::from_str(&text).expect("value");
    tampered
        .as_object_mut()
        .expect("object")
        .insert("api_key".to_string(), serde_json::json!("sk-x"));
    let tampered_text = serde_json::to_string(&tampered).expect("serialize");
    assert!(serde_json::from_str::<WorkerInputEnvelope>(&tampered_text).is_err());
}

#[test]
fn envelope_voice_and_instruction_round_trip() {
    let mut fixture = envelope_fixture();
    let text = serde_json::to_string(&fixture).expect("serialize");
    let back: WorkerInputEnvelope = serde_json::from_str(&text).expect("deserialize");
    assert_eq!(back.voice.forbidden_strings, vec!["never say this"]);
    assert_eq!(back.instruction, None);

    // Some("") stays distinct from None on the wire (I5).
    fixture.instruction = Some(String::new());
    let text_empty = serde_json::to_string(&fixture).expect("serialize");
    assert_ne!(text_empty, text);
    let back_empty: WorkerInputEnvelope = serde_json::from_str(&text_empty).expect("deserialize");
    assert_eq!(back_empty.instruction, Some(String::new()));
}

// ---------- git-backed fixtures ----------

fn run_command(cmd: &mut Command) {
    cmd.env_remove("GIT_CONFIG_GLOBAL")
        .env_remove("GIT_CONFIG_SYSTEM")
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_KEY_0")
        .env_remove("GIT_CONFIG_VALUE_0");
    let output = cmd.output().expect("spawn command");
    if !output.status.success() {
        panic!(
            "command {:?} failed: status={:?}\nstdout={}\nstderr={}",
            cmd,
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

fn commit_all(dir: &Path, message: &str) -> String {
    run_command(Command::new("git").current_dir(dir).args(["add", "-A"]));
    run_command(Command::new("git").current_dir(dir).args([
        "-c",
        "user.name=Test",
        "-c",
        "user.email=t@t",
        "-c",
        "user.useConfigOnly=true",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-q",
        "-m",
        message,
    ]));
    let output = Command::new("git")
        .current_dir(dir)
        .args(["rev-parse", "HEAD"])
        .output()
        .expect("rev-parse");
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// `(bare_dir, base_sha, head_sha)`: `code.txt` gains the
/// SECRET line between base and head (matches `DIFF`).
fn init_v2_remote(root: &Path) -> (PathBuf, String, String) {
    let work = root.join("work");
    std::fs::create_dir_all(&work).expect("mkdir work");
    run_command(
        Command::new("git")
            .current_dir(&work)
            .args(["init", "-q", "-b", "main"]),
    );
    std::fs::write(work.join("code.txt"), "line one\nline three\n").expect("write base");
    let base = commit_all(&work, "base");
    std::fs::write(
        work.join("code.txt"),
        format!("line one\n{SECRET}\n{PLAIN_MARKER}\nline three\n"),
    )
    .expect("write head");
    let head = commit_all(&work, "head");
    let bare = root.join("remote.git");
    run_command(Command::new("git").args([
        "clone",
        "--bare",
        "-q",
        &work.to_string_lossy(),
        &bare.to_string_lossy(),
    ]));
    (bare, base, head)
}

fn real_envelope(base: &str, head: &str) -> WorkerInputEnvelope {
    let mut envelope = envelope_fixture();
    envelope.prep.target.base_sha = base.to_string();
    envelope.prep.target.head_sha = head.to_string();
    envelope.prep.target.merge_base = base.to_string();
    envelope.merge_base_sha = base.to_string();
    envelope.head_sha = head.to_string();
    envelope
}

async fn real_tools(root: &Path, bare: &Path, base: &str, head: &str) -> (RepoTools, Config) {
    let mut cfg = Config::test_defaults(root);
    cfg.git_timeout_seconds = 30;
    let mirror = BareMirror::new(
        bare.to_path_buf(),
        String::new(),
        RepositoryId {
            owner: "octo".to_string(),
            repo: "demo".to_string(),
        },
    );
    let tools = RepoTools::new(mirror, GitRunner::new(&cfg), base, head)
        .await
        .expect("RepoTools::new");
    (tools, cfg)
}

// ---------- C1 parity pin ----------

struct ScriptedClient {
    calls: Arc<Mutex<Vec<ChatRequest>>>,
}

impl ChatClient for ScriptedClient {
    fn complete(
        &self,
        request: ChatRequest,
        _cancel: Option<CancellationToken>,
    ) -> Pin<Box<dyn Future<Output = CaduceusResult<ChatResponse>> + Send + '_>> {
        let calls = self.calls.clone();
        Box::pin(async move {
            let index = {
                let mut guard = calls.lock().expect("calls lock");
                guard.push(request);
                guard.len() - 1
            };
            Ok(if index == 0 {
                ChatResponse {
                    content: None,
                    tool_calls: vec![ToolCall {
                        id: "call-1".to_string(),
                        name: "read_file".to_string(),
                        arguments: "{\"path\":\"code.txt\"}".to_string(),
                    }],
                    usage: None,
                    model: "fixture-model".to_string(),
                    finish_reason: Some("tool_calls".to_string()),
                    raw_message: None,
                    http_attempts: 0,
                    retry_sleep_ms: 0,
                }
            } else {
                ChatResponse {
                    content: Some("{\"findings\":[]}".to_string()),
                    tool_calls: vec![],
                    usage: None,
                    model: "fixture-model".to_string(),
                    finish_reason: Some("stop".to_string()),
                    raw_message: None,
                    http_attempts: 0,
                    retry_sleep_ms: 0,
                }
            })
        })
    }
}

fn tool_messages_contain_secret(calls: &[ChatRequest], secret: &str) -> bool {
    calls.iter().flat_map(|req| &req.messages).any(|message| {
        let value = serde_json::to_value(message).expect("message value");
        value.get("role").and_then(|v| v.as_str()) == Some("tool")
            && value
                .get("content")
                .and_then(|v| v.as_str())
                .is_some_and(|content| content.contains(secret))
    })
}

/// C1 omit-and-disclose parity pin (#710 ruling, as amended
/// by #775): the exact-value layer redacts the engine secret
/// only when one is present (host-shaped), never worker-side
/// (`secret: None`); the secret-independent pattern layer
/// masks credential-shaped values in BOTH modes. The plain
/// (unshaped) marker pins the residual delta: visible
/// worker-side, redacted host-side when it is the secret.
/// This test fails if any layer silently changes.
#[tokio::test]
async fn c1_secret_omit_parity_delta() {
    let root = tempdir("worker-run-c1");
    let (bare, base, head) = init_v2_remote(&root);
    let envelope = real_envelope(&base, &head);
    let (tools, cfg) = real_tools(&root, &bare, &base, &head).await;
    let budgets = budgets_wire()
        .rebuild(Instant::now() + Duration::from_secs(5))
        .expect("budgets");

    for (label, secret, expect_shaped, expect_plain) in [
        ("host-shaped-secret", Some(SECRET.to_string()), false, true),
        (
            "host-plain-secret",
            Some(PLAIN_MARKER.to_string()),
            false,
            false,
        ),
        ("worker-shaped", None, false, true),
    ] {
        let client = ScriptedClient {
            calls: Arc::new(Mutex::new(Vec::new())),
        };
        let inputs = EngineInputs {
            voice_cfg: &cfg,
            secret,
            instruction: None,
            model: "fixture-model".to_string(),
            verifier_model: "fixture-verifier".to_string(),
            cancel: None,
            use_tools: true,
            budgets,
            started_at: Some(chrono::Utc::now()),
            finished_at: None,
            prep_timings: None,
        };
        run_engine(&client, &envelope.prep, &tools, &inputs)
            .await
            .expect("engine run");
        let calls = client.calls.lock().expect("calls lock");
        assert!(
            calls.len() >= 2,
            "{label}: expected finder tool round-trip, saw {} calls",
            calls.len()
        );
        assert_eq!(
            tool_messages_contain_secret(&calls, SECRET),
            expect_shaped,
            "{label}: shaped-secret visibility regressed"
        );
        assert_eq!(
            tool_messages_contain_secret(&calls, PLAIN_MARKER),
            expect_plain,
            "{label}: plain-secret (C1 value-layer delta) visibility regressed"
        );
    }
}

// ---------- binary smokes (W cases) ----------

async fn mount_empty_findings(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "model": "fixture-model",
            "choices": [{
                "message": {"role": "assistant", "content": "{\"findings\":[]}"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 11, "completion_tokens": 7, "total_tokens": 18}
        })))
        .mount(server)
        .await;
}

async fn spawn_worker_run(envs: Vec<(String, String)>) -> std::process::Output {
    let path_var = std::env::var("PATH").unwrap_or_default();
    let home_var = std::env::var("HOME").unwrap_or_default();
    tokio::task::spawn_blocking(move || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_caduceus"));
        cmd.arg("worker-run").env_clear();
        if !path_var.is_empty() {
            cmd.env("PATH", &path_var);
        }
        if !home_var.is_empty() {
            cmd.env("HOME", &home_var);
        }
        for (key, value) in &envs {
            cmd.env(key, value);
        }
        cmd.output().expect("spawn caduceus worker-run")
    })
    .await
    .expect("spawn join")
}

fn base_env(
    root: &Path,
    bare: &Path,
    envelope: &WorkerInputEnvelope,
    result_path: &Path,
) -> Vec<(String, String)> {
    let input_path = root.join("input-envelope.json");
    std::fs::write(
        &input_path,
        serde_json::to_string(envelope).expect("serialize envelope"),
    )
    .expect("write envelope");
    vec![
        (
            "CADUCEUS_INPUT_PATH".to_string(),
            input_path.display().to_string(),
        ),
        (
            "CADUCEUS_RESULT_PATH".to_string(),
            result_path.display().to_string(),
        ),
        ("CADUCEUS_REPO_PATH".to_string(), bare.display().to_string()),
        (ENV_MODEL.to_string(), envelope.model.clone()),
        (ENV_BASE_URL.to_string(), "PLACEHOLDER".to_string()),
        (ENV_WORKER_KEY.to_string(), "worker-secret-xyz".to_string()),
        // Poison: the host key must never be consulted.
        (
            "CADUCEUS_LLM_API_KEY".to_string(),
            "host-secret-poison".to_string(),
        ),
    ]
}

fn set_env(envs: &mut Vec<(String, String)>, key: &str, value: &str) {
    if let Some(slot) = envs.iter_mut().find(|(k, _)| k == key) {
        slot.1 = value.to_string();
    } else {
        envs.push((key.to_string(), value.to_string()));
    }
}

fn drop_env(envs: &mut Vec<(String, String)>, key: &str) {
    envs.retain(|(k, _)| k != key);
}

#[tokio::test]
async fn binary_worker_run_happy_path() {
    let root = tempdir("worker-run-w1");
    let (bare, base, head) = init_v2_remote(&root);
    // Verifier string equals the model: the envelope is
    // written with the env-resolved (fallback) verifier, so
    // the coherence check passes with no verifier env var.
    let mut envelope = real_envelope(&base, &head);
    envelope.verifier_model = envelope.model.clone();
    let result_path = root.join("result-envelope.json");
    let mut envs = base_env(&root, &bare, &envelope, &result_path);

    let server = MockServer::start().await;
    mount_empty_findings(&server).await;
    // The client posts to `{base_url}/chat/completions`, so
    // the base must carry the `/v1` prefix the mock expects
    // (gen-1 disposition: bare uri 404'd into a vacuous
    // degraded pass).
    set_env(&mut envs, ENV_BASE_URL, &format!("{}/v1", server.uri()));

    let output = spawn_worker_run(envs).await;
    assert!(
        output.status.success(),
        "exit={:?}\nstderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );

    let text = std::fs::read_to_string(&result_path).expect("result envelope written");
    let parsed: WorkerOutputEnvelope = serde_json::from_str(&text).expect("typed output");
    assert_eq!(parsed.schema_version, REVIEW_SCHEMA_VERSION_V3);
    assert_eq!(parsed.run_id, envelope.run_id);
    assert_eq!(parsed.head_sha, envelope.head_sha);
    assert_eq!(
        parsed.result.meta.finder_model.as_deref(),
        Some("fixture-model")
    );
    // A real completion round-tripped (mocked 200s), not a
    // degraded run: provider usage landed in the run meta.
    assert!(
        parsed.result.meta.usage.is_some(),
        "no LLM usage recorded — completion never parsed"
    );
    // Capture passthrough: engine-minted run_id is a distinct
    // identifier from the dispatch binding echoed above.
    assert_eq!(
        parsed.capture.get("capture_schema_version"),
        Some(&serde_json::json!(CAPTURE_SCHEMA_VERSION))
    );
    let capture_run_id = parsed
        .capture
        .get("run_id")
        .and_then(|v| v.as_str())
        .expect("capture run_id");
    assert!(!capture_run_id.is_empty());
    assert_ne!(capture_run_id, envelope.run_id);

    // Output-envelope shape pins for slice 3's parser:
    // exact top-level key set, unknown keys refused,
    // missing binding fields refused.
    let value: serde_json::Value = serde_json::from_str(&text).expect("value");
    let keys: std::collections::BTreeSet<&str> = value
        .as_object()
        .expect("object")
        .keys()
        .map(String::as_str)
        .collect();
    let expected: std::collections::BTreeSet<&str> =
        ["schema_version", "run_id", "head_sha", "result", "capture"]
            .into_iter()
            .collect();
    assert_eq!(keys, expected);
    let mut tampered = value.clone();
    tampered
        .as_object_mut()
        .expect("object")
        .insert("bogus".to_string(), serde_json::json!(1));
    assert!(serde_json::from_str::<WorkerOutputEnvelope>(
        &serde_json::to_string(&tampered).expect("serialize")
    )
    .is_err());
    let mut missing = value;
    missing.as_object_mut().expect("object").remove("run_id");
    assert!(serde_json::from_str::<WorkerOutputEnvelope>(
        &serde_json::to_string(&missing).expect("serialize")
    )
    .is_err());

    // Wire-level: only the worker key ever left the container.
    let received = server.received_requests().await.expect("requests recorded");
    assert!(!received.is_empty(), "wiremock saw no LLM requests");
    for request in &received {
        let auth = request
            .headers
            .get("authorization")
            .expect("authorization header")
            .to_str()
            .expect("auth is text");
        assert_eq!(auth, "Bearer worker-secret-xyz");
        assert!(!auth.contains("host-secret-poison"));
    }
}

#[tokio::test]
async fn binary_worker_run_missing_worker_key_fails_loud() {
    let root = tempdir("worker-run-w2");
    let (bare, base, head) = init_v2_remote(&root);
    let envelope = real_envelope(&base, &head);
    let result_path = root.join("result-envelope.json");
    let mut envs = base_env(&root, &bare, &envelope, &result_path);
    drop_env(&mut envs, ENV_WORKER_KEY);

    let server = MockServer::start().await;
    mount_empty_findings(&server).await;
    set_env(&mut envs, ENV_BASE_URL, &server.uri());

    let output = spawn_worker_run(envs).await;
    assert!(!output.status.success(), "must fail without the worker key");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(ENV_WORKER_KEY), "stderr: {stderr}");
    assert!(
        !stderr.contains("host-secret-poison"),
        "stderr leaked poison"
    );
    assert!(!stderr.contains("worker-secret-xyz"), "stderr leaked key");
    assert!(!result_path.exists(), "no result file may be written");
    let received = server.received_requests().await;
    assert!(
        received.is_none_or(|reqs| reqs.is_empty()),
        "zero LLM requests expected without a key"
    );
}

#[tokio::test]
async fn binary_worker_run_missing_paths_fail_loud() {
    let root = tempdir("worker-run-w3");
    let (bare, base, head) = init_v2_remote(&root);
    let envelope = real_envelope(&base, &head);
    let result_path = root.join("result-envelope.json");
    let mut envs = base_env(&root, &bare, &envelope, &result_path);
    set_env(&mut envs, ENV_BASE_URL, "http://127.0.0.1:9/v1");

    // Missing input file (path env set, file absent).
    let mut missing_input = envs.clone();
    set_env(
        &mut missing_input,
        "CADUCEUS_INPUT_PATH",
        &root.join("does-not-exist.json").display().to_string(),
    );
    let output = spawn_worker_run(missing_input).await;
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("CADUCEUS_INPUT_PATH"), "stderr: {stderr}");
    assert!(!result_path.exists());

    // Unset result path (input valid).
    let mut missing_result = envs.clone();
    drop_env(&mut missing_result, "CADUCEUS_RESULT_PATH");
    let output = spawn_worker_run(missing_result).await;
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("CADUCEUS_RESULT_PATH"), "stderr: {stderr}");
    assert!(!result_path.exists());
}

#[tokio::test]
async fn binary_worker_run_bad_head_sha_refused() {
    let root = tempdir("worker-run-w3sha");
    let (bare, base, head) = init_v2_remote(&root);
    let mut envelope = real_envelope(&base, &head);
    envelope.head_sha = "zz-not-hex-from-envelope".to_string();
    let result_path = root.join("result-envelope.json");
    let mut envs = base_env(&root, &bare, &envelope, &result_path);
    set_env(&mut envs, ENV_BASE_URL, "http://127.0.0.1:9/v1");

    let output = spawn_worker_run(envs).await;
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("head_sha"), "stderr: {stderr}");
    assert!(!result_path.exists());
}

#[tokio::test]
async fn binary_worker_run_stamps_usd_meta_from_wire_posture() {
    // USD parity pin (Marta live finding): a worker-dispatched
    // envelope carrying the host USD posture must produce the
    // same USD meta stamps as the trusted-host path, or the
    // host-rendered footer hides the Cost column entirely.
    // Control leg (no posture) pins the pre-fix zero stamps.
    use caduceus::infra::config::UsdRates;
    use std::collections::BTreeMap;

    async fn run_once(
        root: &Path,
        bare: &Path,
        envelope: &WorkerInputEnvelope,
        server: &MockServer,
        tag: &str,
    ) -> WorkerOutputEnvelope {
        let result_path = root.join(format!("result-{tag}.json"));
        let mut envs = base_env(root, bare, envelope, &result_path);
        set_env(&mut envs, ENV_BASE_URL, &format!("{}/v1", server.uri()));
        let output = spawn_worker_run(envs).await;
        assert!(
            output.status.success(),
            "{tag}: exit={:?}\nstderr={}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        );
        let text = std::fs::read_to_string(&result_path).expect("result envelope written");
        serde_json::from_str(&text).expect("typed output")
    }

    let root = tempdir("worker-run-usd");
    let (bare, base, head) = init_v2_remote(&root);
    let server = MockServer::start().await;
    mount_empty_findings(&server).await;

    // Control: no USD posture on the wire → zero stamps (the bug).
    let mut control = real_envelope(&base, &head);
    control.verifier_model = control.model.clone();
    let control_out = run_once(&root, &bare, &control, &server, "control").await;
    assert_eq!(control_out.result.meta.usd_ceiling_micro, 0);
    assert_eq!(control_out.result.meta.usd_pooled_micro, 0);

    // Posture leg: ceiling + standard rates for the fixture model.
    let mut envelope = real_envelope(&base, &head);
    envelope.verifier_model = envelope.model.clone();
    envelope.budgets.usd_ceiling_micro = Some(500_000);
    envelope.budgets.usd_rates = BTreeMap::from([(
        "fixture-model".to_string(),
        UsdRates {
            input_nano: 1_000_000_000,
            cache_read_nano: 100_000_000,
            cache_write_nano: None,
            output_nano: 2_000_000_000,
            reasoning_nano: None,
            long_context: None,
        },
    )]);
    let parsed = run_once(&root, &bare, &envelope, &server, "posture").await;
    assert!(
        parsed.result.meta.usage.is_some(),
        "no LLM usage recorded — completion never parsed"
    );
    assert_eq!(
        parsed.result.meta.usd_ceiling_micro, 500_000,
        "wire ceiling must stamp onto result meta"
    );
    assert!(
        parsed.result.meta.usd_pooled_micro > 0,
        "wire rates must price the captured usage into pooled judged USD"
    );
    assert_eq!(
        parsed.capture.get("review_usd_ceiling_micro"),
        Some(&serde_json::json!(500_000))
    );
    let capture_pooled = parsed
        .capture
        .get("pooled_judged_micro_usd")
        .and_then(|v| v.as_u64())
        .expect("capture pooled judged USD");
    assert!(capture_pooled > 0, "capture must carry pooled judged USD");
}

#[test]
fn apply_usd_posture_preserves_token_ceiling_fallback() {
    // The transplant must not disturb the non-USD accessors: a
    // config with no auto_review block reads the DEFAULT token
    // ceiling / Recommended preset through the fallbacks, and
    // creating the block must reproduce exactly those values.
    use caduceus::infra::config::{
        review_token_ceiling, review_usd_ceiling_micro, review_usd_rates, BudgetPreset,
    };
    use std::collections::BTreeMap;

    let mut cfg = Config::test_defaults(Path::new("/nonexistent-worker-root"));
    let ceiling_before = review_token_ceiling(&cfg);
    cfg.apply_usd_posture(
        Some(123_456),
        BTreeMap::from([(
            "fixture-model".to_string(),
            caduceus::infra::config::UsdRates {
                input_nano: 1_000_000_000,
                cache_read_nano: 100_000_000,
                cache_write_nano: None,
                output_nano: 2_000_000_000,
                reasoning_nano: None,
                long_context: None,
            },
        )]),
    );
    assert_eq!(review_token_ceiling(&cfg), ceiling_before);
    assert_eq!(
        cfg.auto_review().map(|ar| ar.budget_preset),
        Some(BudgetPreset::Recommended)
    );
    assert_eq!(review_usd_ceiling_micro(&cfg), Some(123_456));
    assert_eq!(review_usd_rates(&cfg).map(|rates| rates.len()), Some(1));
}

#[test]
fn budgets_wire_omits_absent_usd_posture_and_reads_legacy_shape() {
    // Gen-1 warning pins (#821): a no-posture wire must serialize
    // WITHOUT the USD keys (byte-compatible with older
    // deny_unknown_fields worker images), and a legacy budgets
    // object lacking both keys must deserialize to None/empty.
    let wire = budgets_wire();
    let value = serde_json::to_value(&wire).expect("serialize budgets");
    let obj = value.as_object().expect("budgets object");
    assert!(
        !obj.contains_key("usd_ceiling_micro"),
        "absent ceiling must be omitted from the wire"
    );
    assert!(
        !obj.contains_key("usd_rates"),
        "empty rates must be omitted from the wire"
    );

    let legacy = r#"{"max_rounds":40,"max_calls":120,"max_tool_bytes":2000000,"max_tokens":5000000,"diet_retain_keys":8,"deadline_secs":3600}"#;
    let parsed: WorkerBudgetsWire =
        serde_json::from_str(legacy).expect("legacy budgets without USD keys must parse");
    assert_eq!(parsed.usd_ceiling_micro, None);
    assert!(parsed.usd_rates.is_empty());
}

#[test]
fn budgets_wire_tool_batching_omitted_when_false_and_round_trips_true() {
    // PR-H1 (P16 wire side): flag-off envelopes stay
    // byte-identical to the pre-H1 wire (no key); flag-on
    // rides the wire and rebuilds into LoopBudgets; a legacy
    // object without the key parses as false.
    let mut wire = budgets_wire();
    let value = serde_json::to_value(&wire).expect("serialize budgets");
    assert!(
        !value
            .as_object()
            .expect("budgets object")
            .contains_key("tool_batching"),
        "flag-off envelope must omit tool_batching (pre-H1 byte shape)"
    );
    wire.tool_batching = true;
    let budgets = wire.rebuild(Instant::now()).expect("rebuild");
    assert!(budgets.tool_batching, "rebuild must carry the switch");
    let text = serde_json::to_string(&wire).expect("serialize budgets");
    assert!(text.contains("\"tool_batching\":true"), "wire text: {text}");
    let parsed: WorkerBudgetsWire =
        serde_json::from_str(&text).expect("flag-on wire must round-trip");
    assert!(parsed.tool_batching);

    let legacy = r#"{"max_rounds":40,"max_calls":120,"max_tool_bytes":2000000,"max_tokens":5000000,"diet_retain_keys":8,"deadline_secs":3600}"#;
    let parsed: WorkerBudgetsWire =
        serde_json::from_str(legacy).expect("legacy budgets without the key must parse");
    assert!(!parsed.tool_batching);
}

#[test]
fn apply_usd_posture_existing_block_branch_only_touches_usd_fields() {
    // Second apply on a config that already carries a block must
    // update only the USD fields — token ceiling and preset from
    // the first transplant (or a real config block) survive.
    use caduceus::infra::config::{review_token_ceiling, review_usd_ceiling_micro};
    use std::collections::BTreeMap;

    let mut cfg = Config::test_defaults(Path::new("/nonexistent-worker-root"));
    cfg.apply_usd_posture(Some(111_111), BTreeMap::new());
    let ceiling_after_first = review_token_ceiling(&cfg);
    cfg.apply_usd_posture(Some(222_222), BTreeMap::new());
    assert_eq!(review_token_ceiling(&cfg), ceiling_after_first);
    assert_eq!(review_usd_ceiling_micro(&cfg), Some(222_222));
    assert_eq!(
        cfg.auto_review().map(|ar| ar.budget_preset),
        Some(caduceus::infra::config::BudgetPreset::Recommended)
    );
}
