//! OCI worker-run pins: input/output envelope pins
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
use caduceus::llm::capabilities::{
    key_fingerprint, row_key, seeded_levels, CapabilitiesFile, CapabilityRow, RowSource,
    StructuredVerdicts, ThinkingClass, TierVerdict, ToolsVerdicts, UsageShape,
};
use caduceus::llm::client::{ChatClient, ReqwestChatClient};
use caduceus::llm::types::{ChatRequest, ChatResponse, ToolCall};
use caduceus::repo::mirror::BareMirror;
use caduceus::review::engine::capture::CAPTURE_SCHEMA_VERSION;
use caduceus::review::engine::prep::{ChangedFile, PrepBundle, PREP_BUNDLE_SCHEMA_VERSION};
use caduceus::review::engine::tools::RepoTools;
use caduceus::review::engine::worker_run::{
    llm_config_from_env, seed_client_from_envelope, WorkerBudgetsWire, WorkerInputEnvelope,
    WorkerOutputEnvelope, WorkerVoiceWire, ENV_BASE_URL, ENV_MODEL, ENV_VERIFIER_MODEL,
    ENV_WORKER_KEY,
};
use caduceus::review::engine::{run_engine, EngineInputs};
use caduceus::review::{RepositoryId, ReviewTarget, REVIEW_SCHEMA_VERSION};
use caduceus::worktree::GitRunner;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[path = "../fixtures/mod.rs"]
mod fixtures;
#[path = "../fixtures/git_commit.rs"]
pub mod git_commit;

use fixtures::tempdir;
use git_commit::run_command;

const SHA_A: &str = "0123456789abcdef0123456789abcdef01234567";
const SHA_B: &str = "fedcba9876543210fedcba9876543210fedcba98";
const SECRET: &str = "sk-test-SECRET-DO-NOT-LEAK-12345";
/// Unshaped exact value: no credential pattern matches it, so
/// only the value layer can redact it — and only when it is
/// the engine secret. Pins the residual C1 delta.
const PLAIN_MARKER: &str = "plain-host-value-canary-9876";
const DIFF: &str = "--- a/code.txt\n+++ b/code.txt\n@@ -1,2 +1,3 @@\n line one\n+sk-test-SECRET-DO-NOT-LEAK-12345\n line three\n";

fn budgets_wire() -> WorkerBudgetsWire {
    WorkerBudgetsWire {
        max_rounds: 40,
        max_calls: 120,
        max_tool_bytes: 2_000_000,
        max_tokens: 5_000_000,
        max_prompt_tokens: None,
        diet_retain_keys: 8,
        diet_retain_bytes: None,
        deadline_secs: Some(3600),
        review_token_ceiling: None,
        usd_ceiling_micro: None,
        usd_rates: Default::default(),
        usd_pricing_lookup: false,
        tool_batching: false,
        coverage_token_nudge: false,
        saturation_clean_exit_guard: false,
        gate_mode: None,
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
        llm_ladder_levels: Vec::new(),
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
    assert_eq!(budgets.diet_retain_bytes, 192 * 1024);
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

#[test]
fn envelope_ladder_levels_empty_omits_field_and_reads_absent_as_empty() {
    let fixture = envelope_fixture();
    assert!(fixture.llm_ladder_levels.is_empty());
    let text = serde_json::to_string(&fixture).expect("serialize");
    assert!(
        !text.contains("llm_ladder_levels"),
        "empty ladder seeds stay off the wire (pre-#905 shape)"
    );
    // The serialized empty fixture is exactly the legacy shape an
    // older producer emits: it must read back as no seeds.
    let back: WorkerInputEnvelope = serde_json::from_str(&text).expect("deserialize");
    assert!(back.llm_ladder_levels.is_empty());
    assert_eq!(back, fixture);
}

#[test]
fn envelope_ladder_levels_round_trip() {
    let mut fixture = envelope_fixture();
    fixture.llm_ladder_levels = vec![
        ("fixture-model".to_string(), 1u8),
        ("fixture-verifier".to_string(), 2u8),
    ];
    let text = serde_json::to_string(&fixture).expect("serialize");
    assert!(text.contains("llm_ladder_levels"), "seed-bearing shape");
    let back: WorkerInputEnvelope = serde_json::from_str(&text).expect("deserialize");
    assert_eq!(back.llm_ladder_levels, fixture.llm_ladder_levels);
    assert_eq!(back, fixture);
}

fn worker_client() -> ReqwestChatClient {
    let env = env_snapshot(&[
        (ENV_MODEL, "fixture-model"),
        (ENV_BASE_URL, "http://127.0.0.1:9/v1"),
        (ENV_VERIFIER_MODEL, "fixture-verifier"),
        (ENV_WORKER_KEY, "wk-1"),
    ]);
    let cfg = llm_config_from_env(&|k| env.get(k).cloned()).expect("worker config");
    ReqwestChatClient::new(&cfg, Duration::from_secs(5)).expect("client builds")
}

#[test]
fn worker_seeds_client_ladder_from_envelope() {
    let client = worker_client();
    assert_eq!(client.model_ladder_level("fixture-model"), 0);
    assert_eq!(client.model_ladder_level("fixture-verifier"), 0);

    let mut fixture = envelope_fixture();
    fixture.llm_ladder_levels = vec![
        ("fixture-model".to_string(), 9u8),
        ("fixture-verifier".to_string(), 2u8),
    ];
    seed_client_from_envelope(&client, &fixture);
    assert_eq!(client.model_ladder_level("fixture-verifier"), 2);
    assert_eq!(
        client.model_ladder_level("fixture-model"),
        3,
        "seed clamps to the text rung"
    );
    assert_eq!(client.model_ladder_level("unseeded-model"), 0);

    let fresh = worker_client();
    seed_client_from_envelope(&fresh, &envelope_fixture());
    assert_eq!(fresh.model_ladder_level("fixture-verifier"), 0);
}

#[test]
fn ladder_seed_parity_derivation_to_client() {
    // Both dispatch arms derive seeds through `seeded_levels`
    // (dispatch parity): a persisted live bump for the verifier
    // must arrive at the worker client at the same rung the
    // in-process arm would seed, and a rotated key seeds nil.
    const ORIGIN: &str = "http://127.0.0.1:9/v1";
    let fingerprint = key_fingerprint(Some("wk-1"));
    let row = CapabilityRow {
        origin: ORIGIN.to_string(),
        model: "fixture-verifier".to_string(),
        structured: StructuredVerdicts {
            strict: TierVerdict::Pass,
            ..StructuredVerdicts::default()
        },
        dropped_params: Vec::new(),
        ladder_level: 0,
        live_level: 2,
        tools: ToolsVerdicts::default(),
        effort_ok: Vec::new(),
        thinking: ThinkingClass::Unprobed,
        usage_shape: UsageShape::Reported,
        source: RowSource::Live,
        probed_at: "2026-01-01T00:00:00Z".to_string(),
        live_bumped_at: Some("2026-01-02T00:00:00Z".to_string()),
        attempts: 0,
        suspect_strikes: 0,
        suspect_first_at: None,
        suspect_last_at: None,
    };
    let mut file = CapabilitiesFile::empty();
    file.rows
        .insert(row_key(ORIGIN, "fixture-verifier", &fingerprint), row);

    let levels = seeded_levels(
        &file,
        Some(ORIGIN),
        Some("wk-1"),
        "fixture-model",
        Some("fixture-verifier"),
    );
    assert_eq!(levels, vec![("fixture-verifier".to_string(), 2u8)]);
    assert!(
        seeded_levels(
            &file,
            Some(ORIGIN),
            Some("rotated-key"),
            "fixture-model",
            Some("fixture-verifier"),
        )
        .is_empty(),
        "rotated key orphans the row by design"
    );

    let mut fixture = envelope_fixture();
    fixture.llm_ladder_levels = levels;
    let client = worker_client();
    seed_client_from_envelope(&client, &fixture);
    assert_eq!(client.model_ladder_level("fixture-verifier"), 2);
}

// ---------- git-backed fixtures ----------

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

/// C1 omit-and-disclose parity pin: the exact-value layer
/// redacts the engine secret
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
            coverage_nudge_prototype: false,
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
    assert_eq!(parsed.schema_version, REVIEW_SCHEMA_VERSION);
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

    // Output-envelope shape pins for the host parser:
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
async fn binary_worker_run_prep_schema_version_mismatch_refused() {
    // A prep bundle stamped with any schema_version
    // other than PREP_BUNDLE_SCHEMA_VERSION is refused at the
    // envelope boundary with a clear error; the current version
    // passes the gate (control leg gets past it and fails or
    // completes downstream, never mentioning schema_version).
    let root = tempdir("worker-run-schema-version");
    let (bare, base, head) = init_v2_remote(&root);

    let mut mismatch = real_envelope(&base, &head);
    mismatch.prep.schema_version = PREP_BUNDLE_SCHEMA_VERSION + 1;
    let result_path = root.join("result-mismatch.json");
    let mut envs = base_env(&root, &bare, &mismatch, &result_path);
    set_env(&mut envs, ENV_BASE_URL, "http://127.0.0.1:9/v1");
    let output = spawn_worker_run(envs).await;
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&format!(
            "schema_version {} is not the supported {}",
            PREP_BUNDLE_SCHEMA_VERSION + 1,
            PREP_BUNDLE_SCHEMA_VERSION
        )),
        "stderr: {stderr}"
    );
    assert!(!result_path.exists());

    let accepted = real_envelope(&base, &head);
    let control_path = root.join("result-control.json");
    let mut envs = base_env(&root, &bare, &accepted, &control_path);
    set_env(&mut envs, ENV_BASE_URL, "http://127.0.0.1:9/v1");
    let output = spawn_worker_run(envs).await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("schema_version"),
        "current version must pass the gate; stderr: {stderr}"
    );
    assert!(
        !output.status.success() || control_path.exists(),
        "control leg progressed past the envelope gate"
    );
}

#[tokio::test]
async fn binary_worker_run_applies_review_token_ceiling_and_refuses_zero() {
    let root = tempdir("worker-run-token-ceiling");
    let (bare, base, head) = init_v2_remote(&root);
    let server = MockServer::start().await;
    mount_empty_findings(&server).await;
    let mut envelope = real_envelope(&base, &head);
    envelope.verifier_model = envelope.model.clone();
    for (ceiling, expected) in [(None, 20_000_000), (Some(10_000_000), 10_000_000)] {
        envelope.budgets.review_token_ceiling = ceiling;
        let result_path = root.join(format!("result-{expected}.json"));
        let mut envs = base_env(&root, &bare, &envelope, &result_path);
        set_env(&mut envs, ENV_BASE_URL, &format!("{}/v1", server.uri()));
        let output = spawn_worker_run(envs).await;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let out: WorkerOutputEnvelope =
            serde_json::from_slice(&std::fs::read(result_path).expect("worker result"))
                .expect("typed output");
        assert_eq!(out.capture["review_token_ceiling"], expected);
    }

    envelope.budgets.review_token_ceiling = Some(0);
    let result_path = root.join("result-zero.json");
    let mut envs = base_env(&root, &bare, &envelope, &result_path);
    set_env(&mut envs, ENV_BASE_URL, &format!("{}/v1", server.uri()));
    let output = spawn_worker_run(envs).await;
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("budgets.review_token_ceiling must be positive"),
        "{stderr}"
    );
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
            context_tiers: Vec::new(),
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

/// Gate-mode parity pin: the wire's `budgets.gate_mode` reaches the
/// worker engine. A default envelope (no key) stamps
/// `severity_verdict` on meta and capture; the rollback envelope
/// stamps `confidence_bands`; an unknown value refuses the envelope
/// before anything is written.
#[tokio::test]
async fn binary_worker_run_stamps_gate_mode_from_wire() {
    async fn run_once(
        root: &Path,
        bare: &Path,
        envelope: &WorkerInputEnvelope,
        server: &MockServer,
        tag: &str,
    ) -> (std::process::Output, PathBuf) {
        let result_path = root.join(format!("result-{tag}.json"));
        let mut envs = base_env(root, bare, envelope, &result_path);
        set_env(&mut envs, ENV_BASE_URL, &format!("{}/v1", server.uri()));
        let output = spawn_worker_run(envs).await;
        (output, result_path)
    }

    let root = tempdir("worker-run-gate-mode");
    let (bare, base, head) = init_v2_remote(&root);
    let server = MockServer::start().await;
    mount_empty_findings(&server).await;

    let mut control = real_envelope(&base, &head);
    control.verifier_model = control.model.clone();
    let (output, result_path) = run_once(&root, &bare, &control, &server, "default").await;
    assert!(
        output.status.success(),
        "default: exit={:?}\nstderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    let out: WorkerOutputEnvelope =
        serde_json::from_str(&std::fs::read_to_string(&result_path).expect("result written"))
            .expect("typed output");
    assert_eq!(
        out.result.meta.gate_mode.as_deref(),
        Some("severity_verdict"),
        "default envelope gates under severity_verdict"
    );
    assert_eq!(
        out.capture.get("gate_signal").and_then(|v| v.as_str()),
        Some("severity_verdict"),
        "default envelope stamps the capture signal"
    );

    let mut rollback = real_envelope(&base, &head);
    rollback.verifier_model = rollback.model.clone();
    rollback.budgets.gate_mode = Some("confidence_bands".to_string());
    let (output, result_path) = run_once(&root, &bare, &rollback, &server, "rollback").await;
    assert!(
        output.status.success(),
        "rollback: exit={:?}\nstderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    let out: WorkerOutputEnvelope =
        serde_json::from_str(&std::fs::read_to_string(&result_path).expect("result written"))
            .expect("typed output");
    assert_eq!(
        out.result.meta.gate_mode.as_deref(),
        Some("confidence_bands"),
        "rollback envelope gates under confidence_bands"
    );
    assert_eq!(
        out.capture.get("gate_signal").and_then(|v| v.as_str()),
        Some("confidence_bands"),
        "rollback envelope stamps the capture signal"
    );

    let mut unknown = real_envelope(&base, &head);
    unknown.verifier_model = unknown.model.clone();
    unknown.budgets.gate_mode = Some("banana".to_string());
    let (output, result_path) = run_once(&root, &bare, &unknown, &server, "unknown").await;
    assert!(
        !output.status.success(),
        "unknown mode must refuse the envelope"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("budgets.gate_mode"),
        "stderr names the field: {stderr}"
    );
    assert!(
        stderr.contains("banana"),
        "stderr names the value: {stderr}"
    );
    assert!(!result_path.exists(), "refusal writes no result envelope");
}

#[tokio::test]
async fn worker_run_stamps_usd_from_fetched_posture_wire() {
    // Cache → merged map → wire → worker meta. The
    // fetched leg proves a card that exists ONLY in the
    // gateway pricing cache prices the worker's judged USD;
    // the override leg proves a hand-written card beats the
    // same cache card end-to-end. Zero spend: wiremock
    // gateway (empty catalog + canned empty-findings replies
    // with fixed usage) + spawned binary worker-run.
    use caduceus::infra::config::{
        review_usd_ceiling_micro, review_usd_rates, Config as HostConfig, RawEnv, UsdRateSource,
        UsdRates,
    };
    use caduceus::llm::pricing::{
        store_pricing_cache, CachedPricing, PRICING_CACHE_SCHEMA_VERSION,
    };
    use caduceus::review::TokenUsage;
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

    async fn post_count(server: &MockServer) -> usize {
        server
            .received_requests()
            .await
            .expect("requests")
            .iter()
            .filter(|r| r.method.as_str() == "POST")
            .count()
    }

    fn per_call_micro(card: &UsdRates) -> u64 {
        // The wiremock's canned usage shape (mount_empty_findings:
        // prompt 11 / completion 7 / total 18, no leg split),
        // priced by the production judge at this card.
        let usage = TokenUsage {
            prompt_tokens: Some(11),
            completion_tokens: Some(7),
            total_tokens: Some(18),
            ..Default::default()
        };
        caduceus::review::engine::usd::judge_response(Some(&usage), Some(card)).0
    }

    fn load824_host_cfg(
        label: &str,
        review_yaml: &str,
        seed: &CachedPricing,
        base_url: &str,
    ) -> HostConfig {
        let dir = tempdir(label);
        let state_dir = dir.join("state");
        std::fs::create_dir_all(&state_dir).expect("state dir");
        store_pricing_cache(&state_dir, seed).expect("seed cache");
        let path = dir.join("config.yaml");
        let body = format!(
            "state_dir: \"{}\"\n\
             sandbox:\n  image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n\
             review:\n{}",
            state_dir.display(),
            review_yaml
        );
        std::fs::write(&path, body).expect("write config");
        let env = RawEnv {
            caduceus_llm_base_url: Some(base_url.to_string()),
            caduceus_llm_model: Some("fixture-model".to_string()),
            ..Default::default()
        };
        HostConfig::load_from_captured(&path, &env).expect("load 824 host config")
    }

    async fn gateway824() -> MockServer {
        let server = MockServer::start().await;
        mount_empty_findings(&server).await;
        // Empty catalog mount: any load-time startup fetch can
        // only ever hit this wiremock (zero spend, absolute).
        Mock::given(method("GET"))
            .and(path("/v1/models"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": []})))
            .mount(&server)
            .await;
        server
    }

    let root = tempdir("worker-run-usd824");
    let (bare, base, head) = init_v2_remote(&root);
    let fetched_card = UsdRates {
        input_nano: 1_000_000_000,
        cache_read_nano: 100_000_000,
        cache_write_nano: None,
        output_nano: 2_000_000_000,
        reasoning_nano: None,
        long_context: None,
        context_tiers: Vec::new(),
    };
    let override_card = UsdRates {
        input_nano: 2_000_000_000,
        cache_read_nano: 200_000_000,
        cache_write_nano: None,
        output_nano: 4_000_000_000,
        reasoning_nano: None,
        long_context: None,
        context_tiers: Vec::new(),
    };
    let cache = CachedPricing {
        schema_version: PRICING_CACHE_SCHEMA_VERSION,
        fetched_at_unix: chrono::Utc::now().timestamp(),
        models: BTreeMap::from([("fixture-model".to_string(), fetched_card.clone())]),
    };

    // Leg A: fetched-only — the card exists solely in the cache.
    let server_a = gateway824().await;
    let cfg_a = load824_host_cfg(
        "usd824-worker-fetched",
        "  usd_ceiling: 1.50\n",
        &cache,
        &server_a.uri(),
    );
    let ar = cfg_a.review().expect("review block");
    assert!(
        matches!(
            ar.usd_rate_sources.get("fixture-model"),
            Some(UsdRateSource::Fetched { .. })
        ),
        "fixture-model must resolve from the fetched cache"
    );
    let mut envelope_a = real_envelope(&base, &head);
    envelope_a.verifier_model = envelope_a.model.clone();
    envelope_a.budgets.usd_rates = review_usd_rates(&cfg_a).expect("rates").clone();
    envelope_a.budgets.usd_ceiling_micro = review_usd_ceiling_micro(&cfg_a);
    assert_eq!(
        envelope_a.budgets.usd_rates.get("fixture-model"),
        Some(&fetched_card),
        "wire precondition: cache card reaches the wire verbatim"
    );
    let out_a = run_once(&root, &bare, &envelope_a, &server_a, "fetched824").await;
    let calls_a = post_count(&server_a).await as u64;
    assert!(calls_a > 0, "worker must have called the gateway");
    let per_call_a = per_call_micro(&fetched_card);
    assert_eq!(
        out_a.result.meta.finder_usd_micro,
        Some(calls_a * per_call_a),
        "worker judged finder USD from the wire-carried fetched card"
    );
    assert_eq!(
        out_a.result.meta.usd_pooled_micro,
        calls_a * per_call_a,
        "empty findings: finder calls are the only judged calls"
    );
    assert_eq!(out_a.result.meta.usd_ceiling_micro, 1_500_000);
    assert_eq!(
        out_a.result.meta.finder_tool_calls,
        Some(0),
        "worker populates finder tool-call leg on complete usage coverage"
    );
    assert_eq!(out_a.result.meta.verifier_tool_calls, None);
    assert_eq!(out_a.result.meta.synth_tool_calls, None);

    // Leg B: hand-written override beats the same cache card.
    let server_b = gateway824().await;
    let cfg_b = load824_host_cfg(
        "usd824-worker-override",
        "  usd_ceiling: 1.50\n  usd_rates:\n    \
         fixture-model: { input: \"2.00\", cache_read: \"0.20\", output: \"4.00\" }\n",
        &cache,
        &server_b.uri(),
    );
    let ar = cfg_b.review().expect("review block");
    assert_eq!(
        ar.usd_rate_sources.get("fixture-model"),
        Some(&UsdRateSource::Override)
    );
    let mut envelope_b = real_envelope(&base, &head);
    envelope_b.verifier_model = envelope_b.model.clone();
    envelope_b.budgets.usd_rates = review_usd_rates(&cfg_b).expect("rates").clone();
    envelope_b.budgets.usd_ceiling_micro = review_usd_ceiling_micro(&cfg_b);
    assert_eq!(
        envelope_b.budgets.usd_rates.get("fixture-model"),
        Some(&override_card),
        "override card, not the cache card, reaches the wire"
    );
    let out_b = run_once(&root, &bare, &envelope_b, &server_b, "override824").await;
    let calls_b = post_count(&server_b).await as u64;
    assert!(calls_b > 0, "worker must have called the gateway");
    let per_call_b = per_call_micro(&override_card);
    assert_ne!(per_call_b, per_call_a, "distinct cards price distinctly");
    assert_eq!(
        out_b.result.meta.finder_usd_micro,
        Some(calls_b * per_call_b),
        "worker judged finder USD from the wire-carried override card"
    );
    assert_ne!(
        out_b.result.meta.finder_usd_micro,
        Some(calls_b * per_call_a),
        "override leg must not be priced at the fetched card"
    );
}

#[test]
fn apply_token_ceiling_preserves_absent_key_defaults() {
    use caduceus::infra::config::{BudgetPreset, GateMode};

    let mut cfg = Config::test_defaults(Path::new("/nonexistent-worker-root"));
    assert!(cfg.review().is_none());
    cfg.apply_token_ceiling(10_000_000);
    let review = cfg.review().expect("review block");
    assert_eq!(review.token_ceiling, 10_000_000);
    assert_eq!(review.budget_preset, BudgetPreset::Recommended);
    assert_eq!(review.gate_mode, GateMode::SeverityVerdict);
    assert_eq!(review.usd_ceiling_micro, None);
    assert!(review.usd_rates.is_empty());
    assert!(!review.usd_pricing_lookup);
    assert!(review.checks_enabled);
    assert!(review.require_ci_pass);
}

#[test]
fn apply_usd_posture_preserves_token_ceiling_fallback() {
    // The transplant must not disturb the non-USD accessors: a
    // config with no review block reads the DEFAULT token
    // ceiling / Recommended preset through the fallbacks, and
    // creating the block must reproduce exactly those values.
    use caduceus::infra::config::{
        review_token_ceiling, review_usd_ceiling_micro, review_usd_rates, usd_pricing_lookup,
        BudgetPreset,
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
                context_tiers: Vec::new(),
            },
        )]),
        true,
    );
    assert_eq!(review_token_ceiling(&cfg), ceiling_before);
    assert_eq!(
        cfg.review().map(|ar| ar.budget_preset),
        Some(BudgetPreset::Recommended)
    );
    assert_eq!(review_usd_ceiling_micro(&cfg), Some(123_456));
    assert_eq!(review_usd_rates(&cfg).map(|rates| rates.len()), Some(1));
    assert!(usd_pricing_lookup(&cfg));
}

#[test]
fn budgets_wire_omits_absent_usd_posture_and_reads_legacy_shape() {
    // A no-posture wire must serialize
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
    assert!(
        !obj.contains_key("usd_pricing_lookup"),
        "false usd_pricing_lookup must be omitted from the wire"
    );

    let legacy = r#"{"max_rounds":40,"max_calls":120,"max_tool_bytes":2000000,"max_tokens":5000000,"diet_retain_keys":8,"deadline_secs":3600}"#;
    let parsed: WorkerBudgetsWire =
        serde_json::from_str(legacy).expect("legacy budgets without USD keys must parse");
    assert_eq!(parsed.usd_ceiling_micro, None);
    assert!(parsed.usd_rates.is_empty());
    assert!(!parsed.usd_pricing_lookup);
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

/// Engine-entry OR: `Config::test_defaults` leaves the accessor
/// off, so `inputs.budgets.tool_batching` must survive into the
/// finder request (`parallel_tool_calls`) and select the batched
/// dispatch (`execute_reply_batch`) rather than being clobbered.
#[tokio::test]
async fn budgets_tool_batching_survives_test_defaults() {
    let root = tempdir("worker-run-batch-or");
    let (bare, base, head) = init_v2_remote(&root);
    let envelope = real_envelope(&base, &head);
    let (tools, cfg) = real_tools(&root, &bare, &base, &head).await;
    assert!(
        !caduceus::infra::config::tool_batching(&cfg),
        "test_defaults must stay off so this pin exercises the OR"
    );

    for (flag, expected) in [(true, Some(true)), (false, Some(false))] {
        let client = ScriptedClient {
            calls: Arc::new(Mutex::new(Vec::new())),
        };
        let mut budgets = budgets_wire()
            .rebuild(Instant::now() + Duration::from_secs(5))
            .expect("budgets");
        budgets.tool_batching = flag;
        let inputs = EngineInputs {
            voice_cfg: &cfg,
            secret: None,
            instruction: None,
            model: "fixture-model".to_string(),
            verifier_model: "fixture-verifier".to_string(),
            cancel: None,
            use_tools: true,
            budgets,
            coverage_nudge_prototype: false,
            started_at: Some(chrono::Utc::now()),
            finished_at: None,
            prep_timings: None,
        };
        let (_result, capture) = run_engine(&client, &envelope.prep, &tools, &inputs)
            .await
            .expect("engine run");
        let calls = client.calls.lock().expect("calls lock");
        let tool_round = calls
            .iter()
            .find(|request| !request.tools.is_empty())
            .expect("finder tool round");
        assert_eq!(
            tool_round.parallel_tool_calls, expected,
            "tool_batching={flag} must stamp parallel_tool_calls"
        );
        let width = capture
            .finder_lane_loop_stats
            .iter()
            .map(|row| row.max_batch_width)
            .max()
            .unwrap_or(0);
        assert_eq!(width, 1, "scripted first reply carries one tool call");
    }
}

#[test]
fn apply_usd_posture_existing_block_branch_only_touches_usd_fields() {
    // Second apply on a config that already carries a block must
    // update only the USD fields — token ceiling and preset from
    // the first transplant (or a real config block) survive.
    use caduceus::infra::config::{
        review_token_ceiling, review_usd_ceiling_micro, usd_pricing_lookup,
    };
    use std::collections::BTreeMap;

    let mut cfg = Config::test_defaults(Path::new("/nonexistent-worker-root"));
    cfg.apply_usd_posture(Some(111_111), BTreeMap::new(), true);
    let ceiling_after_first = review_token_ceiling(&cfg);
    assert!(usd_pricing_lookup(&cfg));
    cfg.apply_usd_posture(Some(222_222), BTreeMap::new(), false);
    assert_eq!(review_token_ceiling(&cfg), ceiling_after_first);
    assert_eq!(review_usd_ceiling_micro(&cfg), Some(222_222));
    assert!(!usd_pricing_lookup(&cfg));
    cfg.apply_usd_posture(None, BTreeMap::new(), true);
    assert_eq!(review_token_ceiling(&cfg), ceiling_after_first);
    assert_eq!(review_usd_ceiling_micro(&cfg), None);
    assert!(usd_pricing_lookup(&cfg));
    assert_eq!(
        cfg.review().map(|ar| ar.budget_preset),
        Some(caduceus::infra::config::BudgetPreset::Recommended)
    );
}

#[tokio::test]
async fn binary_worker_run_propagates_usd_pricing_lookup_without_ceiling() {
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

    let root = tempdir("worker-run-usd-lookup");
    let (bare, base, head) = init_v2_remote(&root);
    let server = MockServer::start().await;
    mount_empty_findings(&server).await;

    let mut off = real_envelope(&base, &head);
    off.verifier_model = off.model.clone();
    let off_wire = serde_json::to_value(&off.budgets).expect("serialize off budgets");
    assert!(
        !off_wire
            .as_object()
            .expect("budgets object")
            .contains_key("usd_pricing_lookup"),
        "false usd_pricing_lookup must be omitted on the wire"
    );
    let off_out = run_once(&root, &bare, &off, &server, "lookup-off").await;
    assert_eq!(off_out.result.meta.usd_ceiling_micro, 0);
    assert_eq!(off_out.result.meta.usd_pooled_micro, 0);
    assert!(
        off_out.result.meta.usd_unavailable_n > 0,
        "rateless responses with usage must count unavailable"
    );
    assert!(
        off_out.result.meta.degraded_reason.is_none(),
        "lookup off without ceiling must not stamp degraded_reason: {:?}",
        off_out.result.meta.degraded_reason
    );

    let mut on = real_envelope(&base, &head);
    on.verifier_model = on.model.clone();
    on.budgets.usd_pricing_lookup = true;
    let on_wire = serde_json::to_value(&on.budgets).expect("serialize on budgets");
    assert_eq!(
        on_wire.get("usd_pricing_lookup"),
        Some(&serde_json::json!(true)),
        "true usd_pricing_lookup must serialize on the wire"
    );
    let on_out = run_once(&root, &bare, &on, &server, "lookup-on").await;
    assert_eq!(on_out.result.meta.usd_ceiling_micro, 0);
    assert_eq!(on_out.result.meta.usd_pooled_micro, 0);
    assert!(
        on_out.result.meta.usd_unavailable_n > 0,
        "rateless responses with usage must count unavailable"
    );
    assert_eq!(
        on_out.capture.get("usd_unavailable_n"),
        Some(&serde_json::json!(on_out.result.meta.usd_unavailable_n)),
        "capture must echo usd_unavailable_n"
    );
    let degraded = on_out.result.meta.degraded_reason.as_deref().unwrap_or("");
    assert!(
        degraded.contains("USD pricing unavailable"),
        "lookup on without ceiling must stamp rates-unavailable note: {degraded}"
    );
    assert!(
        !degraded.contains("missing coverage"),
        "missing-coverage note must stay ceiling-gated: {degraded}"
    );
}
