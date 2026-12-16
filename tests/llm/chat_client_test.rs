//! Wiremock tests for the Phase 1 LLM chat client (§1.2):
//! request shape, retry policy, 401 terminal behaviour, the
//! structured-output downgrade ladder, value redaction, and the
//! 2 MiB response cap.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use caduceus::config::LlmConfig;
use caduceus::error::CaduceusError;
use caduceus::llm::{
    ChatClient, ChatMessage, ChatRequest, ReasoningEffort, ReqwestChatClient, ResponseFormat,
};
use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Match, Mock, MockServer, Request, ResponseTemplate};

const SECRET: &str = "sk-test-secret-value-1234";

fn llm_config(base_url: String) -> LlmConfig {
    LlmConfig {
        base_url: Some(base_url),
        model: Some("test-model".to_string()),
        verifier_model: None,
        api_key: Some(SECRET.to_string()),
    }
}

fn client_for(server: &MockServer) -> ReqwestChatClient {
    ReqwestChatClient::new(
        &llm_config(format!("{}/v1", server.uri())),
        Duration::from_secs(30),
    )
    .expect("client builds")
    .with_base_delay(Duration::ZERO)
}

fn success_body(content: &str) -> Value {
    json!({
        "model": "test-model",
        "choices": [{
            "message": {"role": "assistant", "content": content},
            "finish_reason": "stop"
        }],
        "usage": {"prompt_tokens": 11, "completion_tokens": 7, "total_tokens": 18}
    })
}

async fn mount_completion(server: &MockServer, template: ResponseTemplate) {
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(template)
        .mount(server)
        .await;
}

/// Matches exactly the first request evaluated against it; used to
/// sequence "first response differs" scenarios on one path.
struct OnceMatch {
    used: AtomicBool,
}

impl Match for OnceMatch {
    fn matches(&self, _request: &Request) -> bool {
        !self.used.swap(true, Ordering::SeqCst)
    }
}

/// Mounts a one-shot mock. Mount before the fallback so wiremock's
/// first-match order consults it first.
async fn mount_first(server: &MockServer, template: ResponseTemplate) {
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(OnceMatch {
            used: AtomicBool::new(false),
        })
        .respond_with(template)
        .mount(server)
        .await;
}

#[tokio::test]
async fn success_parses_content_usage_and_sends_safe_request_shape() {
    let server = MockServer::start().await;
    mount_completion(
        &server,
        ResponseTemplate::new(200).set_body_json(success_body("hello from model")),
    )
    .await;

    let client = client_for(&server);
    let mut request = ChatRequest::new(
        "test-model",
        vec![ChatMessage::system("be precise"), ChatMessage::user("hi")],
    );
    request.reasoning_effort = Some(ReasoningEffort::Medium);
    let response = client
        .complete(request, None)
        .await
        .expect("complete succeeds");

    assert_eq!(response.content.as_deref(), Some("hello from model"));
    assert_eq!(response.model, "test-model");
    let usage = response.usage.expect("usage present");
    assert_eq!(usage.prompt_tokens, Some(11));
    assert_eq!(usage.total_tokens, Some(18));

    let received = server.received_requests().await.expect("requests recorded");
    assert_eq!(received.len(), 1);
    let sent = &received[0];
    let auth = sent
        .headers
        .get("authorization")
        .expect("authorization header")
        .to_str()
        .expect("auth is text");
    assert_eq!(auth, format!("Bearer {SECRET}"));
    let body: Value = serde_json::from_slice(&sent.body).expect("request json");
    assert_eq!(body["parallel_tool_calls"], json!(false));
    assert_eq!(body["reasoning_effort"], json!("medium"));
    assert_eq!(body["model"], json!("test-model"));
}

#[tokio::test]
async fn string_typed_usage_is_tolerated_as_absent() {
    // Garbage/string usage beside valid content parses fine:
    // no numeric field anywhere yields usage None.
    let server = MockServer::start().await;
    let mut body = success_body("still valid content");
    body["usage"] = json!({
        "prompt_tokens": "eleven",
        "completion_tokens": "seven",
        "total_tokens": "eighteen"
    });
    mount_completion(&server, ResponseTemplate::new(200).set_body_json(body)).await;
    let client = client_for(&server);
    let response = client
        .complete(
            ChatRequest::new("test-model", vec![ChatMessage::user("hi")]),
            None,
        )
        .await
        .expect("complete succeeds despite string usage");
    assert_eq!(response.content.as_deref(), Some("still valid content"));
    assert_eq!(response.usage, None, "no numeric usage field counts");

    // Mixed usage keeps only the numeric fields.
    let server = MockServer::start().await;
    let mut body = success_body("mixed usage content");
    body["usage"] = json!({
        "prompt_tokens": 11,
        "completion_tokens": "seven",
        "total_tokens": 18
    });
    mount_completion(&server, ResponseTemplate::new(200).set_body_json(body)).await;
    let client = client_for(&server);
    let response = client
        .complete(
            ChatRequest::new("test-model", vec![ChatMessage::user("hi")]),
            None,
        )
        .await
        .expect("complete succeeds with mixed usage");
    let usage = response.usage.expect("numeric fields present");
    assert_eq!(usage.prompt_tokens, Some(11));
    assert_eq!(usage.completion_tokens, None, "string field does not count");
    assert_eq!(usage.total_tokens, Some(18));
}

#[tokio::test]
async fn tool_calls_accumulate_by_id_in_first_seen_order() {
    let server = MockServer::start().await;
    mount_completion(
        &server,
        ResponseTemplate::new(200).set_body_json(json!({
            "model": "test-model",
            "choices": [{
                "message": {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "call_1", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\":"}},
                    {"id": "call_2", "type": "function", "function": {"name": "search", "arguments": "{}"}},
                    {"id": "call_1", "type": "function", "function": {"name": "read_file", "arguments": "\"x.rs\"}"}}
                ]},
                "finish_reason": "tool_calls"
            }]
        })),
    )
    .await;

    let client = client_for(&server);
    let response = client
        .complete(
            ChatRequest::new("test-model", vec![ChatMessage::user("look")]),
            None,
        )
        .await
        .expect("complete succeeds");
    assert_eq!(response.tool_calls.len(), 2);
    assert_eq!(response.tool_calls[0].id, "call_1");
    assert_eq!(response.tool_calls[0].name, "read_file");
    assert_eq!(response.tool_calls[0].arguments, "{\"path\":\"x.rs\"}");
    assert_eq!(response.tool_calls[1].id, "call_2");
}

#[tokio::test]
async fn unauthorized_is_terminal_no_retry_and_key_redacted() {
    let server = MockServer::start().await;
    mount_completion(
        &server,
        ResponseTemplate::new(401).set_body_string(format!("bad key {SECRET} rejected")),
    )
    .await;

    let client = client_for(&server);
    let err = client
        .complete(
            ChatRequest::new("test-model", vec![ChatMessage::user("hi")]),
            None,
        )
        .await
        .expect_err("401 must fail");
    match &err {
        CaduceusError::LlmApi { status, message } => {
            assert_eq!(*status, 401);
            assert!(
                !message.contains(SECRET),
                "key leaked in message: {message}"
            );
            assert!(message.contains("<redacted>"), "message: {message}");
        }
        other => panic!("expected LlmApi 401, got {other:?}"),
    }
    let received = server.received_requests().await.expect("requests recorded");
    assert_eq!(received.len(), 1, "401 must not be retried");
}

#[tokio::test]
async fn retryable_429_retries_then_succeeds() {
    let server = MockServer::start().await;
    mount_first(
        &server,
        ResponseTemplate::new(429)
            .insert_header("Retry-After", "0")
            .set_body_string("slow down"),
    )
    .await;
    mount_completion(
        &server,
        ResponseTemplate::new(200).set_body_json(success_body("after retry")),
    )
    .await;

    let client = client_for(&server);
    let response = client
        .complete(
            ChatRequest::new("test-model", vec![ChatMessage::user("hi")]),
            None,
        )
        .await
        .expect("complete succeeds after retry");
    assert_eq!(response.content.as_deref(), Some("after retry"));
    let received = server.received_requests().await.expect("requests recorded");
    assert_eq!(received.len(), 2);
}

#[tokio::test]
async fn retryable_503_exhausts_budget_with_status_preserved() {
    let server = MockServer::start().await;
    mount_completion(
        &server,
        ResponseTemplate::new(503).set_body_string("unavailable"),
    )
    .await;

    let client = client_for(&server).with_max_retries(2);
    let err = client
        .complete(
            ChatRequest::new("test-model", vec![ChatMessage::user("hi")]),
            None,
        )
        .await
        .expect_err("503 must fail after retries");
    match &err {
        CaduceusError::LlmApi { status, .. } => assert_eq!(*status, 503),
        other => panic!("expected LlmApi 503, got {other:?}"),
    }
    let received = server.received_requests().await.expect("requests recorded");
    assert_eq!(received.len(), 3, "1 initial + 2 retries");
}

#[tokio::test]
async fn schema_shaped_400_downgrades_strict_to_non_strict() {
    let server = MockServer::start().await;
    mount_first(
        &server,
        ResponseTemplate::new(400)
            .set_body_string("response_format json_schema strict not supported"),
    )
    .await;
    mount_completion(
        &server,
        ResponseTemplate::new(200).set_body_json(success_body("{}")),
    )
    .await;

    let client = client_for(&server);
    let mut request = ChatRequest::new("test-model", vec![ChatMessage::user("hi")]);
    request.response_format = Some(ResponseFormat::JsonSchemaStrict {
        name: "findings".to_string(),
        schema: json!({"type": "object"}),
    });
    let response = client
        .complete(request, None)
        .await
        .expect("downgrade succeeds");
    assert_eq!(response.content.as_deref(), Some("{}"));

    let received = server.received_requests().await.expect("requests recorded");
    assert_eq!(received.len(), 2);
    let first: Value = serde_json::from_slice(&received[0].body).expect("first body");
    assert_eq!(
        first["response_format"]["json_schema"]["strict"],
        json!(true)
    );
    let second: Value = serde_json::from_slice(&received[1].body).expect("second body");
    assert_eq!(
        second["response_format"]["json_schema"]["strict"],
        json!(false)
    );
}

#[tokio::test]
async fn plain_400_walks_ladder_then_fails() {
    let server = MockServer::start().await;
    mount_completion(
        &server,
        ResponseTemplate::new(400).set_body_string("unknown model test-model"),
    )
    .await;

    let client = client_for(&server);
    let mut request = ChatRequest::new("test-model", vec![ChatMessage::user("hi")]);
    request.response_format = Some(ResponseFormat::JsonSchemaStrict {
        name: "findings".to_string(),
        schema: json!({"type": "object"}),
    });
    let err = client
        .complete(request, None)
        .await
        .expect_err("400 must fail");
    match &err {
        CaduceusError::LlmApi { status, .. } => assert_eq!(*status, 400),
        other => panic!("expected LlmApi 400, got {other:?}"),
    }
    let received = server.received_requests().await.expect("requests recorded");
    // Keyword-independent fallback (M3): strict -> nonstrict ->
    // json_object -> text, then the 400 surfaces. Bounded by the
    // per-model ladder cache.
    assert_eq!(received.len(), 4, "one send per ladder rung");
    let body =
        |i: usize| -> Value { serde_json::from_slice(&received[i].body).expect("request body") };
    assert_eq!(
        body(0)["response_format"]["json_schema"]["strict"],
        json!(true)
    );
    assert_eq!(
        body(1)["response_format"]["json_schema"]["strict"],
        json!(false)
    );
    assert_eq!(body(2)["response_format"]["type"], json!("json_object"));
    assert_eq!(body(3)["response_format"]["type"], json!("text"));
}

#[tokio::test]
async fn non_strict_json_schema_passes_through_at_level_zero() {
    // M4 regression: a JsonSchema (non-strict) request on a fresh
    // client must be sent as-is, never silently degraded to text.
    let server = MockServer::start().await;
    mount_completion(
        &server,
        ResponseTemplate::new(200).set_body_string(success_body("ok").to_string()),
    )
    .await;
    let client = client_for(&server);
    let mut request = ChatRequest::new("test-model", vec![ChatMessage::user("hi")]);
    request.response_format = Some(ResponseFormat::JsonSchema {
        name: "findings".to_string(),
        schema: json!({"type": "object"}),
    });
    client
        .complete(request, None)
        .await
        .expect("complete succeeds");
    let received = server.received_requests().await.expect("requests recorded");
    let sent: Value = serde_json::from_slice(&received[0].body).expect("sent body");
    assert_eq!(
        sent["response_format"]["json_schema"]["strict"],
        json!(false)
    );
}

#[tokio::test]
async fn provider_extra_fields_survive_round_trip() {
    // M5: unknown assistant-message fields (thinking_blocks) are
    // captured on the response for verbatim echo next turn.
    let server = MockServer::start().await;
    let body = json!({
        "model": "test-model",
        "choices": [{
            "message": {
                "content": null,
                "tool_calls": [{
                    "id": "c1", "type": "function",
                    "function": {"name": "read_file", "arguments": "{}"}
                }],
                "thinking_blocks": [{"type": "thinking", "thinking": "hmm"}]
            },
            "finish_reason": "tool_calls"
        }],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
    })
    .to_string();
    mount_completion(&server, ResponseTemplate::new(200).set_body_string(body)).await;
    let client = client_for(&server);
    let response = client
        .complete(
            ChatRequest::new("test-model", vec![ChatMessage::user("hi")]),
            None,
        )
        .await
        .expect("complete succeeds");
    assert_eq!(response.tool_calls.len(), 1);
    let raw = response.raw_message.expect("extras captured");
    assert_eq!(raw["thinking_blocks"][0]["thinking"], json!("hmm"));

    // Echo: the engine builds the next assistant turn from the
    // captured extras; serialization keeps them on the wire.
    let mut map = serde_json::Map::new();
    map.insert(
        "thinking_blocks".to_string(),
        raw["thinking_blocks"].clone(),
    );
    let echo = ChatMessage::assistant_tool_calls_with_extra(response.tool_calls, map);
    let wire = serde_json::to_value(&echo).expect("serialize echo");
    assert_eq!(wire["thinking_blocks"][0]["thinking"], json!("hmm"));
    assert_eq!(wire["tool_calls"][0]["id"], json!("c1"));

    // And a parsed message keeps unknown fields through serde.
    let parsed: ChatMessage =
        serde_json::from_value(json!({"role": "assistant", "content": "x", "thinking_blocks": []}))
            .expect("parse");
    assert!(parsed.extra.contains_key("thinking_blocks"));
}

#[tokio::test]
async fn oversized_response_body_is_rejected() {
    let server = MockServer::start().await;
    let big = "x".repeat(2 * 1024 * 1024 + 16);
    mount_completion(&server, ResponseTemplate::new(200).set_body_string(big)).await;

    let client = client_for(&server);
    let err = client
        .complete(
            ChatRequest::new("test-model", vec![ChatMessage::user("hi")]),
            None,
        )
        .await
        .expect_err("oversized body must fail");
    match &err {
        CaduceusError::LlmApi {
            status: 413,
            message,
        } => {
            assert!(message.contains("2 MiB"), "message: {message}");
        }
        other => panic!("expected LlmApi 413 cap error, got {other:?}"),
    }
}

#[test]
fn base_url_validation_rejects_userinfo_and_bad_schemes() {
    for bad in [
        "https://user:pass@api.example.com/v1",
        "ftp://api.example.com/v1",
        "https://api.example.com/v1?x=1",
        "http://api.example.com/v1",
        "http://8.8.8.8/v1",
        "not a url",
    ] {
        let cfg = llm_config(bad.to_string());
        let err = ReqwestChatClient::new(&cfg, Duration::from_secs(5))
            .expect_err("invalid base url must be rejected");
        // Construction faults are terminal LlmApi status 0
        // (spec M1), never Config/Infrastructure requeue.
        assert!(
            matches!(err, CaduceusError::LlmApi { status: 0, .. }),
            "url {bad:?}: got {err:?}"
        );
    }
    let good = ReqwestChatClient::new(
        &llm_config("https://api.example.com/v1".to_string()),
        Duration::from_secs(5),
    );
    assert!(good.is_ok());
}

#[test]
fn missing_base_url_is_terminal_not_configured() {
    let mut cfg = llm_config(String::new());
    cfg.base_url = None;
    let err = ReqwestChatClient::new(&cfg, Duration::from_secs(5))
        .expect_err("unset base_url must be NotConfigured");
    match &err {
        CaduceusError::LlmApi { status, message } => {
            assert_eq!(*status, 0);
            assert!(message.contains("not configured"), "message: {message}");
        }
        other => panic!("expected LlmApi 0, got {other:?}"),
    }
}

#[test]
fn http_lan_and_loopback_gateways_are_allowed() {
    for good in [
        "http://litellm:4000/v1",
        "http://192.168.1.10:4000/v1",
        "http://127.0.0.1:4000/v1",
        "http://gateway.local:4000/v1",
        "https://api.example.com/v1",
    ] {
        let cfg = llm_config(good.to_string());
        assert!(
            ReqwestChatClient::new(&cfg, Duration::from_secs(5)).is_ok(),
            "url {good:?} must be accepted"
        );
    }
}

#[test]
fn registered_secret_values_are_redacted_from_scrub_and_log_redact() {
    // B11 canary: bare echoed values (no NAME= shape) must not
    // survive either egress helper once registered.
    const CANARY: &str = "sk-canary-value-9f8e7d6c";
    caduceus::error::register_secret_value(CANARY);
    let scrubbed = caduceus::error::scrub(&format!("gateway said invalid api key {CANARY} bye"));
    assert!(!scrubbed.contains(CANARY), "scrub leaked: {scrubbed}");
    assert!(scrubbed.contains("<redacted>"), "scrubbed: {scrubbed}");
    let logged = caduceus::logging::redact(&format!("request failed for key {CANARY}"));
    assert!(!logged.contains(CANARY), "log redact leaked: {logged}");
    // Short values are never registered (>= 8 chars rule).
    caduceus::error::register_secret_value("short7");
    assert!(caduceus::error::scrub("a short7 value").contains("short7"));
}

#[test]
fn base_url_must_not_be_the_endpoint_itself() {
    let cfg = llm_config("http://127.0.0.1:9/v1/chat/completions".to_string());
    let err = ReqwestChatClient::new(&cfg, Duration::from_secs(5))
        .expect_err("endpoint-as-base must be rejected");
    assert!(
        matches!(err, CaduceusError::LlmApi { status: 0, .. }),
        "err: {err:?}"
    );
}
