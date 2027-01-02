//! Wiremock tests for the LLM chat client:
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
    assert!(
        body.get("parallel_tool_calls").is_none(),
        "tool-less complete omits parallel_tool_calls"
    );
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
async fn tool_calls_with_empty_ids_never_merge() {
    let server = MockServer::start().await;
    mount_completion(
        &server,
        ResponseTemplate::new(200).set_body_json(json!({
            "model": "test-model",
            "choices": [{
                "message": {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\":"}},
                    {"id": "", "type": "function", "function": {"name": "search", "arguments": "{}"}}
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
    assert_eq!(
        response.tool_calls.len(),
        2,
        "empty-id calls must stay separate: {:?}",
        response.tool_calls
    );
    assert_eq!(response.tool_calls[0].arguments, "{\"path\":");
    assert_eq!(response.tool_calls[1].arguments, "{}");
}

#[tokio::test]
async fn tool_calls_with_same_id_but_different_name_never_merge() {
    let server = MockServer::start().await;
    mount_completion(
        &server,
        ResponseTemplate::new(200).set_body_json(json!({
            "model": "test-model",
            "choices": [{
                "message": {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "call_1", "type": "function", "function": {"name": "read_file", "arguments": "{"}},
                    {"id": "call_1", "type": "function", "function": {"name": "search", "arguments": "}"}}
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
    assert_eq!(
        response.tool_calls.len(),
        2,
        "id reuse under a new name must stay separate: {:?}",
        response.tool_calls
    );
    assert_eq!(response.tool_calls[0].name, "read_file");
    assert_eq!(response.tool_calls[1].name, "search");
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

/// Jake's criterion (~5 retries with sleep before failing): the
/// DEFAULT budget (no `with_max_retries` override) is five retries
/// after the first attempt — six sends — then a terminal-shaped
/// `LlmApi` 503 the daemon classifies Infrastructure (run survives
/// via requeue; the retry-budget-exhausted message is pinned).
#[tokio::test]
async fn default_budget_is_five_retries_then_503() {
    let server = MockServer::start().await;
    mount_completion(
        &server,
        ResponseTemplate::new(503).set_body_string("unavailable"),
    )
    .await;

    let client = client_for(&server);
    let err = client
        .complete(
            ChatRequest::new("test-model", vec![ChatMessage::user("hi")]),
            None,
        )
        .await
        .expect_err("persistent 503 must exhaust the default budget");
    match &err {
        CaduceusError::LlmApi { status, message } => {
            assert_eq!(*status, 503);
            assert_eq!(message, "retry budget exhausted on retryable LLM status");
        }
        other => panic!("expected LlmApi 503, got {other:?}"),
    }
    let received = server.received_requests().await.expect("requests recorded");
    assert_eq!(received.len(), 6, "1 initial + 5 default retries");
}

/// Retry-After is a FLOOR, not an override: a `Retry-After: 0` must
/// not defeat the exponential backoff. With a 400ms base delay the
/// first retry waits at least half the nominal 400ms (equal-jitter
/// lower bound), never ~0.
#[tokio::test]
async fn retry_after_zero_does_not_defeat_exponential_floor() {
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
        ResponseTemplate::new(200).set_body_json(success_body("after wait")),
    )
    .await;

    let client = client_for(&server).with_base_delay(Duration::from_millis(400));
    let started = std::time::Instant::now();
    let response = client
        .complete(
            ChatRequest::new("test-model", vec![ChatMessage::user("hi")]),
            None,
        )
        .await
        .expect("complete succeeds after the floored wait");
    let elapsed = started.elapsed();
    assert_eq!(response.content.as_deref(), Some("after wait"));
    assert!(
        elapsed >= Duration::from_millis(180),
        "Retry-After: 0 must not erase the backoff floor (elapsed {elapsed:?})"
    );
}

/// Retry-After above the exponential schedule is respected as the
/// server's minimum wait (still subject to the per-delay cap).
#[tokio::test]
async fn retry_after_above_exponential_is_respected() {
    let server = MockServer::start().await;
    mount_first(
        &server,
        ResponseTemplate::new(429)
            .insert_header("Retry-After", "1")
            .set_body_string("slow down"),
    )
    .await;
    mount_completion(
        &server,
        ResponseTemplate::new(200).set_body_json(success_body("after wait")),
    )
    .await;

    let client = client_for(&server);
    let started = std::time::Instant::now();
    let response = client
        .complete(
            ChatRequest::new("test-model", vec![ChatMessage::user("hi")]),
            None,
        )
        .await
        .expect("complete succeeds after the Retry-After wait");
    let elapsed = started.elapsed();
    assert_eq!(response.content.as_deref(), Some("after wait"));
    assert!(
        elapsed >= Duration::from_millis(900),
        "Retry-After: 1 must be honoured as a floor (elapsed {elapsed:?})"
    );
}

/// Backoff bounds under a pinned jitter seed: equal jitter keeps
/// every wait in `[nominal/2, nominal]` (nominal doubles from the
/// 1s base, capped at 60s); `Retry-After` floors the wait (itself
/// capped); the sequence is deterministic for a fixed seed.
#[test]
fn backoff_jitter_bounds_floor_and_cap() {
    let cfg = llm_config("http://127.0.0.1:9/v1".to_string());
    let client = ReqwestChatClient::new(&cfg, Duration::from_secs(5))
        .expect("client builds")
        .with_jitter_seed(42);

    // Nominal schedule: 1, 2, 4, 8, 16, 32, then the 60s cap binds.
    let nominals = [1u64, 2, 4, 8, 16, 32, 60, 60];
    for (index, nominal_s) in nominals.iter().enumerate() {
        let delay = client.retry_delay_for_tests(index, None);
        let nominal = Duration::from_secs(*nominal_s);
        assert!(
            delay >= nominal / 2 && delay <= nominal,
            "index {index}: delay {delay:?} outside [{:?}, {nominal:?}]",
            nominal / 2
        );
    }

    // Retry-After above the nominal wait floors it exactly;
    // an unbounded Retry-After is still capped at 60s.
    assert_eq!(
        client.retry_delay_for_tests(0, Some(Duration::from_secs(3))),
        Duration::from_secs(3),
        "Retry-After floor respected above the exponential"
    );
    assert_eq!(
        client.retry_delay_for_tests(0, Some(Duration::from_secs(3600))),
        Duration::from_secs(60),
        "Retry-After floor capped at the maximum delay"
    );

    // Determinism: two clients on the same seed reproduce the
    // identical sequence (each `backoff` call advances its own
    // client's jitter state, so the pair must start together).
    let a = ReqwestChatClient::new(&cfg, Duration::from_secs(5))
        .expect("client builds")
        .with_jitter_seed(7);
    let b = ReqwestChatClient::new(&cfg, Duration::from_secs(5))
        .expect("client builds")
        .with_jitter_seed(7);
    for index in 0..5 {
        assert_eq!(
            a.retry_delay_for_tests(index, None),
            b.retry_delay_for_tests(index, None),
            "index {index}: seeded jitter must be reproducible"
        );
    }
}

/// Transport exhaustion (connection refused) surfaces as the
/// synthesized `LlmApi` 503 — Infrastructure at classification —
/// never the terminal status-0 not-configured shape. Pins the
/// run-survival semantics the daemon requeue depends on.
#[tokio::test]
async fn connect_refused_exhausts_to_503_not_terminal_zero() {
    // Bind then drop to obtain a port nothing listens on.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind probe");
    let port = listener.local_addr().expect("addr").port();
    drop(listener);

    let client = ReqwestChatClient::new(
        &llm_config(format!("http://127.0.0.1:{port}/v1")),
        Duration::from_secs(5),
    )
    .expect("client builds")
    .with_base_delay(Duration::ZERO)
    .with_max_retries(1);
    let err = client
        .complete(
            ChatRequest::new("test-model", vec![ChatMessage::user("hi")]),
            None,
        )
        .await
        .expect_err("refused connection must fail after retries");
    match &err {
        CaduceusError::LlmApi { status, .. } => assert_eq!(*status, 503),
        other => panic!("expected synthesized LlmApi 503, got {other:?}"),
    }
}

/// A connection drop mid-body (200 headers, truncated body, close)
/// is retryable at the client: the retry resends and succeeds.
/// Raw-socket stub because wiremock always sends whole bodies.
#[tokio::test]
async fn mid_body_drop_is_retried_then_succeeds() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stub");
    let addr = listener.local_addr().expect("stub addr");
    let body = success_body("after drop").to_string();
    let stub = tokio::spawn(async move {
        // Connection 1: promise 4096 bytes, send a fragment, drop.
        let (mut sock, _) = listener.accept().await.expect("accept 1");
        let mut buf = vec![0u8; 8192];
        let _ = tokio::time::timeout(Duration::from_secs(2), sock.read(&mut buf)).await;
        sock.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 4096\r\nConnection: close\r\n\r\n{\"model\":",
        )
        .await
        .expect("write partial body");
        sock.shutdown().await.expect("drop mid-body");
        // Connection 2: the retry gets the whole body.
        let (mut sock, _) = listener.accept().await.expect("accept 2 (retry)");
        let mut buf = vec![0u8; 8192];
        let _ = tokio::time::timeout(Duration::from_secs(2), sock.read(&mut buf)).await;
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        sock.write_all(head.as_bytes()).await.expect("write head 2");
        sock.write_all(body.as_bytes()).await.expect("write body 2");
        sock.shutdown().await.expect("close 2");
    });

    let client = ReqwestChatClient::new(
        &llm_config(format!("http://{addr}/v1")),
        Duration::from_secs(10),
    )
    .expect("client builds")
    .with_base_delay(Duration::ZERO);
    let response = client
        .complete(
            ChatRequest::new("test-model", vec![ChatMessage::user("hi")]),
            None,
        )
        .await
        .expect("mid-body drop retries, then succeeds");
    stub.await.expect("stub task");
    assert_eq!(response.content.as_deref(), Some("after drop"));
}

/// Persistent mid-body drops exhaust into the synthesized
/// `LlmApi` 503 (Infrastructure) after the full default budget —
/// never a terminal `Http`, never the status-0 shape. Pins the
/// run-survival contract for the body-stream retry path.
#[tokio::test]
async fn mid_body_drop_every_connection_exhausts_to_503() {
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stub");
    let addr = listener.local_addr().expect("stub addr");
    let connections = std::sync::Arc::new(AtomicUsize::new(0));
    let counter = connections.clone();
    // Default budget = 1 initial + 5 retries = 6 sends; truncate
    // every one. A 7th accept would hang the stub, which the
    // client's overall test timeout below guards against.
    let stub = tokio::spawn(async move {
        for _ in 0..6 {
            let (mut sock, _) = listener.accept().await.expect("accept drop");
            counter.fetch_add(1, AtomicOrdering::SeqCst);
            let mut buf = vec![0u8; 8192];
            let _ = tokio::time::timeout(Duration::from_secs(2), sock.read(&mut buf)).await;
            let _ = sock
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 4096\r\nConnection: close\r\n\r\n{\"model\":",
                )
                .await;
            let _ = sock.shutdown().await;
        }
    });

    let client = ReqwestChatClient::new(
        &llm_config(format!("http://{addr}/v1")),
        Duration::from_secs(10),
    )
    .expect("client builds")
    .with_base_delay(Duration::ZERO);
    let outcome = tokio::time::timeout(
        Duration::from_secs(15),
        client.complete(
            ChatRequest::new("test-model", vec![ChatMessage::user("hi")]),
            None,
        ),
    )
    .await
    .expect("client must exhaust and fail, never hang");
    let _ = tokio::time::timeout(Duration::from_secs(2), stub).await;
    let err = outcome.expect_err("persistent mid-body drops must fail");
    match &err {
        CaduceusError::LlmApi { status, .. } => assert_eq!(*status, 503),
        other => panic!("expected synthesized LlmApi 503, got {other:?}"),
    }
    assert_eq!(
        connections.load(AtomicOrdering::SeqCst),
        6,
        "1 initial send + 5 default retries, every body dropped"
    );
}

/// Cumulative sleep budget: server-directed `Retry-After: 1`
/// floors each wait at 1s; with a 1.5s cumulative budget the
/// loop sleeps once, then stops instead of sleeping a second
/// time past the budget — exhaustion surfaces at send 2, long
/// before the 5-retry count is spent.
#[tokio::test]
async fn cumulative_sleep_budget_stops_retries_at_cap() {
    let server = MockServer::start().await;
    mount_completion(
        &server,
        ResponseTemplate::new(503)
            .insert_header("Retry-After", "1")
            .set_body_string("unavailable"),
    )
    .await;

    let client = client_for(&server).with_retry_sleep_budget(Duration::from_millis(1500));
    let started = std::time::Instant::now();
    let err = client
        .complete(
            ChatRequest::new("test-model", vec![ChatMessage::user("hi")]),
            None,
        )
        .await
        .expect_err("cumulative budget must stop the loop");
    let elapsed = started.elapsed();
    match &err {
        CaduceusError::LlmApi { status, .. } => assert_eq!(*status, 503),
        other => panic!("expected LlmApi 503, got {other:?}"),
    }
    let received = server.received_requests().await.expect("requests recorded");
    assert_eq!(
        received.len(),
        2,
        "one floored sleep fits, the next would exceed"
    );
    assert!(
        elapsed >= Duration::from_millis(900),
        "the one permitted Retry-After sleep happened (elapsed {elapsed:?})"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "no second floored sleep past the cumulative budget (elapsed {elapsed:?})"
    );
}

/// Cancellation during a (floored, long) backoff sleep returns
/// `Cancelled` promptly instead of sleeping the full wait.
#[tokio::test]
async fn cancellation_during_backoff_sleep_returns_cancelled_promptly() {
    let server = MockServer::start().await;
    mount_completion(
        &server,
        ResponseTemplate::new(503)
            .insert_header("Retry-After", "60")
            .set_body_string("unavailable"),
    )
    .await;

    let token = tokio_util::sync::CancellationToken::new();
    let canceller = token.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        canceller.cancel();
    });

    let client = client_for(&server);
    let started = std::time::Instant::now();
    let err = client
        .complete(
            ChatRequest::new("test-model", vec![ChatMessage::user("hi")]),
            Some(token),
        )
        .await
        .expect_err("cancelled during sleep must fail");
    let elapsed = started.elapsed();
    assert!(
        matches!(err, CaduceusError::Cancelled),
        "expected Cancelled, got {err:?}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "cancellation interrupts the floored sleep (elapsed {elapsed:?})"
    );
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
async fn schema_400_walks_full_ladder_then_rolls_back_and_fails() {
    let server = MockServer::start().await;
    mount_completion(
        &server,
        ResponseTemplate::new(400).set_body_string("response_format json_schema not supported"),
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
    assert_eq!(
        client.model_ladder_level("test-model"),
        0,
        "failed walk all the way through text rolls back instead of locking rung 3"
    );
}

#[tokio::test]
async fn non_format_400_does_not_walk_or_poison_ladder() {
    for error_body in [
        "unknown model test-model".to_string(),
        json!({
            "error": {
                "code": "context_length_exceeded",
                "message": "This model's maximum context length is 128000 tokens"
            }
        })
        .to_string(),
        json!({
            "error": {
                "type": "invalid_request_error",
                "param": "tools",
                "message": "Invalid tool_calls argument"
            }
        })
        .to_string(),
    ] {
        let server = MockServer::start().await;
        mount_completion(
            &server,
            ResponseTemplate::new(400).set_body_string(error_body.clone()),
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
            .expect_err("non-format 400 must fail immediately");
        assert!(matches!(err, CaduceusError::LlmApi { status: 400, .. }));
        let received = server.received_requests().await.expect("requests recorded");
        assert_eq!(
            received.len(),
            1,
            "non-format 400 ({error_body}) must not walk the ladder"
        );
        assert_eq!(
            client.model_ladder_level("test-model"),
            0,
            "non-format 400 ({error_body}) must not bump ladder state"
        );
    }
}

#[tokio::test]
async fn ladder_is_scoped_by_schema_name_and_recovers_after_ttl() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(StrictShape)
        .respond_with(
            ResponseTemplate::new(400)
                .set_body_string("response_format json_schema strict not supported"),
        )
        .mount(&server)
        .await;
    mount_completion(
        &server,
        ResponseTemplate::new(200).set_body_json(success_body("{}")),
    )
    .await;

    let client = client_for(&server).with_ladder_ttl(Duration::from_millis(80));
    let mut req_a = ChatRequest::new("test-model", vec![ChatMessage::user("hi")]);
    req_a.response_format = Some(ResponseFormat::JsonSchemaStrict {
        name: "schema_a".to_string(),
        schema: json!({"type": "object"}),
    });
    client
        .complete(req_a, None)
        .await
        .expect("schema_a downgrades to non-strict and succeeds");
    assert_eq!(client.model_ladder_level("test-model"), 1);

    // Different schema on the same model still attempts strict first.
    let mut req_b = ChatRequest::new("test-model", vec![ChatMessage::user("hi")]);
    req_b.response_format = Some(ResponseFormat::JsonSchemaStrict {
        name: "schema_b".to_string(),
        schema: json!({"type": "object"}),
    });
    let before = server.received_requests().await.expect("recorded").len();
    client
        .complete(req_b, None)
        .await
        .expect("schema_b attempts strict first then downgrades");
    let received = server.received_requests().await.expect("recorded");
    let first_b: Value = serde_json::from_slice(&received[before].body).expect("body");
    assert_eq!(
        first_b["response_format"]["json_schema"]["strict"],
        json!(true),
        "schema_b must not be poisoned by schema_a's live downgrade"
    );

    // After TTL expires, live bumps clear so the ladder recovers.
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        client.model_ladder_level("test-model"),
        0,
        "expired live ladder bumps recover back to strict"
    );
}

#[tokio::test]
async fn content_filter_400_is_refusal_not_ladder_downgrade() {
    // A refusal-shaped API error (400 + content_filter code) is
    // deterministic: terminal typed refusal naming the reason —
    // never a ladder downgrade walk (which would poison the
    // per-model ladder cache for every later call).
    let server = MockServer::start().await;
    mount_completion(
        &server,
        ResponseTemplate::new(400).set_body_json(json!({
            "error": {
                "code": "content_filter",
                "message": "content blocked by policy"
            }
        })),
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
        .expect_err("content_filter 400 must fail as refusal");
    let text = err.to_string();
    assert!(
        text.contains("model refusal"),
        "typed refusal error: {text}"
    );
    assert!(
        text.contains("content blocked by policy"),
        "refusal reason preserved: {text}"
    );
    assert!(
        !text.contains(SECRET),
        "configured secret never rides the refusal error"
    );
    let received = server.received_requests().await.expect("requests recorded");
    assert_eq!(received.len(), 1, "no downgrade resends after a refusal");
    assert_eq!(
        client.model_ladder_level("test-model"),
        0,
        "ladder cache unpoisoned by a refusal"
    );
}

/// Matches bodies whose `response_format` is the strict
/// json_schema variant (ladder rung 0 sends).
struct StrictShape;

impl Match for StrictShape {
    fn matches(&self, request: &Request) -> bool {
        serde_json::from_slice::<Value>(&request.body)
            .map(|body| body["response_format"]["json_schema"]["strict"] == json!(true))
            .unwrap_or(false)
    }
}

/// Matches bodies whose `response_format` is the non-strict
/// json_schema variant (ladder rung 1 sends).
struct NonStrictShape;

impl Match for NonStrictShape {
    fn matches(&self, request: &Request) -> bool {
        serde_json::from_slice::<Value>(&request.body)
            .map(|body| body["response_format"]["json_schema"]["strict"] == json!(false))
            .unwrap_or(false)
    }
}

/// Matches bodies whose `response_format` type is
/// `json_object` (ladder rung 2 sends).
struct JsonObjectShape;

impl Match for JsonObjectShape {
    fn matches(&self, request: &Request) -> bool {
        serde_json::from_slice::<Value>(&request.body)
            .map(|body| body["response_format"]["type"] == json!("json_object"))
            .unwrap_or(false)
    }
}

#[tokio::test]
async fn concurrent_stale_rung_400s_do_not_skip_proven_rung() {
    // Ladder race pin (2.2 step-1): three concurrent sends all
    // depart at rung 0 — the 400 responses are delayed so every
    // send is in flight before the first 400 lands. Each
    // stale-rung 400 may raise the ladder only past the rung it
    // failed, so the walk settles at rung 2 (json_object) and
    // no send drops to rung 3 (text). The old current+1 bump
    // walked to 3 under this interleaving.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(StrictShape)
        .respond_with(
            ResponseTemplate::new(400)
                .set_body_string("response_format json_schema strict not supported")
                .set_delay(Duration::from_millis(250)),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(NonStrictShape)
        .respond_with(
            ResponseTemplate::new(400)
                .set_body_string("response_format json_schema not supported")
                .set_delay(Duration::from_millis(250)),
        )
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(JsonObjectShape)
        .respond_with(ResponseTemplate::new(200).set_body_json(success_body("{}")))
        .mount(&server)
        .await;
    // Rung-3 (text) sends land here; the pin asserts none do.
    mount_completion(
        &server,
        ResponseTemplate::new(200).set_body_json(success_body("text rung")),
    )
    .await;

    let client = client_for(&server);
    let make_request = || {
        let mut request = ChatRequest::new("test-model", vec![ChatMessage::user("hi")]);
        request.response_format = Some(ResponseFormat::JsonSchemaStrict {
            name: "findings".to_string(),
            schema: json!({"type": "object"}),
        });
        request
    };
    let (first, second, third) = tokio::join!(
        client.complete(make_request(), None),
        client.complete(make_request(), None),
        client.complete(make_request(), None),
    );
    for outcome in [&first, &second, &third] {
        let response = outcome.as_ref().expect("concurrent send succeeds");
        assert_eq!(
            response.content.as_deref(),
            Some("{}"),
            "every send settles at the json_object rung"
        );
    }

    // Probe: the ladder settled at rung 2, so the next send
    // opens at json_object — not below (failed) and not text.
    client
        .complete(make_request(), None)
        .await
        .expect("probe send succeeds");

    let received = server.received_requests().await.expect("requests recorded");
    let bodies: Vec<Value> = received
        .iter()
        .map(|sent| serde_json::from_slice(&sent.body).expect("request body"))
        .collect();
    let count_strict = bodies
        .iter()
        .filter(|body| body["response_format"]["json_schema"]["strict"] == json!(true))
        .count();
    assert_eq!(count_strict, 3, "all three sends departed at rung 0");
    let count_text = bodies
        .iter()
        .filter(|body| body["response_format"]["type"] == json!("text"))
        .count();
    assert_eq!(count_text, 0, "no send skipped to the text rung");
    let last = bodies.last().expect("probe body present");
    assert_eq!(
        last["response_format"]["type"],
        json!("json_object"),
        "ladder settled at the json_object rung"
    );
}

#[tokio::test]
async fn non_strict_400_bumps_past_non_strict_rung_in_one_step() {
    // A non-strict JsonSchema send already occupies rung 1, so
    // its schema-shaped 400 raises the ladder straight to
    // rung 2 (json_object) — no identical resend first.
    let server = MockServer::start().await;
    mount_first(
        &server,
        ResponseTemplate::new(400).set_body_string("response_format json_schema not supported"),
    )
    .await;
    mount_completion(
        &server,
        ResponseTemplate::new(200).set_body_json(success_body("{}")),
    )
    .await;

    let client = client_for(&server);
    let mut request = ChatRequest::new("test-model", vec![ChatMessage::user("hi")]);
    request.response_format = Some(ResponseFormat::JsonSchema {
        name: "findings".to_string(),
        schema: json!({"type": "object"}),
    });
    let response = client
        .complete(request, None)
        .await
        .expect("one-step bump succeeds");
    assert_eq!(response.content.as_deref(), Some("{}"));

    let received = server.received_requests().await.expect("requests recorded");
    assert_eq!(received.len(), 2, "non-strict send, then json_object");
    let first: Value = serde_json::from_slice(&received[0].body).expect("first body");
    assert_eq!(
        first["response_format"]["json_schema"]["strict"],
        json!(false),
        "first send is the non-strict rung"
    );
    let second: Value = serde_json::from_slice(&received[1].body).expect("second body");
    assert_eq!(
        second["response_format"]["type"],
        json!("json_object"),
        "second send is already the json_object rung"
    );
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
        // never Config/Infrastructure requeue.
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

// ---- residual chat-client status matrix ----

#[tokio::test]
async fn terminal_403_and_404_are_not_retried() {
    for status in [403u16, 404] {
        let server = MockServer::start().await;
        mount_completion(
            &server,
            ResponseTemplate::new(status).set_body_string(format!("nope {SECRET}")),
        )
        .await;
        let client = client_for(&server);
        let err = client
            .complete(
                ChatRequest::new("test-model", vec![ChatMessage::user("hi")]),
                None,
            )
            .await
            .expect_err("403/404 must fail terminally");
        match &err {
            CaduceusError::LlmApi {
                status: got,
                message,
            } => {
                assert_eq!(*got, status);
                assert!(
                    !message.contains(SECRET),
                    "key leaked in {status} message: {message}"
                );
            }
            other => panic!("expected LlmApi {status}, got {other:?}"),
        }
        let received = server.received_requests().await.expect("requests recorded");
        assert_eq!(received.len(), 1, "{status} must not be retried");
    }
}

#[tokio::test]
async fn retryable_500_502_504_exhaust_with_status_preserved() {
    for status in [500u16, 502, 504] {
        let server = MockServer::start().await;
        mount_completion(
            &server,
            ResponseTemplate::new(status).set_body_string("gateway broke"),
        )
        .await;
        let client = client_for(&server).with_max_retries(2);
        let err = client
            .complete(
                ChatRequest::new("test-model", vec![ChatMessage::user("hi")]),
                None,
            )
            .await
            .expect_err("persistent retryable status must exhaust");
        match &err {
            CaduceusError::LlmApi { status: got, .. } => assert_eq!(*got, status),
            other => panic!("expected LlmApi {status}, got {other:?}"),
        }
        let received = server.received_requests().await.expect("requests recorded");
        assert_eq!(received.len(), 3, "{status}: 1 initial + 2 retries");
    }
}

#[tokio::test]
async fn redirect_302_is_not_followed_and_is_terminal() {
    let server = MockServer::start().await;
    mount_completion(
        &server,
        ResponseTemplate::new(302)
            .insert_header("Location", format!("{}/v1/elsewhere", server.uri()))
            .set_body_string("moved"),
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/v1/elsewhere"))
        .respond_with(ResponseTemplate::new(200).set_body_json(success_body("followed!")))
        .mount(&server)
        .await;
    let client = client_for(&server);
    let err = client
        .complete(
            ChatRequest::new("test-model", vec![ChatMessage::user("hi")]),
            None,
        )
        .await
        .expect_err("302 must surface as an error, never be followed");
    match &err {
        CaduceusError::LlmApi { status, .. } => assert_eq!(*status, 302),
        other => panic!("expected LlmApi 302, got {other:?}"),
    }
    let received = server.received_requests().await.expect("requests recorded");
    assert_eq!(
        received.len(),
        1,
        "redirect location must never be requested"
    );
    assert_eq!(received[0].url.path(), "/v1/chat/completions");
}

#[tokio::test]
async fn malformed_200_body_is_terminal_no_retry() {
    let server = MockServer::start().await;
    mount_completion(
        &server,
        ResponseTemplate::new(200).set_body_string("this is not json{{{"),
    )
    .await;
    let client = client_for(&server);
    let err = client
        .complete(
            ChatRequest::new("test-model", vec![ChatMessage::user("hi")]),
            None,
        )
        .await
        .expect_err("malformed 200 must fail");
    match &err {
        CaduceusError::LlmApi { status, .. } => assert_eq!(*status, 200),
        other => panic!("expected LlmApi 200 (soft-error envelope), got {other:?}"),
    }
    let received = server.received_requests().await.expect("requests recorded");
    assert_eq!(received.len(), 1, "malformed 200 must not be retried");
}

#[tokio::test]
async fn missing_usage_field_yields_none() {
    let server = MockServer::start().await;
    mount_completion(
        &server,
        ResponseTemplate::new(200).set_body_json(json!({
            "model": "test-model",
            "choices": [{
                "message": {"role": "assistant", "content": "no usage here"},
                "finish_reason": "stop"
            }]
        })),
    )
    .await;
    let client = client_for(&server);
    let response = client
        .complete(
            ChatRequest::new("test-model", vec![ChatMessage::user("hi")]),
            None,
        )
        .await
        .expect("valid content without usage parses");
    assert_eq!(response.content.as_deref(), Some("no usage here"));
    assert!(response.usage.is_none(), "absent usage stays None");
}

#[tokio::test]
async fn pre_cancelled_token_sends_zero_requests() {
    let server = MockServer::start().await;
    mount_completion(
        &server,
        ResponseTemplate::new(200).set_body_json(success_body("never read")),
    )
    .await;
    let token = tokio_util::sync::CancellationToken::new();
    token.cancel();
    let client = client_for(&server);
    let err = client
        .complete(
            ChatRequest::new("test-model", vec![ChatMessage::user("hi")]),
            Some(token),
        )
        .await
        .expect_err("pre-cancelled must fail");
    assert!(
        matches!(err, CaduceusError::Cancelled),
        "expected Cancelled, got {err:?}"
    );
    assert_eq!(client.send_count(), 0, "no send may leave the client");
    let received = server.received_requests().await.expect("requests recorded");
    assert_eq!(received.len(), 0, "server must observe zero requests");
}

#[tokio::test]
async fn retry_after_http_date_floors_and_caps_wait() {
    // Near-future HTTP-date (RFC 9110 IMF-fixdate) floors the retry wait.
    let server = MockServer::start().await;
    let target = (chrono::Utc::now() + chrono::Duration::seconds(3))
        .format("%a, %d %b %Y %H:%M:%S GMT")
        .to_string();
    mount_first(
        &server,
        ResponseTemplate::new(429)
            .insert_header("Retry-After", target.as_str())
            .set_body_string("slow down"),
    )
    .await;
    mount_completion(
        &server,
        ResponseTemplate::new(200).set_body_json(success_body("after date retry")),
    )
    .await;
    let client = client_for(&server);
    let started = std::time::Instant::now();
    let response = client
        .complete(
            ChatRequest::new("test-model", vec![ChatMessage::user("hi")]),
            None,
        )
        .await
        .expect("complete succeeds after HTTP-date retry");
    assert_eq!(response.content.as_deref(), Some("after date retry"));
    assert!(
        started.elapsed() >= Duration::from_millis(1200),
        "near-future HTTP-date Retry-After must floor the wait (elapsed {:?})",
        started.elapsed()
    );
    assert_eq!(client.send_count(), 2);

    // Far-future HTTP-date parses and caps at MAX_RETRY_DELAY (60s),
    // tripping a tight cumulative sleep budget immediately.
    let far_server = MockServer::start().await;
    mount_completion(
        &far_server,
        ResponseTemplate::new(429)
            .insert_header("Retry-After", "Wed, 01 Jan 2031 00:00:00 GMT")
            .set_body_string("slow down"),
    )
    .await;
    let tight_client = client_for(&far_server).with_retry_sleep_budget(Duration::from_secs(1));
    let err = tight_client
        .complete(
            ChatRequest::new("test-model", vec![ChatMessage::user("hi")]),
            None,
        )
        .await
        .expect_err("far-future HTTP-date capped at 60s exceeds 1s budget");
    assert!(matches!(err, CaduceusError::LlmApi { status: 429, .. }));
    assert_eq!(tight_client.send_count(), 1);

    // Past HTTP-date clamps to zero wait (does not stall).
    let past_server = MockServer::start().await;
    mount_first(
        &past_server,
        ResponseTemplate::new(429)
            .insert_header("Retry-After", "Wed, 01 Jan 2020 00:00:00 GMT")
            .set_body_string("slow down"),
    )
    .await;
    mount_completion(
        &past_server,
        ResponseTemplate::new(200).set_body_json(success_body("after past date")),
    )
    .await;
    let past_client = client_for(&past_server);
    let started = std::time::Instant::now();
    let response = past_client
        .complete(
            ChatRequest::new("test-model", vec![ChatMessage::user("hi")]),
            None,
        )
        .await
        .expect("past HTTP-date retries immediately");
    assert_eq!(response.content.as_deref(), Some("after past date"));
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn client_debug_redacts_api_key() {
    let server = MockServer::start().await;
    let client = client_for(&server);
    let rendered = format!("{client:?}");
    assert!(
        !rendered.contains(SECRET),
        "api key leaked in Debug output: {rendered}"
    );
    assert!(
        rendered.contains("<redacted>"),
        "Debug marks the key redacted: {rendered}"
    );
}

/// E5 (H0-ECHO transport echo): two retryable 503s then a 200
/// stamp `http_attempts == 3` with a positive, budget-bounded
/// `retry_sleep_ms`; a first-try 200 stamps attempts 1, sleep 0.
#[tokio::test]
async fn e5_transport_echo_counts_attempts_and_sleep() {
    let server = MockServer::start().await;
    mount_first(
        &server,
        ResponseTemplate::new(503).set_body_string("unavailable"),
    )
    .await;
    mount_first(
        &server,
        ResponseTemplate::new(503).set_body_string("unavailable"),
    )
    .await;
    mount_completion(
        &server,
        ResponseTemplate::new(200).set_body_json(success_body("after retries")),
    )
    .await;

    let client = client_for(&server).with_base_delay(Duration::from_millis(8));
    let response = client
        .complete(
            ChatRequest::new("test-model", vec![ChatMessage::user("hi")]),
            None,
        )
        .await
        .expect("complete succeeds after two 503s");
    assert_eq!(response.http_attempts, 3, "1 initial + 2 retries");
    assert!(
        response.retry_sleep_ms > 0,
        "two backoff sleeps actually slept: {}",
        response.retry_sleep_ms
    );
    assert!(
        response.retry_sleep_ms <= 120_000,
        "sleep within the cumulative budget: {}",
        response.retry_sleep_ms
    );
    let received = server.received_requests().await.expect("requests recorded");
    assert_eq!(received.len(), 3);

    let server = MockServer::start().await;
    mount_completion(
        &server,
        ResponseTemplate::new(200).set_body_json(success_body("first try")),
    )
    .await;
    let client = client_for(&server).with_base_delay(Duration::from_millis(8));
    let response = client
        .complete(
            ChatRequest::new("test-model", vec![ChatMessage::user("hi")]),
            None,
        )
        .await
        .expect("complete succeeds first try");
    assert_eq!(response.http_attempts, 1);
    assert_eq!(response.retry_sleep_ms, 0);
}

#[tokio::test]
async fn idless_and_nameless_tool_calls_are_isolated_not_fatal() {
    let server = MockServer::start().await;
    mount_completion(
        &server,
        ResponseTemplate::new(200).set_body_json(json!({
            "model": "test-model",
            "choices": [{
                "message": {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "call_ok", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\":\"a.rs\"}"}},
                    {"id": null, "type": "function", "function": {"name": "search", "arguments": "{\"pattern\":\"x\"}"}},
                    {"type": "function", "function": {"name": "list_files"}},
                    {"id": "call_nameless", "type": "function", "function": {"arguments": "{}"}},
                    {"id": "call_empty_name", "type": "function", "function": {"name": "  ", "arguments": "{}"}}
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
        .expect("malformed tool_call entries must be isolated, not fail the response");
    assert_eq!(response.tool_calls.len(), 3);
    assert_eq!(response.tool_calls[0].id, "call_ok");
    assert_eq!(response.tool_calls[0].name, "read_file");
    assert_eq!(response.tool_calls[1].id, "");
    assert_eq!(response.tool_calls[1].name, "search");
    assert_eq!(response.tool_calls[2].id, "");
    assert_eq!(response.tool_calls[2].name, "list_files");
}

#[test]
fn context_length_classifier_positive_and_negative_matrix() {
    use caduceus::llm::client::{
        is_context_length_400_body, is_context_length_400_str, is_context_length_error,
    };

    for positive in [
        r#"{"error":{"code":"context_length_exceeded","message":"too big"}}"#,
        r#"{"error":{"message":"This model's maximum context length is 128000 tokens"}}"#,
        r#"{"error":{"message":"prompt is too long: 210000 tokens > 200000 maximum"}}"#,
        r#"{"error":{"message":"Request exceeds max_model_len of 65536"}}"#,
        r#"{"error":{"message":"Input is too long for requested model"}}"#,
        r#"{"error":{"message":"exceeds the available context size (32768)"}}"#,
        r#"{"error":{"message":"Please reduce the length of the messages or completion"}}"#,
        r#"{"error":{"message":"token count exceeds limit"}}"#,
    ] {
        assert!(
            is_context_length_400_body(positive.as_bytes()),
            "expected positive match: {positive}"
        );
        assert!(is_context_length_400_str(positive));
    }

    for negative in [
        r#"{"error":{"param":"response_format","message":"json_schema unsupported"}}"#,
        r#"{"error":{"param":"tools","message":"Invalid tool_calls argument"}}"#,
        r#"{"error":{"message":"unexpected tool_call_id call_1"}}"#,
        r#"{"error":{"message":"unknown model test-model"}}"#,
        r#"{"error":{"message":"max_tokens exceeds maximum allowed output tokens"}}"#,
        "",
    ] {
        assert!(
            !is_context_length_400_body(negative.as_bytes()),
            "expected negative match: {negative}"
        );
    }

    // Error helper matches only status 400 with context-length marker.
    assert!(is_context_length_error(&CaduceusError::LlmApi {
        status: 400,
        message: "maximum context length exceeded".to_string(),
    }));
    assert!(!is_context_length_error(&CaduceusError::LlmApi {
        status: 500,
        message: "maximum context length exceeded".to_string(),
    }));
    assert!(!is_context_length_error(&CaduceusError::LlmApi {
        status: 400,
        message: "unknown model".to_string(),
    }));
}

#[tokio::test]
async fn context_length_400_with_late_marker_and_json_schema_does_not_walk_ladder() {
    let server = MockServer::start().await;
    let padding = "x".repeat(700);
    let body = json!({
        "error": {
            "param": "response_format",
            "message": format!("{padding} json_schema rejected: context_length_exceeded")
        }
    })
    .to_string();
    mount_completion(&server, ResponseTemplate::new(400).set_body_string(body)).await;

    let client = client_for(&server);
    let mut request = ChatRequest::new("test-model", vec![ChatMessage::user("hi")]);
    request.response_format = Some(ResponseFormat::JsonSchemaStrict {
        name: "findings".to_string(),
        schema: json!({"type": "object"}),
    });
    let err = client
        .complete(request, None)
        .await
        .expect_err("context-length 400 must fail immediately");
    assert!(
        caduceus::llm::client::is_context_length_error(&err),
        "marker must survive truncation: {err}"
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    assert_eq!(client.model_ladder_level("test-model"), 0);
}
