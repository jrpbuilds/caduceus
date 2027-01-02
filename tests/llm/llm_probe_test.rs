//! Capability probe pins (matrix + strengthened
//! shapes + security-checklist seams + advisory):
//! P-01 strict pass (twin-paired), P-02a/b FAIL-DROP split,
//! P-03 persistence round-trip (zero strict sends + counter
//! delta), P-04 all-fail, P-05/P-06 tools, P-07 unreachable,
//! P-08 401, P-09a–d config faults, P-10 clap conflicts,
//! P-11 attempts cap, P-13 key-leakage sweep, P-14 retry
//! accounting, P-15 effort twins, P-16 usage twins, P-17
//! two-model rows/caps, P-18 shipped params on every tier,
//! P-19 text-tier criterion both directions, P-F1 temp
//! hardening, P-F2 snapshot enumeration, P-CO concurrent
//! writers (the merge half; tick coalescing lands later),
//! S2 final-path symlink, S3 key derivation, S4 load
//! robustness, S8 strike zeroing/display, S9 persist failure,
//! S13 foreign-origin prune, and the cleartext-HTTP advisory.
//!
//! Tick-entry persistence through the real `per_review`
//! seam, expecting v3 rows, lands later — here
//! only its P-03 round-trip form is landable.
//!
//! Global invariants on every case: the sentinel key and its
//! fingerprint appear in no output; exit classes are exact
//! (0/1/2); `attempts` comes from the send counter (P-13 shape
//! is asserted per case where rows/outputs exist). Assert
//! messages are static text — never interpolated content.

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Barrier;
use std::time::Duration;

use caduceus::config::LlmConfig;
use caduceus::install::{
    atomic_write_0600, atomic_write_0600_with_suffixes_for_tests, recover_temp_artifacts,
};
use caduceus::llm::capabilities::{
    capabilities_path, display_origin, is_snapshot_excluded_name, key_fingerprint,
    load_capabilities, normalise_origin, row_key, save_capabilities, snapshot_copy_entries,
    AutoToolsVerdict, CapabilitiesFile, CapabilityRow, ParallelToolsVerdict, RowSource,
    StructuredVerdicts, ThinkingClass, TierVerdict, ToolsVerdicts, UsageShape,
    CAPABILITIES_FILE_NAME, MAX_CAPABILITIES_FILE_BYTES,
};
use caduceus::llm::probe::{judge_text_content, run_probe, ProbeOutcome};
use caduceus::llm::{ChatClient, ChatMessage, ChatRequest, ReqwestChatClient, ResponseFormat};
use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Match, Mock, MockServer, Request, ResponseTemplate};

const SENTINEL_KEY: &str = "sk-probe-sentinel-9f8e7d6c5b";
const VALID_TINY: &str = "{\"answer\":\"ok\",\"confidence\":90}";
const PROSE: &str = "Here is the answer you asked for, in prose.";

// ---------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------

fn llm_config(base_url: String) -> LlmConfig {
    LlmConfig {
        base_url: Some(base_url),
        model: Some("test-model".to_string()),
        verifier_model: None,
        api_key: Some(SENTINEL_KEY.to_string()),
    }
}

async fn probe(llm: &LlmConfig, dir: &Path) -> ProbeOutcome {
    probe_with_thinking(llm, dir, None).await
}

async fn probe_with_thinking(
    llm: &LlmConfig,
    dir: &Path,
    thinking: Option<ThinkingClass>,
) -> ProbeOutcome {
    run_probe(llm, true, dir, thinking, Duration::ZERO).await
}

fn row_key_for(llm: &LlmConfig, model: &str) -> String {
    let origin = normalise_origin(llm.base_url.as_deref().unwrap_or_default())
        .expect("test base URL normalises");
    let fingerprint = key_fingerprint(llm.api_key.as_deref());
    row_key(&origin, model, &fingerprint)
}

fn load_row(dir: &Path, llm: &LlmConfig, model: &str) -> CapabilityRow {
    let loaded = load_capabilities(&capabilities_path(dir));
    let key = row_key_for(llm, model);
    loaded
        .file
        .rows
        .get(&key)
        .cloned()
        .expect("capability row persisted")
}

/// P-13 global: sentinel key and its fingerprint appear in none
/// of the given surfaces.
fn assert_key_absent(surfaces: &[String]) {
    let fingerprint = key_fingerprint(Some(SENTINEL_KEY));
    for surface in surfaces {
        assert!(
            !surface.contains(SENTINEL_KEY),
            "sentinel key leaked into an output surface"
        );
        assert!(
            !surface.contains(&fingerprint),
            "key fingerprint leaked into an output surface"
        );
    }
}

fn completion_body(content: &str, tool_call: bool, usage: bool) -> Value {
    let mut message = json!({"role": "assistant", "content": content});
    if tool_call {
        message["tool_calls"] = json!([{
            "id": "call_probe_1",
            "type": "function",
            "function": {"name": "probe_answer", "arguments": "{\"value\":\"ping\"}"}
        }]);
    }
    let mut body = json!({
        "model": "test-model",
        "choices": [{"message": message, "finish_reason": "stop"}]
    });
    if usage {
        body["usage"] = json!({"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5});
    }
    body
}

fn ok_template(content: &str, tool_call: bool, usage: bool) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(completion_body(content, tool_call, usage))
}

fn status_template(status: u16) -> ResponseTemplate {
    ResponseTemplate::new(status)
}

/// Matches exactly the first request evaluated against it
/// (sequenced-gateway scripts; copied pattern from
/// `chat_client_test.rs`).
struct OnceMatch {
    used: AtomicBool,
}

impl Match for OnceMatch {
    fn matches(&self, _request: &Request) -> bool {
        !self.used.swap(true, Ordering::SeqCst)
    }
}

struct BodyMatch(fn(&Value) -> bool);

impl Match for BodyMatch {
    fn matches(&self, request: &Request) -> bool {
        serde_json::from_slice::<Value>(&request.body)
            .map(|body| (self.0)(&body))
            .unwrap_or(false)
    }
}

fn is_strict_shape(body: &Value) -> bool {
    body["response_format"]["json_schema"]["strict"] == json!(true)
}

fn is_nonstrict_shape(body: &Value) -> bool {
    body["response_format"]["type"] == json!("json_schema")
        && body["response_format"]["json_schema"]["strict"] != json!(true)
}

fn is_json_object_shape(body: &Value) -> bool {
    body["response_format"]["type"] == json!("json_object")
}

fn has_tools(body: &Value) -> bool {
    body["tools"]
        .as_array()
        .is_some_and(|tools| !tools.is_empty())
}

fn assert_parallel_tool_calls_shape(body: &Value) {
    if has_tools(body) {
        assert_eq!(
            body["parallel_tool_calls"],
            json!(false),
            "tool probe sends parallel_tool_calls:false"
        );
    } else {
        assert!(
            body.get("parallel_tool_calls").is_none(),
            "tool-less probe omits parallel_tool_calls: {body}"
        );
    }
}

fn is_forced_tools(body: &Value) -> bool {
    has_tools(body) && body["tool_choice"] == json!("required")
}

fn is_auto_tools(body: &Value) -> bool {
    has_tools(body) && body["tool_choice"] != json!("required")
}

fn has_effort(body: &Value) -> bool {
    body.get("reasoning_effort")
        .is_some_and(|effort| !effort.is_null())
}

fn is_plain_text(body: &Value) -> bool {
    let no_format =
        body.get("response_format").is_none() || body["response_format"]["type"] == json!("text");
    no_format && !has_tools(body) && !has_effort(body)
}

async fn mount_shape(
    server: &MockServer,
    predicate: fn(&Value) -> bool,
    template: ResponseTemplate,
) {
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(BodyMatch(predicate))
        .respond_with(template)
        .mount(server)
        .await;
}

async fn mount_catch_all(server: &MockServer, template: ResponseTemplate) {
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(template)
        .mount(server)
        .await;
}

/// The passing gateway: strict honoured, auto tools work, effort
/// accepted. Text-tier shape is never reached.
async fn mount_passing_gateway(server: &MockServer, usage: bool) {
    mount_shape(
        server,
        is_strict_shape,
        ok_template(VALID_TINY, false, usage),
    )
    .await;
    mount_shape(server, is_auto_tools, ok_template("", true, usage)).await;
    mount_shape(server, has_effort, ok_template("ok", false, usage)).await;
    mount_shape(server, is_plain_text, ok_template(VALID_TINY, false, usage)).await;
}

async fn received_bodies(server: &MockServer) -> Vec<Value> {
    let requests = server
        .received_requests()
        .await
        .expect("wiremock request recording enabled");
    requests
        .iter()
        .map(|request| serde_json::from_slice(&request.body).unwrap_or(Value::Null))
        .collect()
}

fn fabricate_row(origin: &str, model: &str) -> CapabilityRow {
    CapabilityRow {
        origin: origin.to_string(),
        model: model.to_string(),
        structured: StructuredVerdicts {
            strict: TierVerdict::Pass,
            ..StructuredVerdicts::default()
        },
        dropped_params: Vec::new(),
        ladder_level: 0,
        live_level: 0,
        tools: ToolsVerdicts {
            auto: AutoToolsVerdict::Pass,
            forced: TierVerdict::Unprobed,
            parallel: ParallelToolsVerdict::Unprobed,
        },
        effort_ok: vec!["high".to_string()],
        thinking: ThinkingClass::Unprobed,
        usage_shape: UsageShape::Reported,
        source: RowSource::Probe,
        probed_at: "2026-01-01T00:00:00Z".to_string(),
        live_bumped_at: None,
        attempts: 3,
        suspect_strikes: 0,
        suspect_first_at: None,
        suspect_last_at: None,
    }
}

// ---------------------------------------------------------------------
// P-01 strict pass, twin-paired with the FAIL-DROP shape (W1)
// ---------------------------------------------------------------------

#[tokio::test]
async fn p01_strict_pass_twin_p02a_not_pass() {
    // Pass half: exactly one strict send, level 0, no drops.
    let server = MockServer::start().await;
    mount_passing_gateway(&server, true).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config(format!("{}/v1", server.uri()));
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.exit_code, 0, "strict pass exits 0");
    assert_eq!(
        outcome.report.diagnostic, None,
        "clean pass has no diagnostic"
    );
    let row = load_row(dir.path(), &llm, "test-model");
    assert_eq!(row.structured.strict, TierVerdict::Pass);
    assert_eq!(row.ladder_level, 0);
    assert!(
        row.dropped_params.is_empty(),
        "no dropped params on a clean pass"
    );
    let bodies = received_bodies(&server).await;
    let strict_sends = bodies.iter().filter(|b| is_strict_shape(b)).count();
    assert_eq!(strict_sends, 1, "exactly one strict send on the pass path");
    assert_eq!(
        outcome.report.models[0].attempts as usize,
        bodies.len(),
        "attempts equal wiremock-observed sends"
    );
    assert!(outcome.report.render_human().contains("strikes: 0"));
    assert_key_absent(&[
        outcome.report.render_human(),
        outcome.report.to_json().to_string(),
    ]);

    // Twin half: same script shape, strict silently dropped —
    // the judge must NOT pass it (kills always-pass judges).
    let server = MockServer::start().await;
    mount_shape(&server, is_strict_shape, ok_template(PROSE, false, true)).await;
    mount_shape(
        &server,
        is_nonstrict_shape,
        ok_template(VALID_TINY, false, true),
    )
    .await;
    mount_shape(&server, is_auto_tools, ok_template("", true, true)).await;
    mount_shape(&server, has_effort, ok_template("ok", false, true)).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config(format!("{}/v1", server.uri()));
    let outcome = probe(&llm, dir.path()).await;
    let row = load_row(dir.path(), &llm, "test-model");
    assert_eq!(
        row.structured.strict,
        TierVerdict::FailDrop,
        "strict prose must not read as pass"
    );
    assert_eq!(row.ladder_level, 1);
    assert_eq!(outcome.exit_code, 0);
    assert_eq!(
        outcome.report.diagnostic.as_deref(),
        Some("fail_drop"),
        "higher-tier fail-drop is a warned pass"
    );
}

// ---------------------------------------------------------------------
// P-02a / P-02b FAIL-DROP split (Amendment G, C1 cells)
// ---------------------------------------------------------------------

#[tokio::test]
async fn p02a_higher_tier_fail_drop_lower_tier_passes_exit0() {
    let server = MockServer::start().await;
    mount_shape(&server, is_strict_shape, ok_template(PROSE, false, true)).await;
    mount_shape(&server, is_nonstrict_shape, status_template(400)).await;
    mount_shape(
        &server,
        is_json_object_shape,
        ok_template(VALID_TINY, false, true),
    )
    .await;
    mount_shape(&server, is_auto_tools, ok_template("", true, true)).await;
    mount_shape(&server, has_effort, ok_template("ok", false, true)).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config(format!("{}/v1", server.uri()));
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(
        outcome.exit_code, 0,
        "fail-drop with a passing lower tier exits 0"
    );
    assert_eq!(outcome.report.diagnostic.as_deref(), Some("fail_drop"));
    let row = load_row(dir.path(), &llm, "test-model");
    assert_eq!(row.structured.strict, TierVerdict::FailDrop);
    assert_eq!(row.structured.non_strict, TierVerdict::FailLoud);
    assert_eq!(row.structured.json_object, TierVerdict::Pass);
    assert_eq!(row.ladder_level, 2, "serving level is the json_object tier");
    assert_eq!(row.dropped_params, vec!["response_format".to_string()]);
    // P-18 folded here and in p18 below: parallel_tool_calls is
    // present only on tool-bearing probe sends.
    for body in received_bodies(&server).await {
        assert_parallel_tool_calls_shape(&body);
    }
}

#[tokio::test]
async fn p02b_serving_tier_fail_drop_no_lower_pass_exit1_row_written() {
    let server = MockServer::start().await;
    mount_shape(&server, is_strict_shape, ok_template(PROSE, false, true)).await;
    mount_shape(&server, is_nonstrict_shape, ok_template(PROSE, false, true)).await;
    mount_shape(
        &server,
        is_json_object_shape,
        ok_template(PROSE, false, true),
    )
    .await;
    mount_shape(&server, is_auto_tools, ok_template("", true, true)).await;
    mount_shape(&server, has_effort, ok_template("ok", false, true)).await;
    mount_shape(&server, is_plain_text, ok_template(PROSE, false, true)).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config(format!("{}/v1", server.uri()));
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.exit_code, 1, "serving-tier fail-drop exits 1");
    assert_eq!(outcome.report.diagnostic.as_deref(), Some("fail_drop"));
    let row = load_row(dir.path(), &llm, "test-model");
    assert_eq!(row.ladder_level, 3);
    assert_eq!(row.structured.strict, TierVerdict::FailDrop);
    assert_eq!(row.structured.non_strict, TierVerdict::FailDrop);
    assert_eq!(row.structured.json_object, TierVerdict::FailDrop);
}

// ---------------------------------------------------------------------
// P-03 persistence round-trip: zero strict sends when seeded (W2)
// ---------------------------------------------------------------------

#[tokio::test]
async fn p03_seeded_fresh_client_makes_zero_strict_sends() {
    // Probe half: strict 400s (loud), non-strict passes → level 1 row.
    let server = MockServer::start().await;
    mount_shape(&server, is_strict_shape, status_template(400)).await;
    mount_shape(
        &server,
        is_nonstrict_shape,
        ok_template(VALID_TINY, false, true),
    )
    .await;
    mount_shape(&server, is_auto_tools, ok_template("", true, true)).await;
    mount_shape(&server, has_effort, ok_template("ok", false, true)).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config(format!("{}/v1", server.uri()));
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.exit_code, 0);
    let row = load_row(dir.path(), &llm, "test-model");
    assert_eq!(row.ladder_level, 1);
    assert_eq!(row.structured.strict, TierVerdict::FailLoud);

    // Round-trip half: a fresh client seeded from the persisted
    // row must make zero strict sends (mock expect(0) on the
    // strict shape) and its counter delta counts only the
    // non-strict send.
    let server2 = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(BodyMatch(is_strict_shape))
        .respond_with(status_template(400))
        .expect(0)
        .mount(&server2)
        .await;
    mount_shape(
        &server2,
        is_nonstrict_shape,
        ok_template(VALID_TINY, false, true),
    )
    .await;
    let llm2 = llm_config(format!("{}/v1", server2.uri()));
    let client = ReqwestChatClient::new(&llm2, Duration::from_secs(30))
        .expect("client builds")
        .with_base_delay(Duration::ZERO);
    client.seed_model_level("test-model", row.effective_level());
    let mut request = ChatRequest::new(
        "test-model",
        vec![ChatMessage::user("Reply with {\"ok\": true}.")],
    );
    request.response_format = Some(ResponseFormat::JsonSchemaStrict {
        name: "caduceus_probe".to_string(),
        schema: json!({"type": "object"}),
    });
    let before = client.send_count();
    let response = client
        .complete(request, None)
        .await
        .expect("seeded call succeeds");
    assert_eq!(
        client.send_count() - before,
        1,
        "seeded client spends exactly one (non-strict) send"
    );
    assert!(response.content.is_some());
    let bodies = received_bodies(&server2).await;
    assert_eq!(bodies.len(), 1);
    assert!(!is_strict_shape(&bodies[0]), "no strict shape on the wire");
}

// ---------------------------------------------------------------------
// P-04 all tiers fail decode
// ---------------------------------------------------------------------

#[tokio::test]
async fn p04_all_tiers_fail_decode_level3_row_written() {
    let server = MockServer::start().await;
    mount_shape(&server, is_strict_shape, status_template(400)).await;
    mount_shape(&server, is_nonstrict_shape, status_template(400)).await;
    mount_shape(&server, is_json_object_shape, status_template(400)).await;
    mount_shape(&server, is_plain_text, ok_template(PROSE, false, true)).await;
    mount_shape(&server, is_auto_tools, ok_template("", false, true)).await;
    mount_shape(&server, is_forced_tools, ok_template("", false, true)).await;
    mount_shape(&server, has_effort, ok_template("ok", false, true)).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config(format!("{}/v1", server.uri()));
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.exit_code, 1);
    let row = load_row(dir.path(), &llm, "test-model");
    assert_eq!(row.ladder_level, 3);
    assert_eq!(row.structured.strict, TierVerdict::FailLoud);
    assert_eq!(row.structured.non_strict, TierVerdict::FailLoud);
    assert_eq!(row.structured.json_object, TierVerdict::FailLoud);
    assert_eq!(row.tools.auto, AutoToolsVerdict::Fail);
    assert_eq!(row.tools.forced, TierVerdict::FailDrop);
}

// ---------------------------------------------------------------------
// All-structured-fail-loud names its diagnostic
// ---------------------------------------------------------------------

#[tokio::test]
async fn s1_all_structured_fail_loud_names_diagnostic_exit1() {
    // Every structured tier refuses loudly (400) and no tier is
    // available, but transport and tools are healthy: exit is 1
    // (ladder level 3) and the diagnostic must name the loud
    // structured failure — never `none` on an exit-1 path.
    let server = MockServer::start().await;
    mount_shape(&server, is_strict_shape, status_template(400)).await;
    mount_shape(&server, is_nonstrict_shape, status_template(400)).await;
    mount_shape(&server, is_json_object_shape, status_template(400)).await;
    mount_shape(&server, is_plain_text, ok_template(PROSE, false, true)).await;
    mount_shape(&server, is_auto_tools, ok_template("", true, true)).await;
    mount_shape(&server, has_effort, ok_template("ok", false, true)).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config(format!("{}/v1", server.uri()));
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.exit_code, 1, "no serving tier exits 1");
    assert_eq!(
        outcome.report.diagnostic.as_deref(),
        Some("all_structured_fail_loud"),
        "loud structured failure is named, not none"
    );
    let row = load_row(dir.path(), &llm, "test-model");
    assert_eq!(row.ladder_level, 3);
    assert_eq!(row.structured.strict, TierVerdict::FailLoud);
    assert_eq!(row.structured.non_strict, TierVerdict::FailLoud);
    assert_eq!(row.structured.json_object, TierVerdict::FailLoud);
    assert_eq!(row.tools.auto, AutoToolsVerdict::Pass);
    let human = outcome.report.render_human();
    assert!(
        human.contains("diagnostic: all_structured_fail_loud"),
        "human form names the diagnostic"
    );
    assert!(
        !human.contains("diagnostic: none"),
        "exit-1 never renders diagnostic none"
    );
    assert_eq!(
        outcome.report.to_json()["diagnostic"],
        json!("all_structured_fail_loud"),
        "JSON form names the diagnostic"
    );
    assert_key_absent(&[human, outcome.report.to_json().to_string()]);
}

#[tokio::test]
async fn s1_tools_unusable_wins_over_all_structured_fail_loud() {
    // P-04 shape (every tier loud, tools also unusable): the
    // tools failure keeps precedence over the loud-structure name.
    let server = MockServer::start().await;
    mount_shape(&server, is_strict_shape, status_template(400)).await;
    mount_shape(&server, is_nonstrict_shape, status_template(400)).await;
    mount_shape(&server, is_json_object_shape, status_template(400)).await;
    mount_shape(&server, is_plain_text, ok_template(PROSE, false, true)).await;
    mount_shape(&server, is_auto_tools, ok_template("", false, true)).await;
    mount_shape(&server, is_forced_tools, ok_template("", false, true)).await;
    mount_shape(&server, has_effort, ok_template("ok", false, true)).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config(format!("{}/v1", server.uri()));
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.exit_code, 1);
    assert_eq!(
        outcome.report.diagnostic.as_deref(),
        Some("tools_unusable"),
        "tools_unusable wins over all_structured_fail_loud"
    );
}

#[tokio::test]
async fn s1_llm_unavailable_wins_over_all_structured_fail_loud() {
    // Two-model: the verifier model is refused with 401 on every
    // send (unavailable) while the primary fails loud on every
    // structured tier. The transport diagnostic keeps precedence.
    let server = MockServer::start().await;
    mount_shape(&server, is_verifier_model, status_template(401)).await;
    mount_shape(&server, is_strict_shape, status_template(400)).await;
    mount_shape(&server, is_nonstrict_shape, status_template(400)).await;
    mount_shape(&server, is_json_object_shape, status_template(400)).await;
    mount_shape(&server, is_plain_text, ok_template(PROSE, false, true)).await;
    mount_shape(&server, is_auto_tools, ok_template("", true, true)).await;
    mount_shape(&server, has_effort, ok_template("ok", false, true)).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let mut llm = llm_config(format!("{}/v1", server.uri()));
    llm.verifier_model = Some("verifier-model".to_string());
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.exit_code, 1);
    assert_eq!(
        outcome.report.diagnostic.as_deref(),
        Some("llm_unavailable"),
        "llm_unavailable wins over all_structured_fail_loud"
    );
    let row = load_row(dir.path(), &llm, "test-model");
    assert_eq!(row.ladder_level, 3, "primary still probed every tier loud");
}

#[tokio::test]
async fn s1_record_write_failed_wins_over_all_structured_fail_loud() {
    // All tiers loud, but the capabilities file belongs to a
    // newer schema, so the persist is refused: the record-write
    // override still wins over everything.
    let server = MockServer::start().await;
    mount_shape(&server, is_strict_shape, status_template(400)).await;
    mount_shape(&server, is_nonstrict_shape, status_template(400)).await;
    mount_shape(&server, is_json_object_shape, status_template(400)).await;
    mount_shape(&server, is_plain_text, ok_template(PROSE, false, true)).await;
    mount_shape(&server, is_auto_tools, ok_template("", true, true)).await;
    mount_shape(&server, has_effort, ok_template("ok", false, true)).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let path = capabilities_path(dir.path());
    let fixture = br#"{"schema":99,"ladder_version":1,"probe_version":1,"rows":{}}"#;
    std::fs::write(&path, fixture).expect("seed future schema");
    let llm = llm_config(format!("{}/v1", server.uri()));
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.exit_code, 1);
    assert_eq!(
        outcome.report.diagnostic.as_deref(),
        Some("record_write_failed"),
        "record_write_failed wins over all_structured_fail_loud"
    );
    assert_eq!(
        std::fs::read(&path).expect("read fixture back"),
        fixture,
        "newer schema file bytes are unchanged"
    );
}

#[tokio::test]
async fn s1_partial_loud_break_names_diagnostic_exit1() {
    // Property cell: strict refuses loudly (the client's internal
    // downgrade walk then lands a valid non-strict 200, so the
    // strict tier records FAIL-LOUD), then the non-strict tier's
    // own call dies on the transport and the walk breaks with the
    // lower tiers unprobed. Level 3 is still reached on loud
    // structured failure alone — exit 1 must still be named,
    // never none.
    let server = MockServer::start().await;
    mount_shape(
        &server,
        is_strict_shape,
        status_template(400).set_body_string("response_format json_schema strict not supported"),
    )
    .await;
    // First non-strict send (inside tier 0's downgrade walk)
    // answers valid; every later non-strict send 500s, so the
    // seeded tier-1 call terminally fails unrecorded.
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(BodyMatch(is_nonstrict_shape))
        .and(OnceMatch {
            used: AtomicBool::new(false),
        })
        .respond_with(ok_template(VALID_TINY, false, true))
        .mount(&server)
        .await;
    mount_shape(&server, is_nonstrict_shape, status_template(500)).await;
    mount_shape(&server, is_plain_text, ok_template(PROSE, false, true)).await;
    mount_shape(&server, is_auto_tools, ok_template("", true, true)).await;
    mount_shape(&server, has_effort, ok_template("ok", false, true)).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config(format!("{}/v1", server.uri()));
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(
        outcome.exit_code, 1,
        "level 3 reached on loud failure exits 1"
    );
    assert_eq!(
        outcome.report.diagnostic.as_deref(),
        Some("all_structured_fail_loud"),
        "partial loud break is still named, not none"
    );
    let row = load_row(dir.path(), &llm, "test-model");
    assert_eq!(row.ladder_level, 3);
    assert_eq!(row.structured.strict, TierVerdict::FailLoud);
    assert_eq!(row.structured.non_strict, TierVerdict::Unprobed);
    assert_eq!(row.structured.json_object, TierVerdict::Unprobed);
}

fn refusal_template() -> ResponseTemplate {
    // Refusal-shaped 200: null content, refusal field carrying
    // the reason, content_filter finish.
    ResponseTemplate::new(200).set_body_json(json!({
        "model": "test-model",
        "choices": [{
            "message": {
                "role": "assistant",
                "content": null,
                "refusal": "probe refusal reason"
            },
            "finish_reason": "content_filter"
        }],
        "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}
    }))
}

#[tokio::test]
async fn refusal_tiers_fail_loud_not_fail_drop_exit1() {
    // A gateway refusing every structured tier loudly must be
    // recorded as FAIL-LOUD evidence (not silent FAIL-DROP) and
    // named by the loud-structured diagnostic — never persisted
    // as a fail-drop capability row.
    let server = MockServer::start().await;
    mount_shape(&server, is_strict_shape, refusal_template()).await;
    mount_shape(&server, is_nonstrict_shape, refusal_template()).await;
    mount_shape(&server, is_json_object_shape, refusal_template()).await;
    mount_shape(&server, is_plain_text, ok_template(PROSE, false, true)).await;
    mount_shape(&server, is_auto_tools, ok_template("", true, true)).await;
    mount_shape(&server, has_effort, ok_template("ok", false, true)).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config(format!("{}/v1", server.uri()));
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.exit_code, 1, "no serving tier exits 1");
    assert_eq!(
        outcome.report.diagnostic.as_deref(),
        Some("all_structured_fail_loud"),
        "refusal tiers name the loud-structured diagnostic"
    );
    let row = load_row(dir.path(), &llm, "test-model");
    assert_eq!(row.ladder_level, 3);
    assert_eq!(row.structured.strict, TierVerdict::FailLoud);
    assert_eq!(row.structured.non_strict, TierVerdict::FailLoud);
    assert_eq!(row.structured.json_object, TierVerdict::FailLoud);
    assert_eq!(row.tools.auto, AutoToolsVerdict::Pass);
    assert_key_absent(&[
        outcome.report.render_human(),
        outcome.report.to_json().to_string(),
    ]);
}

#[tokio::test]
async fn refusal_forced_tools_fail_loud() {
    // Forced-tools refusal is FAIL-LOUD evidence too (the
    // response arrived and refused), distinct from a silent
    // FAIL-DROP; tools_unusable keeps precedence over the
    // loud-structured diagnostic.
    let server = MockServer::start().await;
    mount_shape(&server, is_strict_shape, refusal_template()).await;
    mount_shape(&server, is_nonstrict_shape, refusal_template()).await;
    mount_shape(&server, is_json_object_shape, refusal_template()).await;
    mount_shape(&server, is_plain_text, ok_template(PROSE, false, true)).await;
    mount_shape(&server, is_auto_tools, refusal_template()).await;
    mount_shape(&server, is_forced_tools, refusal_template()).await;
    mount_shape(&server, has_effort, ok_template("ok", false, true)).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config(format!("{}/v1", server.uri()));
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.exit_code, 1);
    assert_eq!(
        outcome.report.diagnostic.as_deref(),
        Some("tools_unusable"),
        "tools_unusable keeps precedence"
    );
    let row = load_row(dir.path(), &llm, "test-model");
    assert_eq!(row.structured.strict, TierVerdict::FailLoud);
    assert_eq!(
        row.tools.forced,
        TierVerdict::FailLoud,
        "refused forced-tools call is loud evidence, not a silent drop"
    );
}

// ---------------------------------------------------------------------
// P-05 / P-06 tools
// ---------------------------------------------------------------------

#[tokio::test]
async fn p05_no_tool_calls_auto_and_forced_fail() {
    let server = MockServer::start().await;
    mount_shape(
        &server,
        is_strict_shape,
        ok_template(VALID_TINY, false, true),
    )
    .await;
    mount_shape(&server, is_auto_tools, ok_template("", false, true)).await;
    mount_shape(&server, is_forced_tools, ok_template("", false, true)).await;
    mount_shape(&server, has_effort, ok_template("ok", false, true)).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config(format!("{}/v1", server.uri()));
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.exit_code, 1);
    assert_eq!(outcome.report.diagnostic.as_deref(), Some("tools_unusable"));
    let row = load_row(dir.path(), &llm, "test-model");
    assert_eq!(row.tools.auto, AutoToolsVerdict::Fail);
    assert_eq!(row.tools.forced, TierVerdict::FailDrop);
}

#[tokio::test]
async fn p06_forced_tool_fallback_pass() {
    let server = MockServer::start().await;
    mount_shape(
        &server,
        is_strict_shape,
        ok_template(VALID_TINY, false, true),
    )
    .await;
    mount_shape(&server, is_auto_tools, ok_template("", false, true)).await;
    mount_shape(&server, is_forced_tools, ok_template("", true, true)).await;
    mount_shape(&server, has_effort, ok_template("ok", false, true)).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config(format!("{}/v1", server.uri()));
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.exit_code, 0, "forced pass rescues the tools cell");
    let row = load_row(dir.path(), &llm, "test-model");
    assert_eq!(row.tools.auto, AutoToolsVerdict::Fail);
    assert_eq!(row.tools.forced, TierVerdict::Pass);
    assert_eq!(row.structured.forced_tool, TierVerdict::Pass);
}

// ---------------------------------------------------------------------
// P-07 unreachable gateway (closed cell: no row)
// ---------------------------------------------------------------------

#[tokio::test]
async fn p07_unreachable_gateway_exit1_no_row() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    drop(listener);
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config(format!("http://127.0.0.1:{port}/v1"));
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.exit_code, 1);
    assert_eq!(
        outcome.report.diagnostic.as_deref(),
        Some("llm_unavailable")
    );
    assert!(
        !capabilities_path(dir.path()).exists(),
        "unreachable gateway writes no row"
    );
    assert_eq!(outcome.report.models[0].ladder_level, None);
    assert_eq!(
        outcome.report.models[0].attempts, 6,
        "initial send plus five classified retries"
    );
    assert_key_absent(&[
        outcome.report.render_human(),
        outcome.report.to_json().to_string(),
    ]);
}

// ---------------------------------------------------------------------
// P-08 401 terminal
// ---------------------------------------------------------------------

#[tokio::test]
async fn p08_unauthorized_401_terminal_one_send_no_row() {
    let server = MockServer::start().await;
    mount_catch_all(&server, status_template(401)).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config(format!("{}/v1", server.uri()));
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.exit_code, 1);
    assert_eq!(
        outcome.report.diagnostic.as_deref(),
        Some("llm_unavailable")
    );
    let bodies = received_bodies(&server).await;
    assert_eq!(bodies.len(), 1, "401 is terminal: no retries");
    assert_eq!(outcome.report.models[0].attempts, 1);
    assert!(
        !capabilities_path(dir.path()).exists(),
        "a 401 teaches nothing trustworthy; no phantom row is cached"
    );
    assert_key_absent(&[
        outcome.report.render_human(),
        outcome.report.to_json().to_string(),
    ]);
}

#[tokio::test]
async fn p08b_late401_structured_suppresses_row() {
    // C1 option B: a strict FAIL-DROP verdict is recorded, then a
    // 401 on the next structured tier discards the whole run:
    // exit 1, llm_unavailable, no row for that model.
    let server = MockServer::start().await;
    mount_shape(&server, is_strict_shape, ok_template(PROSE, false, true)).await;
    mount_catch_all(&server, status_template(401)).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config(format!("{}/v1", server.uri()));
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.exit_code, 1);
    assert_eq!(
        outcome.report.diagnostic.as_deref(),
        Some("llm_unavailable")
    );
    assert_eq!(outcome.report.models[0].ladder_level, None);
    assert!(
        !capabilities_path(dir.path()).exists(),
        "any 401 suppresses the row, even after a tier verdict"
    );
}

#[tokio::test]
async fn p08c_late401_preserves_incumbent_and_blocks_deposit() {
    // C1 option B: a mid-probe 401 leaves the incumbent row
    // byte-identical, and a thinking deposit lands nowhere —
    // never into the incumbent, never fabricated.
    let server = MockServer::start().await;
    mount_shape(&server, is_strict_shape, ok_template(PROSE, false, true)).await;
    mount_catch_all(&server, status_template(401)).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config(format!("{}/v1", server.uri()));
    let origin = normalise_origin(llm.base_url.as_deref().unwrap_or_default()).expect("origin");
    let mut seeded = fabricate_row(&origin, "test-model");
    seeded.thinking = ThinkingClass::Safe;
    let mut file = CapabilitiesFile::empty();
    file.rows.insert(row_key_for(&llm, "test-model"), seeded);
    save_capabilities(&capabilities_path(dir.path()), &file).expect("seed incumbent");
    let before = std::fs::read(capabilities_path(dir.path())).expect("incumbent bytes");

    let outcome = probe_with_thinking(&llm, dir.path(), Some(ThinkingClass::NaThinking)).await;
    assert_eq!(outcome.exit_code, 1);
    assert_eq!(
        outcome.report.diagnostic.as_deref(),
        Some("llm_unavailable")
    );
    let after = std::fs::read(capabilities_path(dir.path())).expect("incumbent bytes");
    assert_eq!(before, after, "401 leaves the incumbent row untouched");
    let row = load_row(dir.path(), &llm, "test-model");
    assert_eq!(
        row.thinking,
        ThinkingClass::Safe,
        "incumbent class untouched by the blocked deposit"
    );
    assert_eq!(row.ladder_level, 0);
    assert_eq!(
        outcome.report.models[0].thinking,
        ThinkingClass::Unprobed,
        "a skipped deposit never presents the incumbent class as this run's deposit"
    );
}

#[tokio::test]
async fn p08d_tools_phase401_suppresses_row() {
    // C1 option B covers later phases too: structured pass, then
    // a 401 on the auto-tools send still suppresses the row.
    let server = MockServer::start().await;
    mount_shape(
        &server,
        is_strict_shape,
        ok_template(VALID_TINY, false, true),
    )
    .await;
    mount_shape(&server, is_auto_tools, status_template(401)).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config(format!("{}/v1", server.uri()));
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.exit_code, 1);
    assert_eq!(
        outcome.report.diagnostic.as_deref(),
        Some("llm_unavailable")
    );
    assert!(
        !capabilities_path(dir.path()).exists(),
        "a tools-phase 401 suppresses the row"
    );
}

#[tokio::test]
async fn p08e_effort_phase401_suppresses_row() {
    // C1 option B, effort phase twin of p08d: structured pass,
    // then a 401 on the reasoning-effort send still suppresses
    // the row.
    let server = MockServer::start().await;
    mount_shape(
        &server,
        is_strict_shape,
        ok_template(VALID_TINY, false, true),
    )
    .await;
    mount_shape(&server, has_effort, status_template(401)).await;
    mount_catch_all(&server, ok_template(VALID_TINY, false, true)).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config(format!("{}/v1", server.uri()));
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.exit_code, 1);
    assert_eq!(
        outcome.report.diagnostic.as_deref(),
        Some("llm_unavailable")
    );
    assert!(
        !capabilities_path(dir.path()).exists(),
        "an effort-phase 401 suppresses the row"
    );
}

// ---------------------------------------------------------------------
// P-09a–d config faults: exit 2, zero sends, no row
// ---------------------------------------------------------------------

#[tokio::test]
async fn p09a_missing_model_is_config_fault() {
    let server = MockServer::start().await;
    mount_catch_all(&server, ok_template(VALID_TINY, false, true)).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let mut llm = llm_config(format!("{}/v1", server.uri()));
    llm.model = None;
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.exit_code, 2);
    assert_eq!(outcome.report.diagnostic.as_deref(), Some("config_fault"));
    assert!(
        received_bodies(&server).await.is_empty(),
        "zero sends on config fault"
    );
    assert!(!capabilities_path(dir.path()).exists());
}

#[tokio::test]
async fn p09b_missing_base_url_is_config_fault() {
    let server = MockServer::start().await;
    mount_catch_all(&server, ok_template(VALID_TINY, false, true)).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let mut llm = llm_config(format!("{}/v1", server.uri()));
    llm.base_url = None;
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.exit_code, 2);
    assert_eq!(outcome.report.diagnostic.as_deref(), Some("config_fault"));
    assert!(
        received_bodies(&server).await.is_empty(),
        "zero sends on config fault"
    );
    assert!(!capabilities_path(dir.path()).exists());
}

#[tokio::test]
async fn p09c_userinfo_base_url_is_config_fault() {
    let server = MockServer::start().await;
    mount_catch_all(&server, ok_template(VALID_TINY, false, true)).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let host = server.uri().trim_start_matches("http://").to_string();
    let llm = llm_config(format!("http://user:pass@{host}/v1"));
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.exit_code, 2);
    assert_eq!(outcome.report.diagnostic.as_deref(), Some("config_fault"));
    assert!(
        received_bodies(&server).await.is_empty(),
        "zero sends on config fault"
    );
    assert!(!capabilities_path(dir.path()).exists());
    assert_key_absent(&[outcome.report.to_json().to_string()]);
}

#[tokio::test]
async fn p09d_oci_engine_is_config_fault() {
    let server = MockServer::start().await;
    mount_catch_all(&server, ok_template(VALID_TINY, false, true)).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config(format!("{}/v1", server.uri()));
    let outcome = run_probe(&llm, false, dir.path(), None, Duration::ZERO).await;
    assert_eq!(outcome.exit_code, 2);
    assert_eq!(outcome.report.diagnostic.as_deref(), Some("config_fault"));
    assert!(
        received_bodies(&server).await.is_empty(),
        "zero sends on config fault"
    );
    assert!(!capabilities_path(dir.path()).exists());
}

#[tokio::test]
async fn p09e_bad_scheme_base_url_is_config_fault() {
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config("ftp://127.0.0.1:9/v1".to_string());
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.exit_code, 2);
    assert_eq!(outcome.report.diagnostic.as_deref(), Some("config_fault"));
    assert!(!capabilities_path(dir.path()).exists());
    assert_key_absent(&[outcome.report.to_json().to_string()]);
}

// ---------------------------------------------------------------------
// P-10 clap surface (binary spawn: Cli lives in the binary crate)
// ---------------------------------------------------------------------

fn spawn_doctor(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_caduceus"))
        .args(args)
        .env_remove("CADUCEUS_CONFIG")
        .env_remove("CADUCEUS_LLM_BASE_URL")
        .env_remove("CADUCEUS_LLM_API_KEY")
        .env_remove("CADUCEUS_LLM_MODEL")
        .output()
        .expect("doctor spawns")
}

#[test]
fn p10_clap_conflicts_exit2() {
    for args in [
        vec!["doctor", "--llm-probe", "--config-check"],
        vec!["doctor", "--llm-probe", "--skip-canary"],
        vec!["doctor", "--llm-probe", "--canary-image", "img"],
        vec!["doctor", "--llm-probe", "--canary-command", "true"],
        vec!["doctor", "--record-thinking", "safe"],
        vec!["doctor", "--llm-probe", "--record-thinking", "bogus"],
    ] {
        let out = spawn_doctor(&args);
        assert_eq!(out.status.code(), Some(2), "clap conflict exits 2");
    }
    // The stored spelling n_a_thinking is a valid clap value
    // (help short-circuits before any config load or send).
    let out = spawn_doctor(&[
        "doctor",
        "--llm-probe",
        "--record-thinking",
        "n_a_thinking",
        "--help",
    ]);
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("n_a_thinking"),
        "clap value spelling is n_a_thinking"
    );
}

#[test]
fn p10_record_thinking_documented_values_parse() {
    // Every documented --record-thinking CLASS value parses
    // (docs/cli.md). Binary spawn with --help: clap validates
    // the value before help short-circuits, so a rejected
    // spelling exits 2 with no config load or send. Regression
    // pin: the multi-word values were rejected under clap's
    // kebab-case default before rename_all = "snake_case".
    for value in [
        "safe",
        "needs_preservation",
        "silent_off",
        "incompatible",
        "n_a_thinking",
    ] {
        let out = spawn_doctor(&[
            "doctor",
            "--llm-probe",
            "--record-thinking",
            value,
            "--help",
        ]);
        assert_eq!(out.status.code(), Some(0), "documented value parses");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains(value),
            "help lists the documented value spelling"
        );
    }
    // Kebab-case spellings are not accepted values.
    for value in ["needs-preservation", "silent-off"] {
        let out = spawn_doctor(&["doctor", "--llm-probe", "--record-thinking", value]);
        assert_eq!(out.status.code(), Some(2), "kebab spelling rejected");
    }
}

#[test]
fn binary_probe_without_in_process_engine_is_exit2() {
    // Binary-spawn half of P-09d: the CLI extraction is
    // Some(InProcess)-only, so a config with no in-process engine
    // selection probes nothing and exits 2 with config_fault.
    let dir = tempfile::tempdir().expect("tempdir");
    let config_path = dir.path().join("probe.yaml");
    std::fs::write(
        &config_path,
        "watched_repos: []\nsandbox:\n  image: \"caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"\n",
    )
    .expect("write minimal config");
    let out = Command::new(env!("CARGO_BIN_EXE_caduceus"))
        .args(["doctor", "--llm-probe", "--json"])
        .env("CADUCEUS_CONFIG", &config_path)
        .env("CADUCEUS_LLM_MODEL", "test-model")
        .env("CADUCEUS_LLM_BASE_URL", "http://127.0.0.1:9/v1")
        .env_remove("CADUCEUS_LLM_API_KEY")
        .output()
        .expect("doctor spawns");
    assert_eq!(out.status.code(), Some(2), "probe config fault exits 2");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let doc: Value = serde_json::from_str(&stdout).expect("probe JSON envelope on stdout");
    assert_eq!(doc["diagnostic"], json!("config_fault"));
    assert_eq!(doc["models"], json!([]), "no models probed on config fault");
}

// ---------------------------------------------------------------------
// P-11 attempts cap + P-14 retry accounting (scripted 429 storms)
// ---------------------------------------------------------------------

/// Mounts `logical_calls` rounds of [429, 429, 429, prose-200],
/// each response consumed exactly once, then a prose fallback.
/// Every logical `complete()` therefore spends exactly 4 sends.
async fn mount_retry_storm(server: &MockServer, logical_calls: usize) {
    for _ in 0..logical_calls {
        for _ in 0..3 {
            Mock::given(method("POST"))
                .and(path("/v1/chat/completions"))
                .and(OnceMatch {
                    used: AtomicBool::new(false),
                })
                .respond_with(status_template(429))
                .mount(server)
                .await;
        }
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(OnceMatch {
                used: AtomicBool::new(false),
            })
            .respond_with(ok_template(PROSE, false, false))
            .mount(server)
            .await;
    }
    mount_catch_all(server, ok_template(PROSE, false, false)).await;
}

#[tokio::test]
async fn p11_attempts_cap_24_partial_row_written() {
    let server = MockServer::start().await;
    // Six logical calls fit under the cap (3 tiers + auto +
    // forced + effort); the text call must be aborted by the cap.
    mount_retry_storm(&server, 6).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config(format!("{}/v1", server.uri()));
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.exit_code, 1);
    let bodies = received_bodies(&server).await;
    assert_eq!(
        outcome.report.models[0].attempts, 24,
        "cap aborts the matrix at 24 sends for the model"
    );
    assert_eq!(
        bodies.len(),
        24,
        "client counter delta equals wiremock-observed sends, retries included"
    );
    let row = load_row(dir.path(), &llm, "test-model");
    assert_eq!(row.attempts, 24, "partial row still written at the cap");
    assert_eq!(row.ladder_level, 3);
}

#[tokio::test]
async fn p14_retry_inside_complete_counts_as_attempts() {
    let server = MockServer::start().await;
    // First request overall 429s once; everything after behaves.
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(OnceMatch {
            used: AtomicBool::new(false),
        })
        .respond_with(status_template(429))
        .mount(&server)
        .await;
    mount_passing_gateway(&server, true).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config(format!("{}/v1", server.uri()));
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.exit_code, 0);
    let bodies = received_bodies(&server).await;
    assert_eq!(bodies.len(), 4, "one retry inside the strict complete()");
    assert_eq!(
        outcome.report.models[0].attempts, 4,
        "attempts count sends, including the retry"
    );
    let row = load_row(dir.path(), &llm, "test-model");
    assert_eq!(row.attempts, 4);
    assert_eq!(row.structured.strict, TierVerdict::Pass);
}

// ---------------------------------------------------------------------
// P-13 key-leakage sweep across surfaces and cases
// ---------------------------------------------------------------------

#[tokio::test]
async fn p13_key_leakage_sweep() {
    // Case mix: clean pass, 401, config fault. Sentinel and
    // fingerprint absent from human, JSON, warnings, and the
    // persisted file bytes; the derived row key contains neither.
    let mut surfaces: Vec<String> = Vec::new();

    let server = MockServer::start().await;
    mount_passing_gateway(&server, true).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config(format!("{}/v1", server.uri()));
    let outcome = probe(&llm, dir.path()).await;
    surfaces.push(outcome.report.render_human());
    surfaces.push(outcome.report.to_json().to_string());
    surfaces.extend(outcome.report.warnings.iter().cloned());
    let file_bytes = std::fs::read(capabilities_path(dir.path())).expect("row file");
    surfaces.push(String::from_utf8_lossy(&file_bytes).into_owned());
    let derived_key = row_key_for(&llm, "test-model");
    assert!(
        !derived_key.contains(SENTINEL_KEY),
        "derived row key must not contain the raw key"
    );
    assert!(
        !derived_key.contains(&key_fingerprint(Some(SENTINEL_KEY))),
        "derived row key must not embed the fingerprint verbatim"
    );

    let server = MockServer::start().await;
    mount_catch_all(&server, status_template(401)).await;
    let dir2 = tempfile::tempdir().expect("tempdir");
    let llm2 = llm_config(format!("{}/v1", server.uri()));
    let outcome2 = probe(&llm2, dir2.path()).await;
    surfaces.push(outcome2.report.render_human());
    surfaces.push(outcome2.report.to_json().to_string());

    let mut llm3 = llm_config("http://127.0.0.1:9/v1".to_string());
    llm3.model = None;
    let outcome3 = probe(&llm3, dir2.path()).await;
    surfaces.push(outcome3.report.render_human());
    surfaces.push(outcome3.report.to_json().to_string());

    assert_key_absent(&surfaces);
}

// ---------------------------------------------------------------------
// P-15 effort twins (W4): effort-400 is never a tier failure
// ---------------------------------------------------------------------

#[tokio::test]
async fn p15_effort_400_recorded_never_tier_failure() {
    // Effort rejected with 400: strict still passes at level 0,
    // effort_ok stays empty, exit 0.
    let server = MockServer::start().await;
    mount_shape(
        &server,
        is_strict_shape,
        ok_template(VALID_TINY, false, true),
    )
    .await;
    mount_shape(&server, is_auto_tools, ok_template("", true, true)).await;
    mount_shape(&server, has_effort, status_template(400)).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config(format!("{}/v1", server.uri()));
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.exit_code, 0);
    let row = load_row(dir.path(), &llm, "test-model");
    assert_eq!(row.structured.strict, TierVerdict::Pass);
    assert_eq!(row.ladder_level, 0, "effort rejection never moves the tier");
    assert!(row.effort_ok.is_empty(), "rejected effort is not recorded");

    // Twin: effort accepted — same tier/exit, effort recorded.
    let server = MockServer::start().await;
    mount_passing_gateway(&server, true).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config(format!("{}/v1", server.uri()));
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.exit_code, 0);
    let row = load_row(dir.path(), &llm, "test-model");
    assert_eq!(row.ladder_level, 0);
    assert_eq!(row.effort_ok, vec!["high".to_string()]);
}

// ---------------------------------------------------------------------
// P-16 usage twins (W5): absent is a shape, attempts stay exact
// ---------------------------------------------------------------------

#[tokio::test]
async fn p16_usage_absent_twin_and_present_twin() {
    let server = MockServer::start().await;
    mount_passing_gateway(&server, false).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config(format!("{}/v1", server.uri()));
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.exit_code, 0);
    let row = load_row(dir.path(), &llm, "test-model");
    assert_eq!(row.usage_shape, UsageShape::Absent);
    assert_eq!(
        row.attempts as usize,
        received_bodies(&server).await.len(),
        "attempts stay exact in the usage-absent cell"
    );
    assert!(row.attempts > 0, "attempts never reuse usage counts");

    let server = MockServer::start().await;
    mount_passing_gateway(&server, true).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config(format!("{}/v1", server.uri()));
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.exit_code, 0);
    let row = load_row(dir.path(), &llm, "test-model");
    assert_eq!(
        row.usage_shape,
        UsageShape::Reported,
        "usage-present twin reads reported, not absent"
    );
}

// ---------------------------------------------------------------------
// P-17 two-model rows and per-model caps
// ---------------------------------------------------------------------

#[tokio::test]
async fn p17_two_model_rows_distinct_and_shared_keys() {
    let server = MockServer::start().await;
    mount_passing_gateway(&server, true).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let mut llm = llm_config(format!("{}/v1", server.uri()));
    llm.verifier_model = Some("verifier-model".to_string());
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.exit_code, 0);
    assert_eq!(outcome.report.models.len(), 2);
    let loaded = load_capabilities(&capabilities_path(dir.path()));
    assert_eq!(loaded.file.rows.len(), 2);
    assert!(loaded
        .file
        .rows
        .contains_key(&row_key_for(&llm, "test-model")));
    assert!(loaded
        .file
        .rows
        .contains_key(&row_key_for(&llm, "verifier-model")));

    // Verifier string equal to primary shares the row.
    let dir = tempfile::tempdir().expect("tempdir");
    let mut llm = llm_config(format!("{}/v1", server.uri()));
    llm.verifier_model = Some("test-model".to_string());
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.report.models.len(), 1);
    let loaded = load_capabilities(&capabilities_path(dir.path()));
    assert_eq!(
        loaded.file.rows.len(),
        1,
        "equal model strings share one row"
    );
}

#[tokio::test]
async fn p17_per_model_caps_are_independent() {
    let server = MockServer::start().await;
    // Two models × six logical calls × four sends each.
    mount_retry_storm(&server, 12).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let mut llm = llm_config(format!("{}/v1", server.uri()));
    llm.verifier_model = Some("verifier-model".to_string());
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.report.models.len(), 2);
    assert_eq!(outcome.report.models[0].attempts, 24);
    assert_eq!(
        outcome.report.models[1].attempts, 24,
        "second model still probes fully after the first exhausts its cap"
    );
    assert_eq!(received_bodies(&server).await.len(), 48);
}

// ---------------------------------------------------------------------
// P-18 shipped params shape on every tier
// ---------------------------------------------------------------------

#[tokio::test]
async fn p18_parallel_tool_calls_only_on_tool_sends() {
    let server = MockServer::start().await;
    mount_shape(&server, is_strict_shape, ok_template(PROSE, false, true)).await;
    mount_shape(&server, is_nonstrict_shape, status_template(400)).await;
    mount_shape(
        &server,
        is_json_object_shape,
        ok_template(VALID_TINY, false, true),
    )
    .await;
    mount_shape(&server, is_auto_tools, ok_template("", false, true)).await;
    mount_shape(&server, is_forced_tools, ok_template("", true, true)).await;
    mount_shape(&server, has_effort, ok_template("ok", false, true)).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config(format!("{}/v1", server.uri()));
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.exit_code, 0);
    let bodies = received_bodies(&server).await;
    assert!(bodies.len() >= 5, "walk touched every tier");
    for body in &bodies {
        assert_parallel_tool_calls_shape(body);
    }
    let has_strict = bodies.iter().any(is_strict_shape);
    let has_forced = bodies.iter().any(is_forced_tools);
    assert!(has_strict && has_forced, "strict and forced sends observed");
    assert!(
        bodies.iter().any(|body| !has_tools(body)),
        "tool-less probe send observed"
    );
    assert!(
        bodies.iter().any(has_tools),
        "tool-bearing probe send observed"
    );
}

// ---------------------------------------------------------------------
// P-19 text-tier criterion, both directions (W6)
// ---------------------------------------------------------------------

#[tokio::test]
async fn p19_text_tier_criterion_both_directions() {
    assert!(judge_text_content(Some(
        "  {\"answer\":\"ok\",\"confidence\":90}  "
    )));
    assert!(!judge_text_content(Some(PROSE)));
    assert!(!judge_text_content(Some("{\"ok\":true}")));
    assert!(!judge_text_content(Some("{\"answer\":\"ok\"}")));
    assert!(!judge_text_content(Some(
        "{\"answer\":1,\"confidence\":90}"
    )));
    assert!(!judge_text_content(None));

    for (content, expect_pass) in [
        (format!("  {VALID_TINY}  "), true),
        (PROSE.to_string(), false),
    ] {
        let server = MockServer::start().await;
        mount_shape(&server, is_strict_shape, status_template(400)).await;
        mount_shape(&server, is_nonstrict_shape, status_template(400)).await;
        mount_shape(&server, is_json_object_shape, status_template(400)).await;
        mount_shape(&server, is_plain_text, ok_template(&content, false, true)).await;
        mount_shape(&server, is_auto_tools, ok_template("", true, true)).await;
        mount_shape(&server, has_effort, ok_template("ok", false, true)).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let llm = llm_config(format!("{}/v1", server.uri()));
        let outcome = probe(&llm, dir.path()).await;
        let _ = expect_pass; // criterion pinned via judge_text_content above
        assert_eq!(
            outcome.report.models[0].ladder_level,
            Some(3),
            "all structured tiers failed loud; level recorded as text"
        );
        assert_eq!(outcome.exit_code, 1);
        let row = load_row(dir.path(), &llm, "test-model");
        assert_eq!(row.structured.json_object, TierVerdict::FailLoud);
    }
}

// ---------------------------------------------------------------------
// P-F1 temp hardening (W7 exact outcome)
// ---------------------------------------------------------------------

#[test]
fn p_f1_mode_0600_born() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("llm-capabilities.json");
    atomic_write_0600(&path, b"{}").expect("0600 write succeeds");
    let mode = std::fs::metadata(&path)
        .expect("metadata")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600, "final file is mode 0600");
    assert!(path.exists());
}

#[test]
fn p_f1_symlink_at_temp_candidate_retries_fresh_candidate() {
    let dir = tempfile::tempdir().expect("tempdir");
    let outside = dir.path().join("outside.txt");
    std::fs::write(&outside, b"outside-bytes").expect("seed outside");
    let planted = dir.path().join("target.json.tmp.aaaaaaaaaaaaaaaa");
    std::os::unix::fs::symlink(&outside, &planted).expect("plant symlink");
    let target = dir.path().join("target.json");
    atomic_write_0600_with_suffixes_for_tests(
        &target,
        b"payload",
        &[
            "aaaaaaaaaaaaaaaa".to_string(),
            "bbbbbbbbbbbbbbbb".to_string(),
        ],
    )
    .expect("write succeeds via a fresh candidate");
    assert_eq!(std::fs::read(&target).expect("read target"), b"payload");
    assert_eq!(
        std::fs::read(&outside).expect("read outside"),
        b"outside-bytes",
        "planted symlink target untouched"
    );
    assert!(
        std::fs::symlink_metadata(&planted)
            .expect("metadata")
            .file_type()
            .is_symlink(),
        "planted symlink itself untouched"
    );
}

#[test]
fn p_f1_planted_regular_temp_never_reused() {
    let dir = tempfile::tempdir().expect("tempdir");
    let planted = dir.path().join("target.json.tmp.aaaaaaaaaaaaaaaa");
    std::fs::write(&planted, b"planted").expect("seed planted temp");
    std::fs::set_permissions(&planted, std::fs::Permissions::from_mode(0o644))
        .expect("loosen planted temp");
    let target = dir.path().join("target.json");
    atomic_write_0600_with_suffixes_for_tests(
        &target,
        b"payload",
        &[
            "aaaaaaaaaaaaaaaa".to_string(),
            "bbbbbbbbbbbbbbbb".to_string(),
        ],
    )
    .expect("write succeeds via a fresh candidate");
    assert_eq!(std::fs::read(&target).expect("read target"), b"payload");
    assert_eq!(
        std::fs::read(&planted).expect("read planted"),
        b"planted",
        "pre-existing temp never reused or truncated"
    );
}

#[test]
fn p_f1_orphan_temp_matches_recover_pattern() {
    let dir = tempfile::tempdir().expect("tempdir");
    let orphan = dir
        .path()
        .join("llm-capabilities.json.tmp.0123456789abcdef");
    std::fs::write(&orphan, b"orphan").expect("seed orphan");
    let removed = recover_temp_artifacts(dir.path()).expect("recover runs");
    assert!(removed >= 1, "hex16 temp is recovered");
    assert!(!orphan.exists(), "orphan removed");
}

#[test]
fn s2_final_path_symlink_replaced_never_written_through() {
    let dir = tempfile::tempdir().expect("tempdir");
    let outside = dir.path().join("outside.json");
    std::fs::write(&outside, b"keep-me").expect("seed outside");
    let target = dir.path().join(CAPABILITIES_FILE_NAME);
    std::os::unix::fs::symlink(&outside, &target).expect("plant final symlink");
    // Load refuses to read through the link.
    let loaded = load_capabilities(&target);
    assert!(loaded.file.rows.is_empty());
    assert!(loaded.warning.is_some(), "symlink load warns");
    // Save rename-replaces the link itself; outside bytes intact.
    let mut file = CapabilitiesFile::empty();
    let llm = llm_config("http://127.0.0.1:4000/v1".to_string());
    let _ = &llm;
    file.rows.insert(
        "ab".repeat(32),
        fabricate_row("http://127.0.0.1:4000/v1", "test-model"),
    );
    save_capabilities(&target, &file).expect("rename over the link succeeds");
    assert_eq!(std::fs::read(&outside).expect("outside"), b"keep-me");
    assert!(!std::fs::symlink_metadata(&target)
        .expect("metadata")
        .file_type()
        .is_symlink());
}

// ---------------------------------------------------------------------
// P-F2 snapshot enumeration (set equality)
// ---------------------------------------------------------------------

#[test]
fn p_f2_snapshot_copy_set_is_exact() {
    let dir = tempfile::tempdir().expect("tempdir");
    for name in [
        "config.yaml",
        "state.db",
        "state.db-wal",
        CAPABILITIES_FILE_NAME,
        "llm-capabilities.json.tmp.0123456789abcdef",
        "caduceus_env_abc.env",
        "state.json",
        "notes.txt",
    ] {
        std::fs::write(dir.path().join(name), b"x").expect("seed entry");
    }
    std::fs::create_dir(dir.path().join("oci-runs")).expect("seed oci dir");
    std::fs::create_dir(dir.path().join("capture")).expect("seed capture dir");
    let entries = snapshot_copy_entries(dir.path()).expect("enumerate copies");
    let names: Vec<String> = entries
        .iter()
        .map(|p| {
            p.file_name()
                .expect("file name")
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert_eq!(
        names,
        vec![
            "config.yaml".to_string(),
            "state.db".to_string(),
            "state.db-wal".to_string()
        ],
        "copy set is exactly config + state.db(+WAL)"
    );
    for excluded in [
        "llm-capabilities.json",
        "llm-capabilities.json.tmp.0123456789abcdef",
        "caduceus_env_run.env",
        "oci-runs",
        "capture",
    ] {
        assert!(
            is_snapshot_excluded_name(excluded),
            "every sensitive class is in the exclude list"
        );
    }
    assert!(!is_snapshot_excluded_name("state.db"));
}

// ---------------------------------------------------------------------
// P-CO concurrent writers (the merge half of P-CO)
// ---------------------------------------------------------------------

#[test]
fn p_co_concurrent_writers_never_tear_file() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = capabilities_path(dir.path());
    let make_file = |model: &str| {
        let mut file = CapabilitiesFile::empty();
        let key = row_key("http://127.0.0.1:4000/v1", model, "nokey");
        file.rows
            .insert(key, fabricate_row("http://127.0.0.1:4000/v1", model));
        file
    };
    let barrier = std::sync::Arc::new(Barrier::new(2));
    let mut handles = Vec::new();
    for model in ["model-a", "model-b"] {
        let barrier = barrier.clone();
        let path = path.clone();
        let file = make_file(model);
        handles.push(std::thread::spawn(move || {
            for _ in 0..4 {
                barrier.wait();
                save_capabilities(&path, &file).expect("concurrent save succeeds");
            }
        }));
    }
    for handle in handles {
        handle.join().expect("writer thread");
    }
    let loaded = load_capabilities(&path);
    assert!(!loaded.unknown_schema);
    assert!(
        loaded.warning.is_none(),
        "final file parses as a valid envelope"
    );
    assert_eq!(loaded.dropped_rows, 0);
    let mode = std::fs::metadata(&path)
        .expect("metadata")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600, "0600 survives rename-over races");
}

// ---------------------------------------------------------------------
// S3 key derivation & origin normalisation
// ---------------------------------------------------------------------

#[test]
fn s3_origin_normalisation_twin_and_key_derivation() {
    assert_eq!(
        normalise_origin("https://Example.COM:443/v1/"),
        normalise_origin("https://example.com/v1"),
        "default port and case produce one origin"
    );
    assert_eq!(
        normalise_origin("https://example.com/v1"),
        Some("https://example.com/v1".to_string())
    );
    assert_eq!(normalise_origin("https://user:pass@example.com/v1"), None);
    assert_eq!(normalise_origin("https://example.com/v1?q=1"), None);
    assert_eq!(normalise_origin("ftp://example.com/v1"), None);

    let key = row_key("https://example.com/v1", "m", "nokey");
    assert_eq!(key.len(), 64);
    assert_eq!(key, row_key("https://example.com/v1", "m", "nokey"));
    assert_ne!(key, row_key("https://example.com/v1", "other", "nokey"));
    assert_ne!(
        key,
        row_key(
            "https://example.com/v1",
            "m",
            &key_fingerprint(Some(SENTINEL_KEY))
        ),
        "tenant fingerprint participates in the derivation"
    );
    assert_eq!(key_fingerprint(None), "nokey");
    assert_eq!(key_fingerprint(Some(SENTINEL_KEY)).len(), 16);

    // Display renders scheme+host+port from the parsed URL, even
    // for a hand-edited stored origin.
    assert_eq!(
        display_origin("https://user:pass@secret.example:8443/v1/deep?q=1"),
        "https://secret.example:8443"
    );
}

// ---------------------------------------------------------------------
// S4 load robustness: corrupt / oversize / unknown schema /
// hand-edited rows / merge-never-raises
// ---------------------------------------------------------------------

#[test]
fn s4_corrupt_and_oversize_load_empty_never_wedge() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = capabilities_path(dir.path());
    std::fs::write(&path, b"not json").expect("seed corrupt");
    let loaded = load_capabilities(&path);
    assert!(loaded.file.rows.is_empty());
    assert!(
        loaded
            .warning
            .as_deref()
            .is_some_and(|w| w.contains("corrupt")),
        "corrupt file warns"
    );
    // A subsequent save overwrites the garbage cleanly.
    save_capabilities(&path, &CapabilitiesFile::empty()).expect("save over corrupt succeeds");

    std::fs::write(
        &path,
        vec![b'x'; (MAX_CAPABILITIES_FILE_BYTES + 1) as usize],
    )
    .expect("seed oversize");
    let loaded = load_capabilities(&path);
    assert!(loaded.file.rows.is_empty());
    assert!(
        loaded
            .warning
            .as_deref()
            .is_some_and(|w| w.contains("exceeds")),
        "oversize file warns"
    );
}

#[tokio::test]
async fn s4_unknown_schema_refuses_persist_bytes_unchanged() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = capabilities_path(dir.path());
    let fixture = br#"{"schema":99,"ladder_version":1,"probe_version":1,"rows":{}}"#;
    std::fs::write(&path, fixture).expect("seed future schema");
    let server = MockServer::start().await;
    mount_passing_gateway(&server, true).await;
    let llm = llm_config(format!("{}/v1", server.uri()));
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.exit_code, 1, "refused persist is never exit 0");
    assert_eq!(
        outcome.report.diagnostic.as_deref(),
        Some("record_write_failed")
    );
    assert_eq!(
        std::fs::read(&path).expect("read fixture back"),
        fixture,
        "newer schema file bytes are unchanged"
    );
}

// ---------------------------------------------------------------------
// Capabilities dropped-rows count surfaced
// ---------------------------------------------------------------------

#[tokio::test]
async fn s3_dropped_rows_surfaced_in_both_forms() {
    // Invalid capabilities rows are counted at load; the
    // run-level count rides both probe report forms (human line +
    // JSON key), always present.
    let server = MockServer::start().await;
    mount_passing_gateway(&server, true).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config(format!("{}/v1", server.uri()));
    let origin = normalise_origin(llm.base_url.as_deref().unwrap_or_default()).expect("origin");
    // One valid row, plus two invalid rows spliced into the file:
    // a valid key carrying an invalid row body (userinfo origin,
    // impossible ladder), and a row under a malformed key.
    let mut file = CapabilitiesFile::empty();
    file.rows.insert(
        row_key_for(&llm, "test-model"),
        fabricate_row(&origin, "test-model"),
    );
    save_capabilities(&capabilities_path(dir.path()), &file).expect("seed good row");
    let path = capabilities_path(dir.path());
    let mut value: Value =
        serde_json::from_slice(&std::fs::read(&path).expect("read seed")).expect("seed json");
    let mut bad_body = fabricate_row("https://user:pass@host.example/v1", "bad-model");
    bad_body.ladder_level = 9;
    value["rows"]["cd".repeat(32)] = serde_json::to_value(&bad_body).expect("bad row value");
    value["rows"]["not-a-row-key"] =
        serde_json::to_value(fabricate_row(&origin, "other-model")).expect("bad key row");
    std::fs::write(
        &path,
        serde_json::to_vec_pretty(&value).expect("encode fixture"),
    )
    .expect("write fixture");
    // Load-side counting (existing contract, reused not duplicated).
    assert_eq!(
        load_capabilities(&path).dropped_rows,
        2,
        "two invalid rows counted at load"
    );

    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.exit_code, 0);
    assert_eq!(
        outcome.report.to_json()["capabilities_dropped_rows"],
        json!(2),
        "JSON form surfaces the dropped-rows count"
    );
    let human = outcome.report.render_human();
    assert!(
        human.contains("capabilities dropped rows: 2"),
        "human form surfaces the dropped-rows count: {human}"
    );
    assert_key_absent(&[human, outcome.report.to_json().to_string()]);
}

#[tokio::test]
async fn s3_zero_dropped_rows_present_in_both_forms() {
    // Zero case: the key/line is present as explicit 0 in both
    // forms (the dropped_params_dropped always-emitted precedent).
    let server = MockServer::start().await;
    mount_passing_gateway(&server, true).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config(format!("{}/v1", server.uri()));
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.exit_code, 0);
    assert_eq!(
        outcome.report.to_json()["capabilities_dropped_rows"],
        json!(0),
        "zero-case JSON key present as 0"
    );
    let human = outcome.report.render_human();
    assert!(
        human.contains("capabilities dropped rows: 0"),
        "zero-case human line present as 0: {human}"
    );
}

#[tokio::test]
async fn s3_config_fault_report_carries_zero_dropped_rows() {
    // Always-present includes the config-fault early return,
    // which never loads the capabilities file.
    let dir = tempfile::tempdir().expect("tempdir");
    let mut llm = llm_config("http://127.0.0.1:9/v1".to_string());
    llm.model = None;
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.exit_code, 2);
    assert_eq!(
        outcome.report.to_json()["capabilities_dropped_rows"],
        json!(0),
        "config-fault report carries the zero count"
    );
    assert!(
        outcome
            .report
            .render_human()
            .contains("capabilities dropped rows: 0"),
        "config-fault human form carries the zero count"
    );
}

#[test]
fn s4_hand_edited_invalid_row_dropped_whole() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = capabilities_path(dir.path());
    let mut file = CapabilitiesFile::empty();
    let good_key = row_key("http://127.0.0.1:4000/v1", "good-model", "nokey");
    file.rows.insert(
        good_key.clone(),
        fabricate_row("http://127.0.0.1:4000/v1", "good-model"),
    );
    save_capabilities(&path, &file).expect("save good row");
    // Splice in a hand-edited row whose origin carries userinfo.
    let mut value: Value =
        serde_json::from_slice(&std::fs::read(&path).expect("read")).expect("parse");
    let mut bad = fabricate_row("https://user:pass@host.example/v1", "bad-model");
    bad.ladder_level = 9;
    value["rows"]["cd".repeat(32)] = serde_json::to_value(&bad).expect("bad row value");
    std::fs::write(&path, serde_json::to_vec(&value).expect("write")).expect("write back");
    let loaded = load_capabilities(&path);
    assert_eq!(loaded.dropped_rows, 1, "invalid row dropped whole");
    assert_eq!(loaded.file.rows.len(), 1);
    assert!(loaded.file.rows.contains_key(&good_key));
}

// ---------------------------------------------------------------------
// S8 strikes: defined zeroed, never read for exit codes, displayed
// ---------------------------------------------------------------------

#[tokio::test]
async fn s8_strikes_zeroed_by_probe_exit_unchanged_displayed() {
    for seeded_strikes in [2u8, 0u8] {
        let server = MockServer::start().await;
        mount_passing_gateway(&server, true).await;
        let dir = tempfile::tempdir().expect("tempdir");
        let llm = llm_config(format!("{}/v1", server.uri()));
        // Hand-seed a strikes=2 row for this exact key.
        let origin = normalise_origin(llm.base_url.as_deref().unwrap_or_default()).expect("origin");
        let mut seeded = fabricate_row(&origin, "test-model");
        seeded.suspect_strikes = seeded_strikes;
        seeded.suspect_first_at = Some("2026-01-01T00:00:00Z".to_string());
        seeded.suspect_last_at = Some("2026-01-02T00:00:00Z".to_string());
        let mut file = CapabilitiesFile::empty();
        file.rows.insert(row_key_for(&llm, "test-model"), seeded);
        save_capabilities(&capabilities_path(dir.path()), &file).expect("seed strikes");

        let outcome = probe(&llm, dir.path()).await;
        assert_eq!(outcome.exit_code, 0, "strikes never move the exit class");
        assert_eq!(
            outcome.report.models[0].suspect_strikes, seeded_strikes,
            "display reads the pre-probe row strikes"
        );
        let row = load_row(dir.path(), &llm, "test-model");
        assert_eq!(row.suspect_strikes, 0, "fresh probe writes zeroed strikes");
        assert_eq!(row.suspect_first_at, None);
        assert_eq!(row.suspect_last_at, None);
    }
    // Display columns exist in the human table (B3).
    let server = MockServer::start().await;
    mount_passing_gateway(&server, true).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config(format!("{}/v1", server.uri()));
    let outcome = probe(&llm, dir.path()).await;
    let human = outcome.report.render_human();
    assert!(
        human.contains("strikes: 0"),
        "strike columns render by default"
    );
    assert!(human.contains("first -"), "suspect timestamps render");
}

// ---------------------------------------------------------------------
// S4 timestamp shape: non-RFC3339 row timestamps drop whole
// ---------------------------------------------------------------------

#[tokio::test]
async fn s4_non_rfc3339_timestamp_rows_drop_whole() {
    let poison = format!("{CANARY}\nnot-a-timestamp");
    for field in 0..4 {
        let dir = tempfile::tempdir().expect("tempdir");
        let llm = llm_config("http://127.0.0.1:9/v1".to_string());
        let origin = normalise_origin("http://127.0.0.1:9/v1").expect("origin normalises");
        let mut row = fabricate_row(&origin, "test-model");
        match field {
            0 => row.probed_at = poison.clone(),
            1 => row.live_bumped_at = Some(poison.clone()),
            2 => row.suspect_first_at = Some(poison.clone()),
            _ => row.suspect_last_at = Some(poison.clone()),
        }
        let mut file = CapabilitiesFile::empty();
        file.rows.insert(row_key_for(&llm, "test-model"), row);
        save_capabilities(&capabilities_path(dir.path()), &file).expect("seed poisoned file");
        let loaded = load_capabilities(&capabilities_path(dir.path()));
        assert_eq!(
            loaded.file.rows.len(),
            0,
            "non-RFC3339 timestamp row dropped whole"
        );
        assert_eq!(loaded.dropped_rows, 1, "poisoned row counted as dropped");
    }

    // Surface half: a poisoned incumbent never reaches probe
    // output — the row drops at load and the fresh probe writes
    // a clean row.
    let server = MockServer::start().await;
    mount_passing_gateway(&server, true).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config(format!("{}/v1", server.uri()));
    let origin = normalise_origin(&format!("{}/v1", server.uri())).expect("origin normalises");
    let mut row = fabricate_row(&origin, "test-model");
    row.suspect_first_at = Some(poison.clone());
    let mut file = CapabilitiesFile::empty();
    file.rows.insert(row_key_for(&llm, "test-model"), row);
    save_capabilities(&capabilities_path(dir.path()), &file).expect("seed poisoned file");
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.exit_code, 0);
    let file_bytes =
        String::from_utf8_lossy(&std::fs::read(capabilities_path(dir.path())).expect("row file"))
            .into_owned();
    assert_canary_absent(&[
        outcome.report.render_human(),
        outcome.report.to_json().to_string(),
        outcome.report.warnings.join("\n"),
        file_bytes,
    ]);
}

// ---------------------------------------------------------------------
// S9 persist failure after successful sends: never exit 0
// ---------------------------------------------------------------------

#[tokio::test]
async fn s9_persist_failure_is_exit1_never_exit0() {
    let server = MockServer::start().await;
    mount_passing_gateway(&server, true).await;
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o500))
        .expect("make state dir read-only");
    let llm = llm_config(format!("{}/v1", server.uri()));
    let outcome = probe(&llm, dir.path()).await;
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
        .expect("restore permissions");
    assert_eq!(
        outcome.exit_code, 1,
        "successful sends + failed persist is exit 1"
    );
    assert_eq!(
        outcome.report.diagnostic.as_deref(),
        Some("record_write_failed")
    );
    // The probe really did spend sends before failing to persist.
    assert!(!received_bodies(&server).await.is_empty());
}

// ---------------------------------------------------------------------
// S13 foreign-origin prune on probe write
// ---------------------------------------------------------------------

#[tokio::test]
async fn s13_probe_write_prunes_foreign_origin_rows() {
    let dir = tempfile::tempdir().expect("tempdir");
    let foreign_origin = "https://other.example/v1";
    let mut file = CapabilitiesFile::empty();
    file.rows.insert(
        row_key(foreign_origin, "test-model", "nokey"),
        fabricate_row(foreign_origin, "test-model"),
    );
    save_capabilities(&capabilities_path(dir.path()), &file).expect("seed foreign row");

    let server = MockServer::start().await;
    mount_passing_gateway(&server, true).await;
    let llm = llm_config(format!("{}/v1", server.uri()));
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.exit_code, 0);
    let loaded = load_capabilities(&capabilities_path(dir.path()));
    assert_eq!(
        loaded.file.rows.len(),
        1,
        "foreign-origin row pruned on probe write"
    );
    assert!(loaded
        .file
        .rows
        .contains_key(&row_key_for(&llm, "test-model")));
}

// ---------------------------------------------------------------------
// Thinking deposit (Amendment D) + D5 spelling surfaces
// ---------------------------------------------------------------------

#[tokio::test]
async fn deposit_records_thinking_with_n_a_spelling() {
    let server = MockServer::start().await;
    mount_passing_gateway(&server, true).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config(format!("{}/v1", server.uri()));
    let outcome = probe_with_thinking(&llm, dir.path(), Some(ThinkingClass::NaThinking)).await;
    assert_eq!(outcome.exit_code, 0);
    let row = load_row(dir.path(), &llm, "test-model");
    assert_eq!(row.thinking, ThinkingClass::NaThinking);
    let bytes = std::fs::read(capabilities_path(dir.path())).expect("row file");
    assert!(
        String::from_utf8_lossy(&bytes).contains("n_a_thinking"),
        "stored spelling is n_a_thinking"
    );
    assert_eq!(outcome.report.models[0].thinking, ThinkingClass::NaThinking);
}

#[tokio::test]
async fn deposit_save_failure_report_never_claims_class() {
    // Deposit-report integrity: when the deposit cannot
    // persist, the report stays Unprobed — it must not claim
    // a class disk does not hold (the S2 evidence loop reads
    // this report), and the incumbent class is untouched.
    let server = MockServer::start().await;
    mount_passing_gateway(&server, true).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config(format!("{}/v1", server.uri()));
    let origin = normalise_origin(llm.base_url.as_deref().unwrap_or_default()).expect("origin");
    let mut seeded = fabricate_row(&origin, "test-model");
    seeded.thinking = ThinkingClass::Safe;
    let mut file = CapabilitiesFile::empty();
    file.rows.insert(row_key_for(&llm, "test-model"), seeded);
    save_capabilities(&capabilities_path(dir.path()), &file).expect("seed incumbent");
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o500))
        .expect("make state dir read-only");
    let outcome =
        probe_with_thinking(&llm, dir.path(), Some(ThinkingClass::NeedsPreservation)).await;
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
        .expect("restore permissions");
    assert_eq!(outcome.exit_code, 1);
    assert_eq!(
        outcome.report.diagnostic.as_deref(),
        Some("record_write_failed")
    );
    assert_eq!(
        outcome.report.models[0].thinking,
        ThinkingClass::Unprobed,
        "an unpersisted deposit is never claimed in the report"
    );
    let row = load_row(dir.path(), &llm, "test-model");
    assert_eq!(
        row.thinking,
        ThinkingClass::Safe,
        "incumbent class untouched by the failed deposit"
    );
}

#[tokio::test]
async fn deposit_unknown_schema_report_stays_unprobed() {
    // Unknown-schema refusal with a deposit requested: exit 1
    // record_write_failed, bytes unchanged, report Unprobed.
    let dir = tempfile::tempdir().expect("tempdir");
    let path = capabilities_path(dir.path());
    let fixture = br#"{"schema":99,"ladder_version":1,"probe_version":1,"rows":{}}"#;
    std::fs::write(&path, fixture).expect("seed future schema");
    let server = MockServer::start().await;
    mount_passing_gateway(&server, true).await;
    let llm = llm_config(format!("{}/v1", server.uri()));
    let outcome = probe_with_thinking(&llm, dir.path(), Some(ThinkingClass::Safe)).await;
    assert_eq!(outcome.exit_code, 1);
    assert_eq!(
        outcome.report.diagnostic.as_deref(),
        Some("record_write_failed")
    );
    assert_eq!(
        outcome.report.models[0].thinking,
        ThinkingClass::Unprobed,
        "a refused deposit is never claimed in the report"
    );
    assert_eq!(
        std::fs::read(&path).expect("read fixture back"),
        fixture,
        "newer schema file bytes are unchanged"
    );
}

#[tokio::test]
async fn deposit_without_probed_row_fabricates_nothing() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    drop(listener);
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config(format!("http://127.0.0.1:{port}/v1"));
    let outcome = probe_with_thinking(&llm, dir.path(), Some(ThinkingClass::Safe)).await;
    assert_eq!(outcome.exit_code, 1);
    assert_eq!(
        outcome.report.diagnostic.as_deref(),
        Some("llm_unavailable"),
        "unreachable deposit keeps the transport diagnostic"
    );
    assert!(
        outcome
            .report
            .warnings
            .iter()
            .any(|warning| warning == "no probed row available for thinking deposit"),
        "skipped deposit is warned"
    );
    assert!(
        !capabilities_path(dir.path()).exists(),
        "deposit never fabricates a probed row"
    );
}

#[tokio::test]
async fn deposit_config_origin_inherits_exit2_with_skip_warning() {
    // Counterexample pin: a config-origin no-row keeps exit 2 +
    // config_fault under a deposit request — the deposit flag
    // never downgrades the originating exit.
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config("http://127.0.0.1:9/v1".to_string());
    let outcome = run_probe(
        &llm,
        false,
        dir.path(),
        Some(ThinkingClass::Safe),
        Duration::ZERO,
    )
    .await;
    assert_eq!(outcome.exit_code, 2);
    assert_eq!(outcome.report.diagnostic.as_deref(), Some("config_fault"));
    assert!(
        outcome
            .report
            .warnings
            .iter()
            .any(|warning| warning == "no probed row available for thinking deposit"),
        "skipped deposit is warned on the config path"
    );
    assert!(!capabilities_path(dir.path()).exists());
}

#[tokio::test]
async fn deposit_class_never_alters_exit() {
    let server = MockServer::start().await;
    mount_passing_gateway(&server, true).await;
    for class in [
        ThinkingClass::Safe,
        ThinkingClass::NeedsPreservation,
        ThinkingClass::SilentOff,
        ThinkingClass::Incompatible,
        ThinkingClass::NaThinking,
    ] {
        let dir = tempfile::tempdir().expect("tempdir");
        let llm = llm_config(format!("{}/v1", server.uri()));
        let outcome = probe_with_thinking(&llm, dir.path(), Some(class)).await;
        assert_eq!(outcome.exit_code, 0, "deposit class never alters exit");
        assert_eq!(
            outcome.report.diagnostic, None,
            "deposit class never alters diagnostic"
        );
        assert!(
            !outcome
                .report
                .warnings
                .iter()
                .any(|warning| warning == "no probed row available for thinking deposit"),
            "deposited model carries no skip warning"
        );
        let row = load_row(dir.path(), &llm, "test-model");
        assert_eq!(row.thinking, class, "class recorded as deposited");
        assert_eq!(outcome.report.models[0].thinking, class);
    }
}

fn is_verifier_model(body: &Value) -> bool {
    body["model"] == json!("verifier-model")
}

#[tokio::test]
async fn deposit_partial_skip_warns_and_deposits_present_model() {
    let server = MockServer::start().await;
    // Verifier model is refused with 401 on every send; the
    // primary model probes cleanly against the passing shapes.
    mount_shape(&server, is_verifier_model, status_template(401)).await;
    mount_passing_gateway(&server, true).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let mut llm = llm_config(format!("{}/v1", server.uri()));
    llm.verifier_model = Some("verifier-model".to_string());
    let outcome = probe_with_thinking(&llm, dir.path(), Some(ThinkingClass::Safe)).await;
    assert_eq!(outcome.exit_code, 1);
    assert_eq!(
        outcome.report.diagnostic.as_deref(),
        Some("llm_unavailable"),
        "skipped verifier keeps the transport diagnostic"
    );
    assert!(
        outcome
            .report
            .warnings
            .iter()
            .any(|warning| warning == "no probed row available for thinking deposit"),
        "partial skip is warned"
    );
    let row = load_row(dir.path(), &llm, "test-model");
    assert_eq!(row.thinking, ThinkingClass::Safe, "present model deposited");
    let loaded = load_capabilities(&capabilities_path(dir.path()));
    assert!(
        !loaded
            .file
            .rows
            .contains_key(&row_key_for(&llm, "verifier-model")),
        "refused model wrote no row"
    );
}

// ---------------------------------------------------------------------
// S7 cleartext-HTTP advisory (doctor --config-check, exit unchanged)
// ---------------------------------------------------------------------

fn run_config_check(
    base_url: Option<&str>,
    api_key: Option<&str>,
    json: bool,
) -> std::process::Output {
    let dir = tempfile::tempdir().expect("tempdir");
    let config_path = dir.path().join("clean.yaml");
    std::fs::write(
        &config_path,
        "watched_repos: []\nreview:\n  engine: in_process\n",
    )
    .expect("write clean config");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_caduceus"));
    cmd.args(["doctor", "--config-check", "--config"])
        .arg(&config_path)
        .env("CADUCEUS_LLM_MODEL", "test-model")
        .env_remove("CADUCEUS_CONFIG");
    if json {
        cmd.arg("--json");
    }
    match base_url {
        Some(value) => {
            cmd.env("CADUCEUS_LLM_BASE_URL", value);
        }
        None => {
            cmd.env_remove("CADUCEUS_LLM_BASE_URL");
        }
    }
    match api_key {
        Some(value) => {
            cmd.env("CADUCEUS_LLM_API_KEY", value);
        }
        None => {
            cmd.env_remove("CADUCEUS_LLM_API_KEY");
        }
    }
    cmd.output().expect("doctor --config-check runs")
}

fn advisory_warnings(out: &std::process::Output) -> Vec<String> {
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let value: Value = serde_json::from_str(&stdout).expect("config-check JSON parses");
    value["warnings"]
        .as_array()
        .expect("warnings array")
        .iter()
        .map(|w| w.as_str().unwrap_or_default().to_string())
        .collect()
}

#[test]
fn s7_advisory_loopback_lan_public_and_absences() {
    // Loopback + key: informational wording, exit unchanged (0).
    let out = run_config_check(Some("http://127.0.0.1:4000/v1"), Some(SENTINEL_KEY), true);
    assert_eq!(
        out.status.code(),
        Some(0),
        "advisory never changes the exit"
    );
    let warnings = advisory_warnings(&out);
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("loopback") && w.contains("key stays on this host")),
        "loopback advisory present"
    );
    assert_key_absent(&[
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    ]);

    // LAN + key: LAN wording, host-only rendering, path never shown.
    let out = run_config_check(
        Some("http://192.168.1.5:4000/secretpath"),
        Some(SENTINEL_KEY),
        true,
    );
    assert_eq!(out.status.code(), Some(0));
    let warnings = advisory_warnings(&out);
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("traverse the LAN unencrypted")),
        "LAN advisory present"
    );
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("http://192.168.1.5:4000")),
        "origin rendered scheme+host+port"
    );
    assert!(
        !warnings.iter().any(|w| w.contains("secretpath")),
        "deployment path never displayed"
    );

    // Public http + key: will-be-refused wording.
    let out = run_config_check(Some("http://example.com:8080/v1"), Some(SENTINEL_KEY), true);
    let warnings = advisory_warnings(&out);
    assert!(
        warnings.iter().any(|w| w.contains("will refuse")),
        "public-host advisory present"
    );

    // https + key: absent.
    let out = run_config_check(Some("https://example.com/v1"), Some(SENTINEL_KEY), true);
    let warnings = advisory_warnings(&out);
    assert!(
        !warnings.iter().any(|w| w.contains("cleartext")),
        "https carries no advisory"
    );

    // http without key: absent.
    let out = run_config_check(Some("http://127.0.0.1:4000/v1"), None, true);
    let warnings = advisory_warnings(&out);
    assert!(
        !warnings.iter().any(|w| w.contains("loopback")),
        "no key, no advisory"
    );

    // Unparseable base URL: absent, no panic, exit unchanged.
    let out = run_config_check(Some("not a url"), Some(SENTINEL_KEY), true);
    assert_eq!(out.status.code(), Some(0));
    let warnings = advisory_warnings(&out);
    assert!(
        !warnings.iter().any(|w| w.contains("cleartext http")),
        "unparseable base URL carries no advisory"
    );

    // Human surface: the loopback line renders with the warning prefix.
    let out = run_config_check(Some("http://127.0.0.1:4000/v1"), Some(SENTINEL_KEY), false);
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("warning: CADUCEUS_LLM_BASE_URL is http:// loopback"),
        "human advisory line present"
    );
    assert_key_absent(&[stdout.into_owned()]);
}

// ---------------------------------------------------------------------
// Envelope shape sanity (row file written by the probe)
// ---------------------------------------------------------------------

#[tokio::test]
async fn envelope_shape_and_zeroed_strike_fields() {
    let server = MockServer::start().await;
    mount_passing_gateway(&server, true).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config(format!("{}/v1", server.uri()));
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.exit_code, 0);
    let bytes = std::fs::read(capabilities_path(dir.path())).expect("row file");
    let value: Value = serde_json::from_slice(&bytes).expect("envelope parses");
    assert_eq!(value["schema"], json!(1));
    assert_eq!(value["ladder_version"], json!(1));
    assert_eq!(value["probe_version"], json!(1));
    let rows: BTreeMap<String, Value> =
        serde_json::from_value(value["rows"].clone()).expect("rows map");
    assert_eq!(rows.len(), 1);
    let row = rows.values().next().expect("one row");
    assert_eq!(
        row["suspect_strikes"],
        json!(0),
        "strikes defined zeroed in #504"
    );
    assert_eq!(row["suspect_first_at"], Value::Null);
    assert_eq!(row["suspect_last_at"], Value::Null);
    assert_eq!(row["source"], json!("probe"));
    assert_eq!(row["thinking"], json!("unprobed"));
    assert_eq!(row["structured"]["strict"], json!("pass"));
    let mode = std::fs::metadata(capabilities_path(dir.path()))
        .expect("metadata")
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600, "persisted file is mode 0600");
    assert!(
        !dir.path().join("doctor.json").exists(),
        "probe mode writes no readiness doctor.json"
    );
    assert_key_absent(&[String::from_utf8_lossy(&bytes).into_owned()]);
}

// ---------------------------------------------------------------------
// S5 canary poison sweep (allowlist) + S6 exact wire bodies
// ---------------------------------------------------------------------

const CANARY: &str = "CANARY-SECRET-7f39";

fn assert_canary_absent(surfaces: &[String]) {
    for surface in surfaces {
        assert!(
            !surface.contains(CANARY),
            "canary token leaked into an output surface"
        );
        assert!(
            !surface.contains("sk-AAAAAAAAAAAAAAAAAAAA"),
            "key-shaped poison leaked into an output surface"
        );
    }
}

#[tokio::test]
async fn s5_canary_poison_never_reaches_any_surface() {
    // Cell 1: FAIL-DROP prose + key-shaped poison on the strict
    // tier, canary echo in tool-call arguments, gateway-named
    // response model. All poison must vanish; verdicts record.
    let server = MockServer::start().await;
    mount_shape(
        &server,
        is_strict_shape,
        ok_template(
            &format!("{CANARY} sk-AAAAAAAAAAAAAAAAAAAA here is prose"),
            false,
            true,
        ),
    )
    .await;
    mount_shape(
        &server,
        is_nonstrict_shape,
        ok_template(VALID_TINY, false, true),
    )
    .await;
    // Auto-tools call whose arguments echo the canary: parsed
    // for shape only, never persisted or displayed.
    let mut tool_body = completion_body("", true, true);
    tool_body["choices"][0]["message"]["tool_calls"][0]["function"]["arguments"] =
        json!(format!("{{\"value\":\"{CANARY}\"}}"));
    mount_shape(
        &server,
        is_auto_tools,
        ResponseTemplate::new(200).set_body_json(tool_body),
    )
    .await;
    mount_shape(&server, has_effort, ok_template("ok", false, true)).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config(format!("{}/v1", server.uri()));
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.exit_code, 0);
    let row = load_row(dir.path(), &llm, "test-model");
    assert_eq!(row.structured.strict, TierVerdict::FailDrop);
    assert_eq!(row.model, "test-model", "configured model string only");
    let file_bytes =
        String::from_utf8_lossy(&std::fs::read(capabilities_path(dir.path())).expect("row file"))
            .into_owned();
    assert_canary_absent(&[
        outcome.report.render_human(),
        outcome.report.to_json().to_string(),
        file_bytes,
    ]);

    // Cell 2: gateway-returned model string is canary-bearing —
    // the row keeps the configured model only.
    let server = MockServer::start().await;
    let mut body = completion_body(VALID_TINY, false, true);
    body["model"] = json!(CANARY);
    mount_shape(
        &server,
        is_strict_shape,
        ResponseTemplate::new(200).set_body_json(body),
    )
    .await;
    mount_shape(&server, is_auto_tools, ok_template("", true, true)).await;
    mount_shape(&server, has_effort, ok_template("ok", false, true)).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config(format!("{}/v1", server.uri()));
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.exit_code, 0);
    let row = load_row(dir.path(), &llm, "test-model");
    assert_eq!(row.model, "test-model");
    assert_canary_absent(&[
        outcome.report.render_human(),
        outcome.report.to_json().to_string(),
    ]);

    // Cell 3: 401 error body carrying canary + key shapes —
    // never excerpted anywhere.
    let server = MockServer::start().await;
    let mut err_body = completion_body("", false, false);
    err_body["error"] = json!(format!(
        "{CANARY} Authorization: Bearer sk-AAAAAAAAAAAAAAAAAAAA"
    ));
    mount_catch_all(&server, ResponseTemplate::new(401).set_body_json(err_body)).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config(format!("{}/v1", server.uri()));
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.exit_code, 1);
    assert_canary_absent(&[
        outcome.report.render_human(),
        outcome.report.to_json().to_string(),
        outcome.report.warnings.join("\n"),
    ]);

    // Cell 4: string/canary-typed usage alongside valid content —
    // tolerant extraction reports usage absent and the tiers
    // still pass on content.
    let server = MockServer::start().await;
    let poison_usage = json!({
        "prompt_tokens": CANARY,
        "completion_tokens": "7",
        "total_tokens": "eighteen"
    });
    let mut strict_body = completion_body(VALID_TINY, false, false);
    strict_body["usage"] = poison_usage.clone();
    mount_shape(
        &server,
        is_strict_shape,
        ResponseTemplate::new(200).set_body_json(strict_body),
    )
    .await;
    let mut auto_body = completion_body("", true, false);
    auto_body["usage"] = poison_usage.clone();
    mount_shape(
        &server,
        is_auto_tools,
        ResponseTemplate::new(200).set_body_json(auto_body),
    )
    .await;
    let mut effort_body = completion_body("ok", false, false);
    effort_body["usage"] = poison_usage;
    mount_shape(
        &server,
        has_effort,
        ResponseTemplate::new(200).set_body_json(effort_body),
    )
    .await;
    let dir = tempfile::tempdir().expect("tempdir");
    let llm = llm_config(format!("{}/v1", server.uri()));
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.exit_code, 0);
    let row = load_row(dir.path(), &llm, "test-model");
    assert_eq!(row.structured.strict, TierVerdict::Pass);
    assert_eq!(row.usage_shape, UsageShape::Absent);
    let file_bytes =
        String::from_utf8_lossy(&std::fs::read(capabilities_path(dir.path())).expect("row file"))
            .into_owned();
    assert_canary_absent(&[
        outcome.report.render_human(),
        outcome.report.to_json().to_string(),
        outcome.report.warnings.join("\n"),
        file_bytes,
    ]);
}

/// Sets an env var for the scope and restores the prior value
/// on drop — including panic unwind (a bare `set_var`
/// would leak the marker into sibling tests sharing the process).
struct EnvGuard {
    key: &'static str,
    prior: Option<String>,
}

impl EnvGuard {
    fn set(key: &'static str, value: &str) -> Self {
        let prior = std::env::var(key).ok();
        std::env::set_var(key, value);
        Self { key, prior }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        match &self.prior {
            Some(value) => std::env::set_var(self.key, value),
            None => std::env::remove_var(self.key),
        }
    }
}

#[serial_test::serial]
#[tokio::test]
async fn s6_probe_request_bodies_are_exact_synthetic_constants() {
    let server = MockServer::start().await;
    mount_passing_gateway(&server, true).await;
    let dir = tempfile::tempdir().expect("tempdir");
    // Marker-absence: plant a canary file + env marker reachable
    // in principle; no received body may contain either.
    std::fs::write(dir.path().join("repo-marker.txt"), CANARY).expect("plant marker file");
    let _marker_guard = EnvGuard::set("CADUCEUS_PROBE_TEST_MARKER", CANARY);
    let llm = llm_config(format!("{}/v1", server.uri()));
    let outcome = probe(&llm, dir.path()).await;
    assert_eq!(outcome.exit_code, 0);
    let bodies = received_bodies(&server).await;
    for body in &bodies {
        assert!(
            !body.to_string().contains(CANARY),
            "no environment marker reaches the wire"
        );
    }
    // Exact-key equality for the strict tier body (modulo model).
    let strict = bodies
        .iter()
        .find(|b| is_strict_shape(b))
        .expect("strict body");
    let expected = json!({
        "model": "test-model",
        "messages": [
            {"role": "system", "content": "You are a capability probe. Reply in JSON only."},
            {"role": "user", "content": "Reply with a JSON object of the form {\"answer\": \"...\", \"confidence\": 0} and nothing else."}
        ],
        "max_tokens": 200,
        "response_format": {
            "type": "json_schema",
            "json_schema": {
                "name": "probe_answer",
                "strict": true,
                "schema": {
                    "type": "object",
                    "properties": {
                        "answer": {"type": "string"},
                        "confidence": {"type": "integer"}
                    },
                    "required": ["answer", "confidence"],
                    "additionalProperties": false
                }
            }
        }
    });
    assert_eq!(
        *strict, expected,
        "strict-tier wire body is the synthetic constant, key for key"
    );
    // Auto-tools body: exact constant tool def + shipped params.
    let auto = bodies.iter().find(|b| is_auto_tools(b)).expect("auto body");
    assert_eq!(auto["tool_choice"], json!("auto"));
    assert_eq!(auto["tools"][0]["function"]["name"], json!("probe_answer"));
    assert_eq!(
        auto["tools"][0]["function"]["parameters"]["required"],
        json!(["answer", "confidence"])
    );
    // `_marker_guard` restores the prior env value on drop.
}
