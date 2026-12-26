//! Canonical usage-leg extraction (CAD-119): recorded-shape
//! fixtures for the Tier 1 OpenAI-wire endpoints (Experiential,
//! OpenRouter, LiteLLM standard shape) driven through the real
//! client parse path. Fixtures are docs-derived shapes (the
//! §3 worked-example token shape: prompt 1000 incl. 200 cached,
//! completion 50 incl. 10 reasoning, total 1050).
//!
//! Tier-2 DeepSeek direct, Z.ai, Mistral, xAI, and OpenAI shapes below are synthetic
//! wiremock fixtures built from each provider's documented
//! usage schema, not live captures; live-capture replacement
//! is tracked in the Tier-2 prep (a details-absent live
//! variant would be a core extractor escalation, pinned by
//! the fallback cases).

use std::time::Duration;

use caduceus::config::{LlmConfig, UsdRates};
use caduceus::llm::{ChatClient, ChatRequest, ReqwestChatClient};
use caduceus::review::engine::usd::{billed_equivalent_tokens, judge_response, CostSource};
use caduceus::review::TokenUsage;
use caduceus::review::{legs_incomplete_reason, LegsIncompleteReason};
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
async fn missing_write_leg_stamps_cache_write_absent_reason() {
    // T5d (#737): the finder-shaped gap — cache read reported,
    // cache write never reported — names its missing leg.
    // Under conditional completeness (#753) the reported legs
    // sum to the total (identity pins the write leg at zero),
    // so the flag reads complete; the T5d codes still name the
    // absence (non-empty reasons do not imply incompleteness).
    let usage = usage_of(json!({
        "prompt_tokens": 1000,
        "completion_tokens": 50,
        "total_tokens": 1050,
        "prompt_tokens_details": {"cached_tokens": 200},
        "completion_tokens_details": {"reasoning_tokens": 10}
    }))
    .await;
    assert_eq!(usage.cache_write, None);
    assert!(
        usage.legs_complete,
        "reconciled identity reads complete (#753)"
    );
    assert_eq!(
        usage.legs_incomplete_reasons,
        vec!["cache_write_absent".to_string()],
        "only the write leg is missing"
    );
}

#[tokio::test]
async fn absent_details_stamp_every_absent_leg_reason() {
    let usage = usage_of(json!({
        "prompt_tokens": 1000,
        "completion_tokens": 50,
        "total_tokens": 1050
    }))
    .await;
    assert!(!usage.legs_complete);
    assert_eq!(
        usage.legs_incomplete_reasons,
        vec![
            "input_uncached_absent".to_string(),
            "cache_read_absent".to_string(),
            "cache_write_absent".to_string(),
            "reasoning_absent".to_string(),
            "legs_sum_mismatch".to_string(),
        ],
        "totals-only row: every unreported leg named, output leg present"
    );
}

#[tokio::test]
async fn total_mismatch_stamps_legs_sum_mismatch_only() {
    let mut value: Value = serde_json::from_str(FULL_DETAILS).expect("fixture parses");
    value["total_tokens"] = json!(9999);
    let usage = usage_of(value).await;
    assert!(!usage.legs_complete);
    assert_eq!(
        usage.legs_incomplete_reasons,
        vec!["legs_sum_mismatch".to_string()],
        "all legs present but the sum misses the reported total"
    );
}

#[tokio::test]
async fn output_absent_stamps_output_visible_absent_in_order() {
    // Gen-2 pin (#737 T5d): completion absent while prompt/total
    // are reported — the output leg cannot be derived, so its
    // code lands between cache_write_absent and reasoning_absent
    // in the documented emission order (reasoning itself is
    // reported here, so no reasoning code).
    let usage = usage_of(json!({
        "prompt_tokens": 1000,
        "total_tokens": 1050,
        "prompt_tokens_details": {"cached_tokens": 200},
        "completion_tokens_details": {"reasoning_tokens": 10}
    }))
    .await;
    assert_eq!(usage.output_visible, None);
    assert_eq!(
        usage.legs_incomplete_reasons,
        vec![
            "cache_write_absent".to_string(),
            "output_visible_absent".to_string(),
            "legs_sum_mismatch".to_string(),
        ],
        "output leg absent; reported sum misses the total"
    );
}

#[tokio::test]
async fn no_total_skips_sum_mismatch_code() {
    // Gen-2 pin (#737 T5d): without a total witness there is
    // nothing to mismatch against — absent legs are named, but
    // no legs_sum_mismatch is emitted.
    let usage = usage_of(json!({
        "prompt_tokens": 1000,
        "completion_tokens": 50,
        "prompt_tokens_details": {"cached_tokens": 200},
        "completion_tokens_details": {"reasoning_tokens": 10}
    }))
    .await;
    assert_eq!(usage.total_tokens, None);
    assert_eq!(
        usage.legs_incomplete_reasons,
        vec!["cache_write_absent".to_string()],
        "only the write leg missing; no total to mismatch"
    );
}

#[tokio::test]
async fn complete_legs_stamp_no_reasons_and_reported_write_round_trips() {
    let mut value: Value = serde_json::from_str(FULL_DETAILS).expect("fixture parses");
    value["prompt_tokens_details"]["cache_write_tokens"] = json!(7);
    value["prompt_tokens"] = json!(1007);
    value["total_tokens"] = json!(1057);
    let usage = usage_of(value).await;
    assert_eq!(usage.cache_write, Some(7), "finder cache_write captured");
    assert!(usage.legs_complete, "all legs + total reconciles");
    assert!(
        usage.legs_incomplete_reasons.is_empty(),
        "complete legs carry no reason codes"
    );
    assert_eq!(usage.tool_calls, 0, "no tool calls on the wire message");
}

#[tokio::test]
async fn wire_tool_calls_stamp_distinct_ids_on_usage() {
    // T5a (#737): the per-response count rides the usage row —
    // distinct ids after accumulation (a chunked repeat of
    // call_1 does not double-count).
    let server = MockServer::start().await;
    let usage_value: Value = serde_json::from_str(FULL_DETAILS).expect("fixture parses");
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "model": "test-model",
            "choices": [{
                "message": {"role": "assistant", "content": null, "tool_calls": [
                    {"id": "call_1", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\":"}},
                    {"id": "call_2", "type": "function", "function": {"name": "search", "arguments": "{}"}},
                    {"id": "call_1", "type": "function", "function": {"name": "read_file", "arguments": "\"x.rs\"}"}}
                ]},
                "finish_reason": "tool_calls"
            }],
            "usage": usage_value
        })))
        .mount(&server)
        .await;
    let client = client_for(&server);
    let request = ChatRequest::new("test-model", vec![caduceus::llm::ChatMessage::user("hi")]);
    let response = client
        .complete(request, None)
        .await
        .expect("request succeeds");
    assert_eq!(response.tool_calls.len(), 2);
    let usage = response.usage.expect("usage present");
    assert_eq!(usage.tool_calls, 2, "distinct parsed tool calls");
}

/// Gen-1 api-compat pin (#737): the six T5 fields skip
/// serialisation at their defaults, so a default usage row
/// keeps the pre-T5 wire shape an older v3 reader accepts
/// under `deny_unknown_fields`; stamped rows round-trip.
#[test]
fn t5_defaults_stay_out_of_serialised_usage() {
    let default_row = TokenUsage::default();
    let value = serde_json::to_value(&default_row).expect("serialise default usage");
    for key in [
        "tool_calls",
        "legs_incomplete_reasons",
        "prompt_prime_bytes",
        "prompt_history_bytes",
        "prompt_schema_bytes",
        "diet_rewrote_before_send",
    ] {
        assert!(value.get(key).is_none(), "default {key} omitted from wire");
    }
    let stamped = TokenUsage {
        tool_calls: 2,
        legs_incomplete_reasons: vec!["cache_write_absent".to_string()],
        prompt_prime_bytes: Some(10),
        prompt_history_bytes: Some(20),
        prompt_schema_bytes: Some(30),
        diet_rewrote_before_send: true,
        ..TokenUsage::default()
    };
    let back: TokenUsage =
        serde_json::from_value(serde_json::to_value(&stamped).expect("serialise stamped"))
            .expect("stamped usage round-trips");
    assert_eq!(back, stamped);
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
async fn experiential_reasoning_absent_route_reconciles_against_total() {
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
    assert!(
        usage.legs_complete,
        "reported legs sum to the total: unreported legs pin at zero (#738)"
    );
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
    assert!(
        usage.legs_complete,
        "identity pins the deleted write leg at zero (#738)"
    );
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

#[tokio::test]
async fn deepseek_reasoner_cache_hit_shape_derives_legs_and_judges_computed() {
    // DeepSeek direct documented shape: prompt = hit + miss,
    // hit duplicated as prompt_tokens_details.cached_tokens and
    // top-level prompt_cache_hit_tokens; reasoning inside
    // completion; cache writes implicit (never reported).
    let usage = usage_of(json!({
        "prompt_tokens": 1000,
        "prompt_cache_hit_tokens": 200,
        "prompt_cache_miss_tokens": 800,
        "completion_tokens": 50,
        "total_tokens": 1050,
        "prompt_tokens_details": {"cached_tokens": 200},
        "completion_tokens_details": {"reasoning_tokens": 10}
    }))
    .await;
    assert_eq!(usage.input_uncached, Some(800), "miss = prompt - hit");
    assert_eq!(usage.cache_read, Some(200));
    assert_eq!(usage.cache_write, None, "implicit caching: write unmetered");
    assert_eq!(usage.output_visible, Some(40));
    assert_eq!(usage.reasoning, Some(10));
    assert!(usage.legs_complete, "identity pins write at zero (#738)");
    assert_eq!(usage.upstream_micro_usd, None);
    assert_eq!(usage.reported_charged_micro_usd, None);

    // deepseek-flash off-peak standard card (DeepSeek published
    // pricing, fetched 2026-12-18): miss $0.15, hit $0.003,
    // output $0.60 per Mtok; reasoning defaults to output.
    let rates = UsdRates {
        input_nano: 150_000_000,
        cache_read_nano: 3_000_000,
        cache_write_nano: None,
        output_nano: 600_000_000,
        reasoning_nano: None,
        long_context: None,
        context_tiers: Vec::new(),
    };
    let (micro_usd, source, legs_complete) = judge_response(Some(&usage), Some(&rates));
    assert_eq!(micro_usd, 151, "800 miss + 200 hit + 50 output-priced");
    assert_eq!(source, CostSource::Computed);
    assert!(legs_complete);
}

#[tokio::test]
async fn deepseek_chat_cold_request_reports_zero_hit() {
    // Cold request: hit reported as exact zero (a known leg),
    // no reasoning detail on the non-thinking shape.
    let usage = usage_of(json!({
        "prompt_tokens": 1000,
        "prompt_cache_hit_tokens": 0,
        "prompt_cache_miss_tokens": 1000,
        "completion_tokens": 50,
        "total_tokens": 1050,
        "prompt_tokens_details": {"cached_tokens": 0}
    }))
    .await;
    assert_eq!(usage.input_uncached, Some(1000));
    assert_eq!(usage.cache_read, Some(0), "reported zero is a known leg");
    assert_eq!(usage.cache_write, None);
    assert_eq!(usage.output_visible, Some(50));
    assert_eq!(usage.reasoning, None);
    assert!(
        usage.legs_complete,
        "reported legs account for the total (#738)"
    );
}

#[tokio::test]
async fn deepseek_top_level_hit_miss_without_details_stays_unknown() {
    // Contingency pin (prep §7.1): if any live DeepSeek variant
    // emits only the top-level hit/miss fields without
    // prompt_tokens_details, extraction keeps legs unknown
    // rather than guessing — the slice then escalates to a core
    // fallback instead of silently mispricing.
    let usage = usage_of(json!({
        "prompt_tokens": 1000,
        "prompt_cache_hit_tokens": 200,
        "prompt_cache_miss_tokens": 800,
        "completion_tokens": 50,
        "total_tokens": 1050,
        "completion_tokens_details": {"reasoning_tokens": 10}
    }))
    .await;
    assert_eq!(usage.input_uncached, None);
    assert_eq!(usage.cache_read, None);
    assert_eq!(usage.output_visible, Some(40));
    assert_eq!(usage.reasoning, Some(10));
    assert!(!usage.legs_complete);
}

/// glm-5.3-flash standard card (Z.ai published pricing,
/// fetched 2026-12-18): input $0.15, cached $0.03, output
/// $0.50 per Mtok.
fn zai_flash_rates() -> UsdRates {
    UsdRates {
        input_nano: 150_000_000,
        cache_read_nano: 30_000_000,
        cache_write_nano: None,
        output_nano: 500_000_000,
        reasoning_nano: None,
        long_context: None,
        context_tiers: Vec::new(),
    }
}

#[tokio::test]
async fn zai_cached_present_shape_derives_legs_and_judges_computed() {
    // Z.ai documented shape: trio plus
    // prompt_tokens_details.cached_tokens; no reasoning count
    // (thinking rides content), no cache-write, no cost.
    let usage = usage_of(json!({
        "prompt_tokens": 1000,
        "completion_tokens": 50,
        "total_tokens": 1050,
        "prompt_tokens_details": {"cached_tokens": 200}
    }))
    .await;
    assert_eq!(
        usage.input_uncached,
        Some(800),
        "prompt minus cached subset"
    );
    assert_eq!(usage.cache_read, Some(200));
    assert_eq!(usage.cache_write, None, "implicit reuse: write unmetered");
    assert_eq!(
        usage.output_visible,
        Some(50),
        "thinking tokens price as output"
    );
    assert_eq!(usage.reasoning, None);
    assert!(
        usage.legs_complete,
        "identity pins write/reasoning at zero (#738)"
    );
    assert_eq!(usage.upstream_micro_usd, None);
    assert_eq!(usage.reported_charged_micro_usd, None);

    // glm-5.3-flash standard card (Z.ai published pricing,
    // fetched 2026-12-18): input $0.15, cached $0.03,
    // output $0.50 per Mtok. Storage fee excluded (free at fetch).
    let rates = zai_flash_rates();
    let (micro_usd, source, legs_complete) = judge_response(Some(&usage), Some(&rates));
    assert_eq!(micro_usd, 151, "800 input + 200 cached + 50 output");
    assert_eq!(source, CostSource::Computed);
    assert!(legs_complete);
}

#[tokio::test]
async fn zai_details_absent_prices_prompt_at_input_superset() {
    // Degraded/trio-only shape (prep §4 twin): cached reporting
    // is intermittent, so absence keeps both cache legs
    // unknown and judging prices the whole prompt at the input
    // rate (rung-3 superset estimate, labelled Estimated).
    let usage = usage_of(json!({
        "prompt_tokens": 1000,
        "completion_tokens": 50,
        "total_tokens": 1050
    }))
    .await;
    assert_eq!(usage.input_uncached, None);
    assert_eq!(usage.cache_read, None);
    assert_eq!(usage.cache_write, None);
    assert_eq!(usage.output_visible, Some(50));
    assert_eq!(usage.reasoning, None);
    assert!(!usage.legs_complete);

    let rates = zai_flash_rates();
    let (micro_usd, source, legs_complete) = judge_response(Some(&usage), Some(&rates));
    assert_eq!(micro_usd, 175, "1000 at input (cached inside) + 50 output");
    assert_eq!(source, CostSource::Estimated);
    assert!(!legs_complete);
}

#[tokio::test]
async fn zai_cached_zero_is_a_known_leg() {
    // Cold request reporting cached_tokens: 0 — zero is
    // observed, distinct from the details-absent unknown.
    let usage = usage_of(json!({
        "prompt_tokens": 1000,
        "completion_tokens": 50,
        "total_tokens": 1050,
        "prompt_tokens_details": {"cached_tokens": 0}
    }))
    .await;
    assert_eq!(usage.input_uncached, Some(1000));
    assert_eq!(usage.cache_read, Some(0), "reported zero is a known leg");
    assert_eq!(usage.cache_write, None);
    assert_eq!(usage.reasoning, None);
    assert!(
        usage.legs_complete,
        "identity pins write/reasoning at zero (#738)"
    );
}

/// Mistral Large standard card as documented in the Mistral
/// docs pricing FAQ (fetched 2026-12-18): $0.50 input /
/// $1.50 output per Mtok, cached input at the generic
/// 10%-of-input rule. Test-rate card only; operators declare
/// the card for their configured endpoint variant.
fn mistral_large_rates() -> UsdRates {
    UsdRates {
        input_nano: 500_000_000,
        cache_read_nano: 50_000_000,
        cache_write_nano: None,
        output_nano: 1_500_000_000,
        reasoning_nano: None,
        long_context: None,
        context_tiers: Vec::new(),
    }
}

#[tokio::test]
async fn mistral_cached_present_shape_derives_legs_and_judges_computed() {
    // Mistral documented native shape served on the
    // OpenAI-compat base: prompt incl. cached (64-token
    // blocks), audio detail ignored, service_tier ignored
    // for judging; no reasoning count, no cache-write.
    let usage = usage_of(json!({
        "prompt_tokens": 1024,
        "completion_tokens": 50,
        "total_tokens": 1074,
        "prompt_tokens_details": {"audio_tokens": 64, "cached_tokens": 256},
        "prompt_audio_seconds": 0,
        "service_tier": "standard"
    }))
    .await;
    assert_eq!(
        usage.input_uncached,
        Some(768),
        "prompt minus cached subset"
    );
    assert_eq!(usage.cache_read, Some(256));
    assert_eq!(usage.cache_write, None, "implicit prefix caching");
    assert_eq!(usage.output_visible, Some(50));
    assert_eq!(usage.reasoning, None);
    assert!(
        usage.legs_complete,
        "identity pins write/reasoning at zero (#738)"
    );
    assert_eq!(usage.upstream_micro_usd, None);
    assert_eq!(usage.reported_charged_micro_usd, None);

    let (micro_usd, source, legs_complete) =
        judge_response(Some(&usage), Some(&mistral_large_rates()));
    assert_eq!(micro_usd, 472, "768 input + 256 cached + 50 output");
    assert_eq!(source, CostSource::Computed);
    assert!(legs_complete);
}

#[tokio::test]
async fn mistral_cold_cached_omitted_prices_prompt_at_input_superset() {
    // Cold request: cached_tokens omitted on miss (compat
    // bare-trio twin of the cached shape judging identically
    // to Z.ai details-absent): legs unknown, prompt prices
    // whole at the input rate, labelled Estimated.
    let usage = usage_of(json!({
        "prompt_tokens": 1024,
        "completion_tokens": 50,
        "total_tokens": 1074
    }))
    .await;
    assert_eq!(usage.input_uncached, None);
    assert_eq!(usage.cache_read, None);
    assert_eq!(usage.cache_write, None);
    assert_eq!(usage.output_visible, Some(50));
    assert_eq!(usage.reasoning, None);
    assert!(!usage.legs_complete);

    let (micro_usd, source, legs_complete) =
        judge_response(Some(&usage), Some(&mistral_large_rates()));
    assert_eq!(micro_usd, 587, "1024 at input (cached inside) + 50 output");
    assert_eq!(source, CostSource::Estimated);
    assert!(!legs_complete);
}

#[tokio::test]
async fn mistral_cached_zero_is_a_known_leg() {
    let usage = usage_of(json!({
        "prompt_tokens": 1024,
        "completion_tokens": 50,
        "total_tokens": 1074,
        "prompt_tokens_details": {"cached_tokens": 0}
    }))
    .await;
    assert_eq!(usage.input_uncached, Some(1024));
    assert_eq!(usage.cache_read, Some(0), "reported zero is a known leg");
    assert_eq!(usage.cache_write, None);
    assert_eq!(usage.reasoning, None);
    assert!(
        usage.legs_complete,
        "identity pins write/reasoning at zero (#738)"
    );
}

/// grok-4.20 standard card (xAI published models & pricing,
/// fetched 2026-12-18): input $1.25, cached $0.20, output
/// $2.50 per Mtok; reasoning defaults to output (xAI bills
/// reasoning at full completion price).
fn xai_grok_rates() -> UsdRates {
    UsdRates {
        input_nano: 1_250_000_000,
        cache_read_nano: 200_000_000,
        cache_write_nano: None,
        output_nano: 2_500_000_000,
        reasoning_nano: None,
        long_context: None,
        context_tiers: Vec::new(),
    }
}

#[tokio::test]
async fn xai_disjoint_reasoning_shape_derives_legs_and_judges_computed() {
    // xAI official worked-example arithmetic (32+9+94=135):
    // reasoning sits OUTSIDE completion (disjoint reading);
    // core reconciliation picks it against total_tokens.
    // No cache_write_tokens (implicit) keeps Estimated —
    // unlike the #643 disjoint fixture, which reported 0.
    let usage = usage_of(json!({
        "prompt_tokens": 32,
        "completion_tokens": 9,
        "total_tokens": 135,
        "prompt_tokens_details": {"cached_tokens": 0},
        "completion_tokens_details": {"reasoning_tokens": 94}
    }))
    .await;
    assert_eq!(
        usage.output_visible,
        Some(9),
        "disjoint: completion visible-only"
    );
    assert_eq!(usage.reasoning, Some(94));
    assert_eq!(usage.cache_write, None);
    assert!(usage.legs_complete, "identity pins write at zero (#738)");

    let (micro_usd, source, legs_complete) = judge_response(Some(&usage), Some(&xai_grok_rates()));
    assert_eq!(
        micro_usd, 298,
        "32 input + 9 visible + 94 reasoning at output"
    );
    assert_eq!(source, CostSource::Computed);
    assert!(legs_complete);
}

#[tokio::test]
async fn xai_cache_hit_subset_shape_derives_legs_and_judges_computed() {
    // Subset reading reconciles (1000 + 50 = 1050): cached
    // inside prompt, reasoning inside completion.
    let usage = usage_of(json!({
        "prompt_tokens": 1000,
        "completion_tokens": 50,
        "total_tokens": 1050,
        "prompt_tokens_details": {"cached_tokens": 200},
        "completion_tokens_details": {"reasoning_tokens": 10},
        "cost_in_usd_ticks": 11650000
    }))
    .await;
    assert_eq!(
        usage.reported_charged_micro_usd, None,
        "cost_in_usd_ticks is never read as a cost witness"
    );
    assert_eq!(usage.upstream_micro_usd, None);
    assert_eq!(usage.input_uncached, Some(800));
    assert_eq!(usage.cache_read, Some(200));
    assert_eq!(usage.cache_write, None);
    assert_eq!(usage.output_visible, Some(40));
    assert_eq!(usage.reasoning, Some(10));
    assert!(
        usage.legs_complete,
        "reported legs account for the total (#738)"
    );

    let (micro_usd, source, legs_complete) = judge_response(Some(&usage), Some(&xai_grok_rates()));
    assert_eq!(micro_usd, 1165, "800 input + 200 cached + 50 output-priced");
    assert_eq!(source, CostSource::Computed);
    assert!(legs_complete);
}

#[tokio::test]
async fn xai_cold_cached_zero_without_reasoning_detail() {
    let usage = usage_of(json!({
        "prompt_tokens": 1000,
        "completion_tokens": 50,
        "total_tokens": 1050,
        "prompt_tokens_details": {"cached_tokens": 0}
    }))
    .await;
    assert_eq!(usage.input_uncached, Some(1000));
    assert_eq!(usage.cache_read, Some(0), "reported zero is a known leg");
    assert_eq!(usage.cache_write, None);
    assert_eq!(usage.output_visible, Some(50));
    assert_eq!(usage.reasoning, None);
    assert!(
        usage.legs_complete,
        "reported legs account for the total (#738)"
    );

    let (micro_usd, source, _) = judge_response(Some(&usage), Some(&xai_grok_rates()));
    assert_eq!(micro_usd, 1375, "1000 input + 50 output");
    assert_eq!(source, CostSource::Computed);
}

/// gpt-6.2-sol standard card (OpenAI published pricing,
/// fetched 2026-12-18): short input $2.00, cached $0.10,
/// 30m cache-write $2.50, output $10.00 per Mtok; long
/// tier (≥272000 billable input) input $4.00, cached $0.20,
/// 30m write $5.00, output $15.00. Reasoning defaults to
/// the tier's output rate (declared explicitly in long_context
/// so it does not fall back to the base rate).
fn openai_sol_rates() -> UsdRates {
    UsdRates {
        input_nano: 2_000_000_000,
        cache_read_nano: 100_000_000,
        cache_write_nano: Some(2_500_000_000),
        output_nano: 10_000_000_000,
        reasoning_nano: None,
        long_context: Some(caduceus::config::UsdLongContextRates {
            threshold_tokens: 272_000,
            input_nano: Some(4_000_000_000),
            cache_read_nano: Some(200_000_000),
            cache_write_nano: Some(5_000_000_000),
            output_nano: Some(15_000_000_000),
            reasoning_nano: Some(15_000_000_000),
        }),
        context_tiers: Vec::new(),
    }
}

#[tokio::test]
async fn openai_full_details_derive_complete_legs_and_judge_computed() {
    // Richest Tier-2 shape: every leg reported incl. cache
    // writes (TTL sub-detail rides along and is ignored —
    // one blended declared cache_write rate judges) and
    // predicted-output extras inside completion. Unknown
    // usage fields such as service_tier are ignored: the
    // judged figure below is the no-service_tier figure.
    let usage = usage_of(json!({
        "prompt_tokens": 1000,
        "completion_tokens": 50,
        "total_tokens": 1050,
        "prompt_tokens_details": {
            "cached_tokens": 200,
            "cache_write_tokens": 100,
            "cache_write_tokens_details": {"ttl_30m_tokens": 100}
        },
        "completion_tokens_details": {
            "reasoning_tokens": 10,
            "accepted_prediction_tokens": 4,
            "rejected_prediction_tokens": 1
        },
        "service_tier": "flex"
    }))
    .await;
    assert_eq!(usage.input_uncached, Some(700), "prompt minus cache legs");
    assert_eq!(usage.cache_read, Some(200));
    assert_eq!(usage.cache_write, Some(100));
    assert_eq!(usage.output_visible, Some(40));
    assert_eq!(usage.reasoning, Some(10));
    assert!(usage.legs_complete, "all legs observed: the Computed rung");

    let (micro_usd, source, legs_complete) =
        judge_response(Some(&usage), Some(&openai_sol_rates()));
    assert_eq!(
        micro_usd, 2170,
        "700 + 200 cached + 100 write + 50 output-priced"
    );
    assert_eq!(source, CostSource::Computed);
    assert!(legs_complete);
}

#[tokio::test]
async fn openai_reasoning_subset_shape_judges_computed() {
    // Reasoning inside completion (subset), zero cache legs
    // reported: still Computed — reported zeros are known legs.
    let usage = usage_of(json!({
        "prompt_tokens": 1000,
        "completion_tokens": 50,
        "total_tokens": 1050,
        "prompt_tokens_details": {"cached_tokens": 0, "cache_write_tokens": 0},
        "completion_tokens_details": {"reasoning_tokens": 10}
    }))
    .await;
    assert_eq!(usage.input_uncached, Some(1000));
    assert_eq!(usage.cache_read, Some(0));
    assert_eq!(usage.cache_write, Some(0));
    assert_eq!(usage.output_visible, Some(40));
    assert_eq!(usage.reasoning, Some(10));
    assert!(usage.legs_complete);

    let (micro_usd, source, _) = judge_response(Some(&usage), Some(&openai_sol_rates()));
    assert_eq!(
        micro_usd, 2500,
        "1000 input + 40 visible + 10 reasoning at output"
    );
    assert_eq!(source, CostSource::Computed);
}

#[tokio::test]
async fn openai_details_absent_degrades_to_estimated_superset() {
    // Route/model variants that omit detail subfields never
    // reach Computed: legs unknown, prompt at input rate.
    let usage = usage_of(json!({
        "prompt_tokens": 1000,
        "completion_tokens": 50,
        "total_tokens": 1050
    }))
    .await;
    assert_eq!(usage.input_uncached, None);
    assert_eq!(usage.cache_read, None);
    assert_eq!(usage.output_visible, Some(50));
    assert!(!usage.legs_complete);

    let (micro_usd, source, _) = judge_response(Some(&usage), Some(&openai_sol_rates()));
    assert_eq!(micro_usd, 2500, "1000 at input + 50 at output (superset)");
    assert_eq!(source, CostSource::Estimated);
}

#[tokio::test]
async fn openai_long_context_shape_judges_at_long_tier() {
    // Synthetic counts (no live >272k capture — prep §7.3):
    // billable input 300000 ≥ 272000 selects the long tier
    // for every leg of the response.
    let usage = usage_of(json!({
        "prompt_tokens": 300000,
        "completion_tokens": 1000,
        "total_tokens": 301000,
        "prompt_tokens_details": {"cached_tokens": 100000, "cache_write_tokens": 0},
        "completion_tokens_details": {"reasoning_tokens": 100}
    }))
    .await;
    assert_eq!(usage.input_uncached, Some(200000));
    assert_eq!(usage.cache_read, Some(100000));
    assert_eq!(usage.output_visible, Some(900));
    assert_eq!(usage.reasoning, Some(100));
    assert!(usage.legs_complete);

    let (micro_usd, source, _) = judge_response(Some(&usage), Some(&openai_sol_rates()));
    assert_eq!(micro_usd, 835_000, "all legs at long-tier rates");
    assert_eq!(source, CostSource::Computed);
}

#[tokio::test]
async fn legs_incomplete_reason_classifies_shapes() {
    // Complete by identity (Haiku route: write + reasoning
    // unreported, reported sum == total) → None.
    let haiku_route = usage_of(json!({
        "prompt_tokens": 1000,
        "completion_tokens": 50,
        "total_tokens": 1050,
        "prompt_tokens_details": {"cached_tokens": 200}
    }))
    .await;
    assert!(haiku_route.legs_complete);
    assert_eq!(legs_incomplete_reason(&haiku_route), None);

    // Details absent (trio only): legs missing and the
    // reported sum cannot account for the total.
    let details_absent = usage_of(json!({
        "prompt_tokens": 1000,
        "completion_tokens": 50,
        "total_tokens": 1050
    }))
    .await;
    assert!(!details_absent.legs_complete);
    assert_eq!(
        legs_incomplete_reason(&details_absent),
        Some(LegsIncompleteReason::MissingLegs)
    );

    // Every leg reported, total disagrees → TotalMismatch.
    let mismatched = usage_of(json!({
        "prompt_tokens": 1000,
        "completion_tokens": 50,
        "total_tokens": 9999,
        "prompt_tokens_details": {"cached_tokens": 200, "cache_write_tokens": 0},
        "completion_tokens_details": {"reasoning_tokens": 10}
    }))
    .await;
    assert!(!mismatched.legs_complete);
    assert_eq!(
        legs_incomplete_reason(&mismatched),
        Some(LegsIncompleteReason::TotalMismatch)
    );

    // Missing leg plus wrong total: MissingLegs wins — the
    // gap is plausibly the unreported leg's quantity.
    let missing_and_mismatch = usage_of(json!({
        "prompt_tokens": 1000,
        "completion_tokens": 50,
        "total_tokens": 9999,
        "prompt_tokens_details": {"cached_tokens": 200},
        "completion_tokens_details": {"reasoning_tokens": 10}
    }))
    .await;
    assert_eq!(
        legs_incomplete_reason(&missing_and_mismatch),
        Some(LegsIncompleteReason::MissingLegs)
    );

    // Total-only witness: every leg missing → MissingLegs.
    let total_only = usage_of(json!({"total_tokens": 1050})).await;
    assert_eq!(
        legs_incomplete_reason(&total_only),
        Some(LegsIncompleteReason::MissingLegs)
    );

    // No total witness and legs missing → MissingTotal.
    let cost_only = usage_of(json!({"cost": 0.5})).await;
    assert!(!cost_only.legs_complete);
    assert_eq!(
        legs_incomplete_reason(&cost_only),
        Some(LegsIncompleteReason::MissingTotal)
    );

    // Total-less complete: every leg reported, no total
    // witness at all → complete on both readings.
    let total_less = usage_of(json!({
        "prompt_tokens": 1000,
        "completion_tokens": 50,
        "prompt_tokens_details": {"cached_tokens": 200, "cache_write_tokens": 0},
        "completion_tokens_details": {"reasoning_tokens": 10}
    }))
    .await;
    assert!(total_less.legs_complete, "all legs, no total: complete");
    assert_eq!(legs_incomplete_reason(&total_less), None);
}

#[tokio::test]
async fn disclosure_identity_agrees_with_repaired_flag() {
    // AC3 (#738): Slice A disclosure in
    // `billed_equivalent_tokens` is retained unchanged. On
    // every shape where its identity speaks to derivation
    // completeness, it now agrees with the repaired extract
    // flag — the disclosure output cannot regress either way.
    let rates = zai_flash_rates();
    let shapes = vec![
        usage_of(full_details_with(json!({}))).await,
        usage_of(json!({
            "prompt_tokens": 1000,
            "completion_tokens": 50,
            "total_tokens": 1050,
            "prompt_tokens_details": {"cached_tokens": 200}
        }))
        .await,
        usage_of(json!({
            "prompt_tokens": 1000,
            "completion_tokens": 50,
            "total_tokens": 1050
        }))
        .await,
        usage_of(json!({"total_tokens": 1050})).await,
        usage_of(json!({
            "prompt_tokens": 1000,
            "completion_tokens": 50,
            "prompt_tokens_details": {"cached_tokens": 200, "cache_write_tokens": 0},
            "completion_tokens_details": {"reasoning_tokens": 10}
        }))
        .await,
    ];
    for usage in &shapes {
        let (_figure, incomplete) = billed_equivalent_tokens(Some(usage), Some(&rates));
        assert_eq!(
            incomplete, !usage.legs_complete,
            "disclosure parity: prompt={:?} total={:?}",
            usage.prompt_tokens, usage.total_tokens
        );
        assert_eq!(
            legs_incomplete_reason(usage).is_none(),
            usage.legs_complete,
            "reason/flag parity: prompt={:?} total={:?}",
            usage.prompt_tokens,
            usage.total_tokens
        );
    }

    // Deliberate divergence, pinned: all legs reported but
    // the total disagrees. Disclosure prices the reported
    // legs as exact (incomplete = false); the extract flag
    // records that the derivation did not reconcile
    // (TotalMismatch). Both behaviours are pre-existing and
    // retained deliberately.
    let mismatched = usage_of(full_details_with(json!({"total_tokens": 9999}))).await;
    let (_figure, incomplete) = billed_equivalent_tokens(Some(&mismatched), Some(&rates));
    assert!(!incomplete, "disclosure: reported legs price exact");
    assert!(!mismatched.legs_complete, "flag: derivation unreconciled");
    assert_eq!(
        legs_incomplete_reason(&mismatched),
        Some(LegsIncompleteReason::TotalMismatch)
    );
}

#[tokio::test]
async fn partial_split_upstream_cost_returns_none_and_falls_through_to_computed() {
    let rates = zai_flash_rates();

    // Prompt leg only (missing completion leg): must NOT fabricate $0 completion.
    let prompt_only = usage_of(full_details_with(json!({
        "cost_details": {
            "upstream_inference_prompt_cost": 0.01
        }
    })))
    .await;
    assert_eq!(
        prompt_only.upstream_micro_usd, None,
        "partial split upstream cost must not price missing completion leg as $0"
    );
    let (micro, source, _) = judge_response(Some(&prompt_only), Some(&rates));
    assert_eq!(source, CostSource::Computed);
    assert_eq!(micro, 151, "falls through to rung-2 token-leg pricing");

    // Completion leg only (missing prompt leg): must NOT fabricate $0 prompt.
    let completion_only = usage_of(full_details_with(json!({
        "cost_details": {
            "upstream_inference_completions_cost": 0.0078
        }
    })))
    .await;
    assert_eq!(
        completion_only.upstream_micro_usd, None,
        "partial split upstream cost must not price missing prompt leg as $0"
    );
    let (micro, source, _) = judge_response(Some(&completion_only), Some(&rates));
    assert_eq!(source, CostSource::Computed);
    assert_eq!(micro, 151);

    // Negative leg in split pair is rejected instead of offsetting the positive leg.
    let negative_leg = usage_of(full_details_with(json!({
        "cost_details": {
            "upstream_inference_prompt_cost": -0.01,
            "upstream_inference_completions_cost": 0.05
        }
    })))
    .await;
    assert_eq!(negative_leg.upstream_micro_usd, None);

    // Explicit 0.0 on one leg alongside a valid sibling IS complete (both legs reported).
    let explicit_zero_leg = usage_of(full_details_with(json!({
        "cost_details": {
            "upstream_inference_prompt_cost": 0.01,
            "upstream_inference_completions_cost": 0.0
        }
    })))
    .await;
    assert_eq!(explicit_zero_leg.upstream_micro_usd, Some(10_000));
}
