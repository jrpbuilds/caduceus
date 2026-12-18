//! Canonical usage-leg extraction (CAD-119): recorded-shape
//! fixtures for the Tier 1 OpenAI-wire endpoints (Experiential,
//! OpenRouter, LiteLLM standard shape) driven through the real
//! client parse path. Fixtures are docs-derived shapes (the
//! §3 worked-example token shape: prompt 1000 incl. 200 cached,
//! completion 50 incl. 10 reasoning, total 1050).

use std::time::Duration;

use caduceus::config::LlmConfig;
use caduceus::llm::{ChatClient, ChatRequest, ReqwestChatClient};
use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn client_for(server: &MockServer) -> ReqwestChatClient {
    ReqwestChatClient::new(
        &LlmConfig {
            base_url: Some(format!("{}/v1", server.uri())),
            model: Some("test-model".to_string()),
            verifier_model: None,
            api_key: Some("sk-test".to_string()),
        },
        Duration::from_secs(30),
    )
    .expect("client builds")
    .with_base_delay(Duration::ZERO)
}

async fn usage_of(usage: Value) -> caduceus::review::TokenUsage {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "model": "test-model",
            "choices": [{
                "message": {"role": "assistant", "content": "ok"},
                "finish_reason": "stop"
            }],
            "usage": usage
        })))
        .mount(&server)
        .await;
    let client = client_for(&server);
    let request = ChatRequest::new("test-model", vec![caduceus::llm::ChatMessage::user("hi")]);
    client
        .complete(request, None)
        .await
        .expect("request succeeds")
        .usage
        .expect("usage present")
}

const FULL_DETAILS: &str = r#"{
    "prompt_tokens": 1000,
    "completion_tokens": 50,
    "total_tokens": 1050,
    "prompt_tokens_details": {"cached_tokens": 200, "cache_write_tokens": 0},
    "completion_tokens_details": {"reasoning_tokens": 10}
}"#;

fn full_details_with(extra: Value) -> Value {
    let mut value: Value = serde_json::from_str(FULL_DETAILS).expect("fixture parses");
    value
        .as_object_mut()
        .expect("usage object")
        .extend(extra.as_object().expect("extra object").clone());
    value
}

#[tokio::test]
async fn experiential_full_details_derive_complete_legs() {
    let usage = usage_of(full_details_with(json!({"cost": 0.25, "is_byok": false}))).await;
    assert_eq!(usage.input_uncached, Some(800), "prompt minus cache legs");
    assert_eq!(usage.cache_read, Some(200));
    assert_eq!(usage.cache_write, Some(0), "reported zero is a known leg");
    assert_eq!(
        usage.output_visible,
        Some(40),
        "completion minus reasoning subset"
    );
    assert_eq!(usage.reasoning, Some(10));
    assert!(usage.legs_complete, "all legs + total reconciles");
    assert_eq!(usage.reported_charged_micro_usd, Some(250_000));
    assert_eq!(usage.upstream_micro_usd, None);
    assert_eq!(usage.is_byok, Some(false));
}

#[tokio::test]
async fn experiential_byok_carries_upstream_basis() {
    let usage = usage_of(full_details_with(json!({
        "cost": 0,
        "is_byok": true,
        "cost_details": {"upstream_inference_cost": 0.3012}
    })))
    .await;
    assert_eq!(
        usage.upstream_micro_usd,
        Some(301_200),
        "rung-1 undiscounted basis"
    );
    assert_eq!(
        usage.reported_charged_micro_usd,
        Some(0),
        "BYOK settles charged 0"
    );
    assert_eq!(usage.is_byok, Some(true));
    assert!(usage.legs_complete);
}

#[tokio::test]
async fn experiential_reasoning_absent_route_degrades_loudly() {
    // Haiku-route shape (catalogue capability: no reasoning
    // reporting, no observed cache write): unknown legs stay
    // None, never 0.
    let usage = usage_of(json!({
        "prompt_tokens": 1000,
        "completion_tokens": 50,
        "total_tokens": 1050,
        "prompt_tokens_details": {"cached_tokens": 200},
        "cost": 0.3012
    }))
    .await;
    assert_eq!(usage.input_uncached, Some(800));
    assert_eq!(usage.cache_read, Some(200));
    assert_eq!(
        usage.cache_write, None,
        "unobserved write leg stays unknown"
    );
    assert_eq!(usage.output_visible, Some(50), "all completion visible");
    assert_eq!(usage.reasoning, None);
    assert!(!usage.legs_complete);
}

#[tokio::test]
async fn openrouter_split_upstream_costs_sum_to_basis() {
    let usage = usage_of(full_details_with(json!({
        "cost": 0.06,
        "is_byok": false,
        "cost_details": {
            "upstream_inference_prompt_cost": 0.01,
            "upstream_inference_completions_cost": 0.0078
        }
    })))
    .await;
    assert_eq!(
        usage.upstream_micro_usd,
        Some(17_800),
        "prompt+completion upstream"
    );
    assert_eq!(
        usage.reported_charged_micro_usd,
        Some(60_000),
        "credits are telemetry"
    );
}

#[tokio::test]
async fn openrouter_details_absent_keeps_upstream_only() {
    let usage = usage_of(json!({
        "prompt_tokens": 1000,
        "completion_tokens": 50,
        "total_tokens": 1050,
        "cost": 0.06,
        "cost_details": {
            "upstream_inference_prompt_cost": 0.01,
            "upstream_inference_completions_cost": 0.0078
        }
    }))
    .await;
    assert_eq!(usage.upstream_micro_usd, Some(17_800));
    assert_eq!(
        usage.input_uncached, None,
        "no details => legs unknown, not prompt"
    );
    assert_eq!(usage.cache_read, None);
    assert_eq!(usage.output_visible, Some(50));
    assert!(!usage.legs_complete);
}

#[tokio::test]
async fn openrouter_byok_fee_is_telemetry_upstream_is_basis() {
    let usage = usage_of(full_details_with(json!({
        "cost": 0.003,
        "is_byok": true,
        "cost_details": {
            "upstream_inference_prompt_cost": 0.24,
            "upstream_inference_completions_cost": 0.0612
        }
    })))
    .await;
    assert_eq!(
        usage.reported_charged_micro_usd,
        Some(3_000),
        "5% fee recorded, not judged"
    );
    assert_eq!(usage.upstream_micro_usd, Some(301_200));
}

#[tokio::test]
async fn litellm_none_deleted_subfields_stay_unknown() {
    // LiteLLM serialisation deletes None-valued detail subfields:
    // absent cache_write_tokens is unknown, not zero.
    let usage = usage_of(json!({
        "prompt_tokens": 1000,
        "completion_tokens": 50,
        "total_tokens": 1050,
        "prompt_tokens_details": {"cached_tokens": 200},
        "completion_tokens_details": {"reasoning_tokens": 10}
    }))
    .await;
    assert_eq!(usage.cache_write, None);
    assert_eq!(usage.input_uncached, Some(800));
    assert_eq!(usage.output_visible, Some(40));
    assert!(!usage.legs_complete, "missing subfield => partial legs");
}

#[tokio::test]
async fn total_only_response_keeps_witness_without_legs() {
    let usage = usage_of(json!({"total_tokens": 1050})).await;
    assert_eq!(usage.total_tokens, Some(1050));
    assert_eq!(usage.prompt_tokens, None);
    assert_eq!(usage.input_uncached, None);
    assert!(!usage.legs_complete);
}

#[tokio::test]
async fn disjoint_reasoning_derivation_reconciles_against_total() {
    // xAI-official-example arithmetic (32+9+94=135): completion
    // excludes reasoning; the witness picks the disjoint reading.
    let usage = usage_of(json!({
        "prompt_tokens": 32,
        "completion_tokens": 9,
        "total_tokens": 135,
        "prompt_tokens_details": {"cached_tokens": 0, "cache_write_tokens": 0},
        "completion_tokens_details": {"reasoning_tokens": 94}
    }))
    .await;
    assert_eq!(
        usage.output_visible,
        Some(9),
        "disjoint: completion stays visible-only"
    );
    assert_eq!(usage.reasoning, Some(94));
    assert!(
        usage.legs_complete,
        "disjoint derivation reconciles with the total"
    );
}

#[tokio::test]
async fn total_mismatch_marks_legs_incomplete_but_keeps_witness() {
    let usage = usage_of(full_details_with(json!({}))).await;
    assert!(usage.legs_complete, "baseline fixture reconciles");
    let mismatched = usage_of(json!({
        "prompt_tokens": 1000,
        "completion_tokens": 50,
        "total_tokens": 9999,
        "prompt_tokens_details": {"cached_tokens": 200, "cache_write_tokens": 0},
        "completion_tokens_details": {"reasoning_tokens": 10}
    }))
    .await;
    assert_eq!(mismatched.total_tokens, Some(9999), "witness kept verbatim");
    assert!(!mismatched.legs_complete, "no derivation matches the total");
    assert_eq!(
        mismatched.output_visible,
        Some(40),
        "subset legs retained, labelled"
    );
}

#[tokio::test]
async fn cost_only_response_still_yields_usage_witness() {
    let usage = usage_of(json!({
        "cost": 0.5,
        "cost_details": {"upstream_inference_cost": 0.4}
    }))
    .await;
    assert_eq!(usage.upstream_micro_usd, Some(400_000));
    assert_eq!(usage.reported_charged_micro_usd, Some(500_000));
    assert_eq!(usage.total_tokens, None);
    assert!(!usage.legs_complete);
}

#[tokio::test]
async fn garbage_details_are_tolerated_as_absent() {
    let usage = usage_of(json!({
        "prompt_tokens": 1000,
        "completion_tokens": 50,
        "total_tokens": 1050,
        "prompt_tokens_details": "garbage",
        "completion_tokens_details": {"reasoning_tokens": "ten"},
        "cost": "free"
    }))
    .await;
    assert_eq!(usage.prompt_tokens, Some(1000));
    assert_eq!(usage.cache_read, None);
    assert_eq!(usage.reasoning, None);
    assert_eq!(usage.reported_charged_micro_usd, None);
    assert!(!usage.legs_complete);
}

#[tokio::test]
async fn absurd_cost_reads_absent_not_saturated() {
    // A finite-but-astronomical provider cost must not saturate
    // to u64::MAX micro-USD (rung-1 judging would fire any
    // ceiling on garbage): both witnesses read absent, legs
    // still extract.
    let usage = usage_of(json!({
        "prompt_tokens": 1000,
        "completion_tokens": 50,
        "total_tokens": 1050,
        "cost": 1e308,
        "cost_details": {"upstream_inference_cost": 1e308}
    }))
    .await;
    assert_eq!(usage.reported_charged_micro_usd, None);
    assert_eq!(usage.upstream_micro_usd, None);
    assert_eq!(usage.prompt_tokens, Some(1000));
    assert_eq!(usage.completion_tokens, Some(50));
}
