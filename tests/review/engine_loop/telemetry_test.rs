use super::*;

/// AC4 (engine half) + clean-follow-through: a
/// credential-shaped repeated search pattern executes
/// twice (strike, nudge, then clean findings) while no
/// pattern/args/result text reaches the serialized capture;
/// the nudge judges findings_emitted on the clean round.
#[tokio::test]
async fn loop_stats_capture_carries_no_payload_text() {
    let root = tempdir("loop-stats-privacy");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response("c1", "search", r#"{"pattern":"SECRETXYZpattern"}"#),
            tool_response("c2", "search", r#"{"pattern":"SECRETXYZpattern"}"#),
            json_response(FINDING_JSON),
        ],
        vec![],
        vec![],
        vec![verifier_confirmed()],
    );
    let (_result, capture) = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs(&h.cfg, LoopBudgets::default()),
    )
    .await
    .expect("privacy lane completes cleanly");
    let stats = correctness_stats(&capture);
    assert_eq!(stats.results_empty_or_error, 2, "both serves missed");
    assert_eq!(stats.searches_with_hits_distinct, 0);
    assert_eq!(stats.evidence_keys_distinct, 0);
    assert_eq!(stats.first_strike_round, Some(2));
    assert_eq!(
        stats.stall_nudge_outcome,
        CaptureStallNudgeOutcome::FindingsEmitted
    );
    let text = serde_json::to_string(&capture).expect("serialise capture");
    for banned in ["SECRETXYZpattern", "search:SECRETXYZ"] {
        assert!(
            !text.contains(banned),
            "no payload text rides the capture: {banned}"
        );
    }
}

/// Decision (i): single-shot lanes (tools off) carry a
/// zeroed clean stats row, keeping the 1:1 alignment total.
#[tokio::test]
async fn loop_stats_single_shot_zeroed_clean_rows() {
    let root = tempdir("loop-stats-single");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![json_response(FINDING_JSON)],
        vec![],
        vec![],
        vec![verifier_confirmed()],
    );
    let mut inp = inputs(&h.cfg, LoopBudgets::default());
    inp.use_tools = false;
    let (_result, capture) = run_engine(&client, &prep, &h.tools, &inp)
        .await
        .expect("single-shot run completes");
    assert_eq!(capture.finder_lane_loop_stats.len(), 3);
    for row in &capture.finder_lane_loop_stats {
        assert_eq!(row.break_reason, CaptureLoopBreakReason::Clean);
        assert_eq!(row.rounds_run, 0);
        assert_eq!(row.executed_calls, 0);
        assert!(!row.final_pass_ran);
    }
}

/// T5 telemetry: per-send stamps ride the finder usage
/// rows (per-response tool-call counts, prime/history/schema
/// byte hooks), the lane cache aggregates tile at assembly,
/// and the record echoes the preset, prep diff size, and the
/// denormalised PR/head/merge-base trio verbatim.
#[tokio::test]
async fn t5_send_telemetry_stamps_and_capture_echoes() {
    let root = tempdir("loop-t5-telemetry");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let mut tool_resp = tool_response("c1", "read_file", r#"{"path":"src/main.rs"}"#);
    tool_resp.usage = Some(TokenUsage {
        prompt_tokens: Some(1000),
        completion_tokens: Some(10),
        total_tokens: Some(1010),
        input_uncached: Some(800),
        cache_read: Some(200),
        ..Default::default()
    });
    let mut final_resp = json_response(FINDING_JSON);
    final_resp.usage = Some(TokenUsage {
        prompt_tokens: Some(1200),
        completion_tokens: Some(20),
        total_tokens: Some(1220),
        input_uncached: Some(900),
        cache_read: Some(300),
        ..Default::default()
    });
    let client = FakeClient::laned(
        vec![tool_resp, final_resp],
        vec![],
        vec![],
        vec![verifier_confirmed()],
    );
    let (_result, capture) = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs(&h.cfg, LoopBudgets::default()),
    )
    .await
    .expect("engine run");

    // Record echoes (F8 trio, T5b diff size via the v12 prep
    // facts, budget preset).
    assert_eq!(capture.pull_request, 7);
    assert_eq!(capture.head_sha, prep.target.head_sha);
    assert_eq!(capture.merge_base_sha, prep.target.merge_base);
    assert_eq!(capture.reviewable_files as usize, prep.changed_files.len());
    assert_eq!(capture.total_churn as usize, prep.reviewable_churn());
    assert_eq!(capture.budget_preset, "recommended");
    // Synth list (T5c): one launched send, blind response.
    assert_eq!(capture.synth_usage_responses, vec![None]);

    // Per-send stamps on the correctness lane's rows.
    let lane = capture
        .finder_lane_usage_responses
        .iter()
        .find(|row| row.lane.contains("correctness"))
        .expect("correctness lane usage row");
    let rows: Vec<&TokenUsage> = lane
        .usage_responses
        .iter()
        .filter_map(|usage| usage.as_ref())
        .collect();
    assert_eq!(rows.len(), 2, "tool round + findings round");
    assert_eq!(rows[0].tool_calls, 1, "tool round made one call");
    assert_eq!(rows[1].tool_calls, 0, "findings round made none");
    let prime0 = rows[0].prompt_prime_bytes.expect("prime stamped");
    assert!(prime0 > 0, "prime bytes are positive");
    assert_eq!(
        rows[1].prompt_prime_bytes,
        Some(prime0),
        "prime is identical every round"
    );
    let schema0 = rows[0].prompt_schema_bytes.expect("schema stamped");
    assert!(schema0 > 0, "tool-schema bytes are positive");
    let history0 = rows[0].prompt_history_bytes.expect("history stamped");
    let history1 = rows[1].prompt_history_bytes.expect("history stamped");
    assert!(
        history1 > history0,
        "history grows after the tool round ({history0} -> {history1})"
    );
    assert!(
        !rows[0].diet_rewrote_before_send,
        "no diet pass can rewrite before the first send"
    );

    // Per-lane cache aggregates (T5e hit-rate inputs).
    let stats = capture
        .finder_lane_loop_stats
        .iter()
        .find(|row| row.lane.contains("correctness"))
        .expect("correctness lane stats row");
    assert_eq!(stats.cache_read_tokens, 500, "200 + 300 reported read");
    assert_eq!(
        stats.input_leg_tokens, 2200,
        "(800+200) + (900+300) reported input legs"
    );
}

fn correctness_stamped_rows(
    capture: &caduceus::review::engine::capture::CaptureRecord,
) -> Vec<&TokenUsage> {
    let lane = capture
        .finder_lane_usage_responses
        .iter()
        .find(|row| row.lane.contains("correctness"))
        .expect("correctness lane usage row");
    lane.usage_responses
        .iter()
        .filter_map(|usage| usage.as_ref())
        .collect()
}

fn stamped_usage() -> Option<TokenUsage> {
    Some(TokenUsage {
        prompt_tokens: Some(1000),
        completion_tokens: Some(10),
        total_tokens: Some(1010),
        ..Default::default()
    })
}

/// Tier 1 of the forced-final pass keeps the tool-round
/// schema payload for prefix caching (same schema bytes as
/// tool rounds) and stamps `diet_rewrote_before_send=false`
/// (no diet pass precedes it), over the same prime prefix.
/// The duplicate-break shape routes through the forced-final
/// pass exactly as in `duplicate_tool_call_breaks_to_forced_final`.
#[tokio::test]
async fn t5e_forced_final_stamp_schema_zero_diet_false() {
    let root = tempdir("loop-t5e-forced-final");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let mut r1 = tool_response("c1", "read_file", r#"{"path":"src/main.rs"}"#);
    r1.usage = stamped_usage();
    let mut r2 = tool_response("c2", "read_file", r#"{"path":"src/main.rs"}"#);
    r2.usage = stamped_usage();
    let mut r3 = tool_response("c3", "read_file", r#"{"path":"src/main.rs"}"#);
    r3.usage = stamped_usage();
    let mut fin = json_response(FINDING_JSON);
    fin.usage = stamped_usage();
    let client = FakeClient::laned(
        vec![r1, r2, r3, fin],
        vec![],
        vec![],
        vec![verifier_confirmed()],
    );
    let (_result, capture) = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs(&h.cfg, LoopBudgets::default()),
    )
    .await
    .expect("duplicate break completes via the forced-final pass");

    let rows = correctness_stamped_rows(&capture);
    assert_eq!(rows.len(), 4, "three tool rounds + the forced-final row");
    for row in &rows[..3] {
        assert!(
            row.prompt_schema_bytes.expect("tool round schema stamped") > 0,
            "tool rounds stamp the tool-schema bytes"
        );
        assert!(
            !row.diet_rewrote_before_send,
            "small history: no diet rewrite precedes a tool round"
        );
    }
    let fin = rows[3];
    assert_eq!(
        fin.prompt_schema_bytes, rows[0].prompt_schema_bytes,
        "Tier 1 forced-final call keeps tool schema bytes"
    );
    assert!(
        fin.prompt_schema_bytes.expect("schema bytes") > 0,
        "Tier 1 forced-final sends non-zero tool schema bytes"
    );
    assert!(
        !fin.diet_rewrote_before_send,
        "no diet pass precedes the forced-final call"
    );
    assert_eq!(
        fin.tool_calls, 0,
        "forced-final response carries no tool calls"
    );
    assert_eq!(
        fin.prompt_prime_bytes, rows[0].prompt_prime_bytes,
        "forced-final row stamps the same prime prefix"
    );
    assert!(
        fin.prompt_history_bytes
            .expect("forced-final history stamped")
            > rows[2]
                .prompt_history_bytes
                .expect("tool round history stamped"),
        "the forced-final instruction rides in the history bytes"
    );
}

/// Shaping is append-only —
/// already-sent results are final form and never rewrite —
/// so no round stamps `diet_rewrote_before_send=true` for
/// retained history even after the retained window
/// overflows. (Pre-2a this pin expected the seventh send to
/// stamp true when the oldest retained result was rewritten
/// in place; the stamp now means a newly appended result was
/// shaped on its first pass, which the newest-kept retain
/// order does not produce in this shape.) Every main-round
/// row keeps the same prime prefix and a positive schema
/// stamp (matching Tier 1 forced-final; only Tier 2
/// fallback drops the tool schema to 0).
/// The six-reads-plus-re-read shape mirrors
/// `reread_after_append_only_shaping_counts_as_repeat`.
#[tokio::test]
async fn t5e_diet_stamp_stays_false_under_append_only_shaping() {
    let root = tempdir("loop-t5e-diet");
    let h = harness_with_big_files(&root).await;
    let prep = prep_for(&h).await;
    let read = |id: &str, path: &str| {
        let mut resp = tool_response(id, "read_file", &format!(r#"{{"path":"{path}"}}"#));
        resp.usage = stamped_usage();
        resp
    };
    let mut fin = json_response(FINDING_JSON);
    fin.usage = stamped_usage();
    let client = FakeClient::laned(
        vec![
            read("c1", "src/big0.txt"),
            read("c2", "src/big1.txt"),
            read("c3", "src/big2.txt"),
            read("c4", "src/big3.txt"),
            read("c5", "src/big4.txt"),
            read("c6", "src/big5.txt"),
            read("c7", "src/big0.txt"),
            fin,
        ],
        vec![],
        vec![],
        vec![verifier_confirmed()],
    );
    let (_result, capture) = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs(&h.cfg, LoopBudgets::default()),
    )
    .await
    .expect("diet-recovery lane completes cleanly");

    let rows = correctness_stamped_rows(&capture);
    assert_eq!(rows.len(), 8, "seven tool rounds + the findings round");
    assert!(
        !rows[0].diet_rewrote_before_send && !rows[1].diet_rewrote_before_send,
        "no diet rewrite can precede the first sends"
    );
    assert!(
        rows.iter().all(|row| !row.diet_rewrote_before_send),
        "append-only shaping: no send rewrites already-sent retained history"
    );
    let prime0 = rows[0].prompt_prime_bytes.expect("prime stamped");
    for row in &rows {
        assert_eq!(
            row.prompt_prime_bytes,
            Some(prime0),
            "prime prefix identical on every main-round row"
        );
        assert!(
            row.prompt_schema_bytes.expect("schema stamped") > 0,
            "main-round sends stamp the tool-schema bytes"
        );
    }
    let history5 = rows[5].prompt_history_bytes.expect("history stamped");
    let history6 = rows[6].prompt_history_bytes.expect("history stamped");
    assert!(
        history6 < history5 + 70_000,
        "diet round history grows by at most one tool-capped result \
         (stub replaces a full result): {history5} -> {history6}"
    );
}

/// Presentation: `run_engine` folds the
/// stage responses into the meta presentation figures —
/// exact face counted total, weighted charged (identity at
/// the reporting stage), summed cache-read legs — stamped
/// with the reporting stage. Verifier/synth fakes carry no
/// usage, so the fold is exactly the two finder responses.
#[tokio::test]
async fn legweight_presentation_fields_fold_from_run_engine() {
    let root = tempdir("loop-legweight-presentation");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let mut tool_resp = tool_response("c1", "read_file", r#"{"path":"src/main.rs"}"#);
    tool_resp.usage = Some(TokenUsage {
        prompt_tokens: Some(1000),
        completion_tokens: Some(10),
        total_tokens: Some(1010),
        input_uncached: Some(800),
        cache_read: Some(200),
        ..Default::default()
    });
    let mut final_resp = json_response(FINDING_JSON);
    final_resp.usage = Some(TokenUsage {
        prompt_tokens: Some(1200),
        completion_tokens: Some(20),
        total_tokens: Some(1220),
        input_uncached: Some(900),
        cache_read: Some(300),
        ..Default::default()
    });
    // Face weights short-circuit weighted_countable_tokens to
    // the exact countable_tokens counter (reporting identity).
    let expected_face =
        weighted_countable_tokens(tool_resp.usage.as_ref().expect("tool usage"), 1000, 1000)
            + weighted_countable_tokens(
                final_resp.usage.as_ref().expect("final usage"),
                1000,
                1000,
            );
    let client = FakeClient::laned(
        vec![tool_resp, final_resp],
        vec![],
        vec![],
        vec![verifier_confirmed()],
    );
    let (result, _capture) = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs(&h.cfg, LoopBudgets::default()),
    )
    .await
    .expect("engine run");

    let meta = &result.meta;
    assert_eq!(meta.leg_weight_stage, "reporting");
    assert_eq!(meta.counted_face_tokens, Some(expected_face));
    assert_eq!(
        meta.weighted_charged_tokens,
        Some(expected_face),
        "reporting identity: weighted charged equals face counted"
    );
    assert_eq!(meta.cached_read_tokens, 500, "200 + 300 reported read");
    assert_eq!(
        meta.cached_read_incomplete_n, 0,
        "both finder rows reported their cache-read leg"
    );
}

fn scripted824_client() -> SynthUsageClient {
    let mut tool_resp = tool_response("c1", "read_file", r#"{"path":"src/main.rs"}"#);
    tool_resp.usage = Some(full824_usage(1000, 0, 0, 100, 0));
    let mut final_resp = json_response(FINDING_JSON);
    final_resp.usage = Some(full824_usage(2000, 500, 0, 0, 0));
    let mut verifier_resp = verifier_confirmed();
    verifier_resp.usage = Some(full824_usage(4000, 1000, 0, 200, 0));
    SynthUsageClient {
        inner: FakeClient::laned(
            vec![tool_resp, final_resp],
            vec![],
            vec![],
            vec![verifier_resp],
        ),
        synth_usage: full824_usage(500, 0, 0, 50, 0),
    }
}

fn load824_cfg(
    label: &str,
    review_yaml: &str,
    seed: Option<&CachedPricing>,
    base_url: &str,
) -> Config {
    let dir = tempdir(label);
    let state_dir = dir.join("state");
    std::fs::create_dir_all(&state_dir).expect("state dir");
    if let Some(cache) = seed {
        store_pricing_cache(&state_dir, cache).expect("seed cache");
    }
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
        caduceus_llm_model: Some("fake-model".to_string()),
        caduceus_llm_model_verifier: Some("fake-verifier".to_string()),
        ..Default::default()
    };
    Config::load_from_captured(&path, &env).expect("load 824 config")
}

async fn empty_catalog824() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": []})))
        .mount(&server)
        .await;
    server
}

// The in-process leg: a config whose ONLY rate source is the
// gateway pricing cache (no hand-written `usd_rates`) must
// stamp judged USD + reporting leg-weight identity from the
// fetched cards. Zero spend: cache-file seed + scripted
// FakeClient; base_url points at a wiremock so the load-time
// startup fetch can never reach a real gateway.
#[tokio::test]
async fn fetched_only_rates_stamp_judged_usd_in_process() {
    let root = tempdir("loop-fetched824");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let gateway = empty_catalog824().await;
    let finder_card = usd824_card(300_000_000, 6_000_000, 1_200_000_000);
    let verifier_card = usd824_card(600_000_000, 12_000_000, 2_400_000_000);
    let cache = CachedPricing {
        schema_version: PRICING_CACHE_SCHEMA_VERSION,
        fetched_at_unix: chrono::Utc::now().timestamp(),
        models: std::collections::BTreeMap::from([
            ("fake-model".to_string(), finder_card.clone()),
            ("fake-verifier".to_string(), verifier_card.clone()),
        ]),
    };
    let cfg = load824_cfg(
        "usd824-fetched",
        "  usd_ceiling: 1.50\n",
        Some(&cache),
        &gateway.uri(),
    );
    // Precondition: fetched-only resolution, exact cards.
    let ar = cfg.review().expect("review block");
    for model in ["fake-model", "fake-verifier"] {
        assert!(
            matches!(
                ar.usd_rate_sources.get(model),
                Some(UsdRateSource::Fetched { .. })
            ),
            "{model} must resolve from the fetched cache"
        );
    }
    let rates = review_usd_rates(&cfg).expect("rates");
    assert_eq!(rates.get("fake-model"), Some(&finder_card));
    assert_eq!(rates.get("fake-verifier"), Some(&verifier_card));

    let client = scripted824_client();
    let (result, _capture) = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs(&cfg, LoopBudgets::default()),
    )
    .await
    .expect("engine run");

    let meta = &result.meta;
    // Hand-computed at face legs: tool 1000×3e8 + 100×1.2e9 =
    // 4.2e11 nano → 420 µUSD; final 2000×3e8 + 500×6e6 =
    // 6.03e11 nano → 603 µUSD.
    assert_eq!(
        meta.finder_usd_micro,
        Some(1023),
        "fetched finder card judged USD stamps end-to-end"
    );
    // Verifier card: 4000×6e8 + 1000×1.2e7 + 200×2.4e9 =
    // 2.892e12 nano → 2892 µUSD.
    assert_eq!(meta.verifier_usd_micro, Some(2892));
    // Synth judged at the finder card: 500×3e8 + 50×1.2e9 =
    // 2.1e11 nano → 210 µUSD.
    assert_eq!(meta.synth_usd_micro, Some(210));
    assert_eq!(meta.leg_weight_stage, "reporting");
    // Face counted across all stages: finder 3600 + verifier
    // 5200 + synth 550.
    assert_eq!(meta.counted_face_tokens, Some(9350));
    assert_eq!(
        meta.weighted_charged_tokens,
        Some(9350),
        "reporting identity: weighted charged equals face counted"
    );
    assert_eq!(
        meta.cached_read_tokens, 1500,
        "cache-read legs summed across stages: final finder 500 + verifier 1000"
    );

    // Negative control: no cache, ceiling unset → fail-open
    // load with no rates anywhere; the identical script stamps
    // no USD, proving the stamps above came from fetched cards.
    let bare_cfg = load824_cfg(
        "usd824-bare",
        "  draft_pull_requests: false\n",
        None,
        &gateway.uri(),
    );
    assert!(
        review_usd_rates(&bare_cfg).is_none_or(|m| m.is_empty()),
        "control config carries no rate cards"
    );
    let client = scripted824_client();
    let (result, _capture) = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs(&bare_cfg, LoopBudgets::default()),
    )
    .await
    .expect("engine run without rates");
    let meta = &result.meta;
    assert_eq!(meta.finder_usd_micro, None);
    assert_eq!(meta.verifier_usd_micro, None);
    assert_eq!(meta.synth_usd_micro, None);
}

fn echo_usage() -> Option<TokenUsage> {
    Some(TokenUsage {
        prompt_tokens: Some(20),
        completion_tokens: Some(5),
        total_tokens: Some(25),
        ..Default::default()
    })
}

fn echo_tool_response(calls: &[&str], http_attempts: u32, retry_sleep_ms: u64) -> ChatResponse {
    echo_read_response(
        &calls
            .iter()
            .map(|id| (*id, "src/main.rs"))
            .collect::<Vec<_>>(),
        http_attempts,
        retry_sleep_ms,
    )
}

fn echo_read_response(
    calls: &[(&str, &str)],
    http_attempts: u32,
    retry_sleep_ms: u64,
) -> ChatResponse {
    ChatResponse {
        content: None,
        tool_calls: calls
            .iter()
            .map(|(id, path)| ToolCall {
                id: id.to_string(),
                name: "read_file".to_string(),
                arguments: format!("{{\"path\":\"{path}\"}}"),
            })
            .collect(),
        usage: echo_usage(),
        model: "fake-model".to_string(),
        finish_reason: Some("tool_calls".to_string()),
        raw_message: None,
        http_attempts,
        retry_sleep_ms,
    }
}

fn lane_stats<'a>(
    capture: &'a caduceus::review::engine::capture::CaptureRecord,
    needle: &str,
) -> &'a CaptureLaneLoopStats {
    capture
        .finder_lane_loop_stats
        .iter()
        .find(|row| row.lane.contains(needle))
        .unwrap_or_else(|| panic!("lane row containing {needle:?}"))
}

/// E4: reconcile — per-lane aggregates never exceed the lane
/// wall (here bounded by the whole engine wall measured
/// in-test); stage walls are `None` when never entered.
#[tokio::test]
async fn e4_lane_aggregates_reconcile_within_engine_wall() {
    let root = tempdir("echo-e4-reconcile");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client =
        FakeClient::laned_with_delay(vec![], vec![], vec![], vec![], Duration::from_millis(25));
    let wall_start = Instant::now();
    let (_result, capture) = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs(&h.cfg, LoopBudgets::default()),
    )
    .await
    .expect("engine run");
    let wall_ms = u64::try_from(wall_start.elapsed().as_millis()).unwrap_or(u64::MAX);
    assert_eq!(
        capture.finder_lane_loop_stats.len(),
        3,
        "all lanes launched"
    );
    for row in &capture.finder_lane_loop_stats {
        let tool = row.tool_exec_ms.expect("launched lane echoes tool ms");
        let send = row.model_send_ms.expect("launched lane echoes send ms");
        assert_eq!(tool, 0, "no tool calls scripted: {}", row.lane);
        assert!(send >= 25, "delayed send timed: {} send={send}", row.lane);
        assert!(
            tool.saturating_add(send) <= wall_ms,
            "lane {} parts {tool}+{send} exceed engine wall {wall_ms}",
            row.lane
        );
        assert!(
            row.batch_saving_ms.is_some(),
            "presence baseline: {}",
            row.lane
        );
    }
    assert_eq!(
        capture.verifier_ms, None,
        "empty verifiable set: no stage wall"
    );
    assert_eq!(
        capture.synth_ms, None,
        "empty findings: synth never launched"
    );
    assert_eq!(capture.prep_ms, None, "helper inputs carry no prep timings");
}

/// E6: fake parity — a fake `ChatClient` setting the carrier
/// transport fields lands them on the finder `TokenUsage`
/// rows, in ordinary rounds and in the forced-final pass.
#[tokio::test]
async fn e6_fake_carrier_stamps_land_on_usage_rows() {
    let root = tempdir("echo-e6-parity");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let mut round_two = json_response("{\"findings\":[]}");
    round_two.usage = echo_usage();
    round_two.http_attempts = 1;
    let client = FakeClient::laned(
        vec![echo_tool_response(&["c1"], 3, 12), round_two],
        vec![],
        vec![],
        vec![],
    );
    let (_result, capture) = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs(&h.cfg, LoopBudgets::default()),
    )
    .await
    .expect("engine run");
    let lane = capture
        .finder_lane_usage_responses
        .iter()
        .find(|row| row.lane.contains("correctness"))
        .expect("correctness lane usage");
    let first = lane.usage_responses[0].as_ref().expect("round 1 usage");
    assert_eq!(first.http_attempts, 3);
    assert_eq!(first.retry_sleep_ms, 12);
    let second = lane.usage_responses[1].as_ref().expect("round 2 usage");
    assert_eq!(second.http_attempts, 1);
    assert_eq!(second.retry_sleep_ms, 0);

    // Forced-final pass: max_calls = 0 breaks before any execute,
    // then the final send stamps from its own carrier fields.
    let budgets = LoopBudgets {
        max_calls: 0,
        ..Default::default()
    };
    let mut final_response = json_response("{\"findings\":[]}");
    final_response.usage = echo_usage();
    final_response.http_attempts = 2;
    final_response.retry_sleep_ms = 5;
    let client = FakeClient::laned(
        vec![echo_tool_response(&["c1"], 3, 12), final_response],
        vec![],
        vec![],
        vec![],
    );
    let (_result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("engine run with forced final");
    let lane = capture
        .finder_lane_usage_responses
        .iter()
        .find(|row| row.lane.contains("correctness"))
        .expect("correctness lane usage");
    let final_row = lane.usage_responses.last().expect("final usage row");
    let final_row = final_row.as_ref().expect("final usage present");
    assert_eq!(final_row.http_attempts, 2, "forced-final carrier stamped");
    assert_eq!(final_row.retry_sleep_ms, 5);
    // E18 (idx-0 half): breaking before the first execute folds
    // nothing — no tool round counted, echoed-zero aggregates.
    let stats = lane_stats(&capture, "correctness");
    assert_eq!(stats.tool_rounds, 0);
    assert_eq!(stats.batch_saving_ms, Some(0));
    assert_eq!(stats.tool_exec_ms, Some(0));
    assert_eq!(stats.stubbed_calls, 1);
}

/// E7 + E19 (single-shot half): single-shot lanes stamp the
/// presence baseline — timed `model_send_ms` summed over both
/// repair attempts, `Some(0)` tool aggregates, `tool_rounds` 0.
#[tokio::test]
async fn e7_single_shot_lane_presence_baseline() {
    let root = tempdir("echo-e7-single");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let dropped = json_response("{\"findings\":[{\"title\":\"x\"}]}");
    let client = FakeClient::laned_steps(
        vec![
            FakeStep::SleepOk(30, dropped),
            FakeStep::Ok(json_response("{\"findings\":[]}")),
        ],
        vec![],
        vec![],
        vec![],
    );
    let single_inputs = EngineInputs {
        voice_cfg: &h.cfg,
        secret: None,
        instruction: None,
        model: "fake-model".to_string(),
        verifier_model: "fake-verifier".to_string(),
        cancel: None,
        use_tools: false,
        budgets: LoopBudgets::default(),
        coverage_nudge_prototype: false,
        started_at: None,
        finished_at: None,
        prep_timings: None,
    };
    let (_result, capture) = run_engine(&client, &prep, &h.tools, &single_inputs)
        .await
        .expect("engine run");
    let stats = lane_stats(&capture, "correctness");
    let send_ms = stats.model_send_ms.expect("single-shot send echoed");
    assert!(
        send_ms >= 30,
        "30ms scripted send lands in model_send_ms: {send_ms}"
    );
    assert_eq!(stats.tool_exec_ms, Some(0));
    assert_eq!(stats.batch_saving_ms, Some(0));
    assert_eq!(stats.tool_rounds, 0);
    // Wire half: zero aggregates serialise explicitly (`Some(0)`
    // is present), `tool_rounds: 0` stays absent at default.
    let text = serde_json::to_string(&capture).expect("serialise capture");
    assert!(text.contains("\"tool_exec_ms\":0"), "{text}");
    assert!(!text.contains("\"tool_rounds\""), "{text}");
}

/// E9: blind `None` responses carry no transport stamp and
/// leave row counts untouched; entered stages still wall-time.
#[tokio::test]
async fn e9_blind_none_responses_carry_no_stamp() {
    let root = tempdir("echo-e9-blind");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![json_response(FINDING_JSON)],
        vec![],
        vec![],
        vec![verifier_confirmed()],
    );
    let (_result, capture) = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs(&h.cfg, LoopBudgets::default()),
    )
    .await
    .expect("engine run");
    assert!(
        !capture.verifier_usage_responses.is_empty(),
        "verifier rows exist for the confirmed finding"
    );
    assert!(
        capture.verifier_usage_responses.iter().all(Option::is_none),
        "blind verifier responses stay None"
    );
    assert!(capture.verifier_ms.is_some(), "verifier stage entered");
    assert!(capture.synth_ms.is_some(), "synth stage launched");
    let text = serde_json::to_string(&capture).expect("serialise capture");
    assert!(!text.contains("http_attempts"), "no stamp anywhere: {text}");
    assert!(
        !text.contains("retry_sleep_ms"),
        "no stamp anywhere: {text}"
    );
}

/// E16 + E19 (loop half): two tool-bearing rounds fold exact
/// per-round semantics — `tool_rounds` counts both rounds,
/// batch saving is the Σ−max counterfactual over real
/// executed durations (multi-call round saves, one-call round
/// saves exactly 0), and every reconcile inequality holds.
/// (Exact-ms equality needs a production tool-delay seam that
/// does not exist; the formula is pinned structurally here
/// and exactly-zero for batch-1 shapes in E17/E18.)
#[tokio::test]
async fn e16_tool_rounds_and_batch_saving_fold() {
    let root = tempdir("echo-e16-fold");
    // Big-file reads (1200 lines each) keep every executed call
    // above the 1ms truncation grain, so the Σ−max saving over
    // the 3-call round is measurably positive.
    let h = harness_with_big_files(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            echo_read_response(
                &[
                    ("a", "src/big0.txt"),
                    ("b", "src/big1.txt"),
                    ("c", "src/big2.txt"),
                ],
                1,
                0,
            ),
            echo_read_response(&[("d", "src/big3.txt")], 1, 0),
            json_response("{\"findings\":[]}"),
        ],
        vec![],
        vec![],
        vec![],
    );
    let (_result, capture) = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs(&h.cfg, LoopBudgets::default()),
    )
    .await
    .expect("engine run");
    let stats = lane_stats(&capture, "correctness");
    assert_eq!(stats.tool_rounds, 2, "both rounds executed tools");
    assert_eq!(
        stats.max_batch_width, 3,
        "widest reply was the 3-call round"
    );
    assert_eq!(stats.rounds_run, 3, "two tool rounds + final findings send");
    let saving = stats.batch_saving_ms.expect("saving echoed");
    let exec = stats.tool_exec_ms.expect("tool exec echoed");
    assert!(stats.model_send_ms.is_some());
    assert!(
        saving > 0,
        "3-call round saves (Σ−max of real reads): {saving}"
    );
    assert!(saving <= exec, "E19: saving {saving} <= tool_exec {exec}");
    assert!(stats.tool_rounds <= stats.rounds_run, "E19");
    assert!(stats.tool_rounds <= stats.executed_calls, "E19");
    assert_eq!(stats.executed_calls, 4);
}

/// E18 (mid-round halves): a Calls break mid-round folds only
/// the executed subset; a ToolBytes break after one executed
/// call folds a batch-1 round (saving exactly `Some(0)`).
#[tokio::test]
async fn e18_partial_round_folds_executed_subset() {
    let root = tempdir("echo-e18-partial");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;

    let budgets = LoopBudgets {
        max_calls: 2,
        ..Default::default()
    };
    let client = FakeClient::laned(
        vec![
            echo_tool_response(&["a", "b", "c"], 1, 0),
            json_response("{\"findings\":[]}"),
        ],
        vec![],
        vec![],
        vec![],
    );
    let (_result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("engine run (calls break)");
    let stats = lane_stats(&capture, "correctness");
    assert_eq!(stats.tool_rounds, 1, "executed subset counts as one round");
    assert_eq!(stats.executed_calls, 2);
    assert_eq!(stats.stubbed_calls, 1, "third call stubbed by the break");
    let saving = stats.batch_saving_ms.expect("saving echoed");
    let exec = stats.tool_exec_ms.expect("tool exec echoed");
    assert!(saving <= exec, "subset fold reconciles: {saving} <= {exec}");

    let budgets = LoopBudgets {
        max_tool_bytes: 10,
        ..Default::default()
    };
    let client = FakeClient::laned(
        vec![
            echo_tool_response(&["a", "b", "c"], 1, 0),
            json_response("{\"findings\":[]}"),
        ],
        vec![],
        vec![],
        vec![],
    );
    let (_result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("engine run (tool-bytes break)");
    let stats = lane_stats(&capture, "correctness");
    assert_eq!(stats.tool_rounds, 1, "one executed call = one tool round");
    assert_eq!(
        stats.batch_saving_ms,
        Some(0),
        "batch-1 subset saves exactly zero"
    );
    assert_eq!(stats.executed_calls, 1);
}

/// E22 (J-7d): engine captures stamp both hashes at
/// prime-build — template at run level, message per lane
/// (tool-loop and single-shot lanes alike) — recomputed
/// exactly from the assembled system bytes, with the
/// operator instruction excluded: an instructed prime
/// hashes to the same stamps as an uninstructed one, and
/// never to the hash of the instructed system text.
#[tokio::test]
async fn e22_hash_stamps_at_prime_build_operator_excluded() {
    use caduceus::review::engine::finder::{
        build_messages, system_message_sha256, system_template_sha256,
    };
    use caduceus::review::engine::lanes::{CORRECTNESS_LANE, SECURITY_LANE};
    use sha2::{Digest, Sha256};

    fn sha256_hex(text: &str) -> String {
        hex::encode(Sha256::digest(text.as_bytes()))
    }
    fn system_of(prompt: &caduceus::review::engine::finder::FinderPrompt) -> &str {
        prompt.messages[0]
            .content
            .as_deref()
            .expect("prime system message carries content")
    }

    let root = tempdir("echo-e22-stamps");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;

    // Recomputation baseline: with no operator instruction
    // the assembled system is exactly core‖focus‖schema, so
    // its sha256 is the per-lane stamp. With an instruction
    // the assembled system changes (and hashes differently)
    // while the stamp helper does not move.
    let plain = build_messages(&prep, None, None, &CORRECTNESS_LANE);
    assert_eq!(
        sha256_hex(system_of(&plain)),
        system_message_sha256(&CORRECTNESS_LANE),
        "message stamp is sha256 over the assembled system bytes"
    );
    let instructed_prime = build_messages(
        &prep,
        None,
        Some("operator secret instruction"),
        &CORRECTNESS_LANE,
    );
    assert_ne!(
        system_of(&instructed_prime),
        system_of(&plain),
        "the operator instruction really is spliced into the prime"
    );
    assert_ne!(
        sha256_hex(system_of(&instructed_prime)),
        system_message_sha256(&CORRECTNESS_LANE),
        "stamp never hashes the instructed system text"
    );

    // Instructed tool-loop run: both stamps populated.
    let mut instructed = inputs(&h.cfg, LoopBudgets::default());
    instructed.instruction = Some("operator secret instruction".to_string());
    let client = FakeClient::laned(
        vec![json_response("{\"findings\":[]}")],
        vec![],
        vec![],
        vec![],
    );
    let (_result, instructed_capture) = run_engine(&client, &prep, &h.tools, &instructed)
        .await
        .expect("instructed engine run");
    assert_eq!(
        instructed_capture.system_template_sha256,
        system_template_sha256()
    );
    assert_eq!(
        lane_stats(&instructed_capture, "correctness").system_message_sha256,
        system_message_sha256(&CORRECTNESS_LANE)
    );
    assert_eq!(
        lane_stats(&instructed_capture, "security").system_message_sha256,
        system_message_sha256(&SECURITY_LANE),
        "each lane stamps its own message hash"
    );
    assert_ne!(
        instructed_capture.system_template_sha256,
        lane_stats(&instructed_capture, "correctness").system_message_sha256,
        "template and message stamps are distinct hashes"
    );

    // Uninstructed run: byte-identical stamps (the operator
    // instruction is excluded from both hashes by rule).
    let client = FakeClient::laned(
        vec![json_response("{\"findings\":[]}")],
        vec![],
        vec![],
        vec![],
    );
    let (_result, plain_capture) = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs(&h.cfg, LoopBudgets::default()),
    )
    .await
    .expect("plain engine run");
    assert_eq!(
        plain_capture.system_template_sha256, instructed_capture.system_template_sha256,
        "template stamp is instruction-invariant"
    );
    assert_eq!(
        lane_stats(&plain_capture, "correctness").system_message_sha256,
        lane_stats(&instructed_capture, "correctness").system_message_sha256,
        "message stamp is instruction-invariant"
    );

    // Single-shot lanes stamp the message hash too.
    let mut single = inputs(&h.cfg, LoopBudgets::default());
    single.use_tools = false;
    single.instruction = Some("operator secret instruction".to_string());
    let client = FakeClient::laned(
        vec![json_response("{\"findings\":[]}")],
        vec![],
        vec![],
        vec![],
    );
    let (_result, single_capture) = run_engine(&client, &prep, &h.tools, &single)
        .await
        .expect("single-shot engine run");
    assert_eq!(
        lane_stats(&single_capture, "correctness").system_message_sha256,
        system_message_sha256(&CORRECTNESS_LANE),
        "single-shot lanes stamp at their prime-build too"
    );
    assert_eq!(
        single_capture.system_template_sha256,
        system_template_sha256()
    );
}

#[tokio::test]
async fn multi_round_usage_sums_into_pooled_denominators() {
    // Usage pools across every loop round: per-field sums skip
    // absent fields, per-field denominators count only
    // responses carrying the field, and calls_total counts
    // every pooled response (finder lanes + verifier + synth).
    // Middle round carries completion only (partial).
    let root = tempdir("loop-usage-summation");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let usage = |prompt: Option<u64>, completion: Option<u64>, total: Option<u64>| {
        Some(TokenUsage {
            prompt_tokens: prompt,
            completion_tokens: completion,
            total_tokens: total,
            ..TokenUsage::default()
        })
    };
    let mut r1 = tool_response("c1", "read_file", r#"{"path":"src/main.rs"}"#);
    r1.usage = usage(Some(100), Some(10), Some(110));
    let mut r2 = tool_response("c2", "search", r#"{"pattern":"println"}"#);
    r2.usage = usage(None, Some(20), None);
    let mut r3 = json_response(FINDING_JSON);
    r3.usage = usage(Some(300), Some(30), Some(330));
    let client = FakeClient::laned(vec![r1, r2, r3], vec![], vec![], vec![verifier_confirmed()]);
    let (result, capture) = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs(&h.cfg, LoopBudgets::default()),
    )
    .await
    .expect("engine run");
    let review = result.review.expect("review");
    assert_eq!(review.findings.len(), 1, "findings: {:?}", review.findings);

    // Lane level: all three loop rounds recorded, partial middle.
    let lane = capture
        .finder_lane_usage_responses
        .iter()
        .find(|row| row.lane.contains("correctness"))
        .expect("correctness lane usage row");
    assert_eq!(lane.usage_responses.len(), 3, "two tool rounds + findings");
    let prompts: Vec<Option<u64>> = lane
        .usage_responses
        .iter()
        .map(|u| u.as_ref().and_then(|u| u.prompt_tokens))
        .collect();
    assert_eq!(prompts, vec![Some(100), None, Some(300)]);

    // Pooled denominators: consistency with the capture vecs,
    // exact per-field counts from the scripted rounds (every
    // other stage's scripted response carries no usage).
    let expected_calls = (capture.finder_usage_responses.len()
        + capture.verifier_usage_responses.len()
        + capture.synth_usage_responses.len()) as u32;
    assert_eq!(result.meta.usage_calls_total, expected_calls);
    assert_eq!(
        result.meta.usage_prompt_n, 2,
        "only rounds 1 and 3 carry prompt"
    );
    assert_eq!(
        result.meta.usage_completion_n, 3,
        "all three loop rounds carry completion"
    );
    assert_eq!(
        result.meta.usage_total_n, 2,
        "only rounds 1 and 3 carry total"
    );

    // Per-field sums skip the absent middle-round fields.
    let usage = result.meta.usage.expect("usage present");
    assert_eq!(usage.prompt_tokens, Some(400));
    assert_eq!(usage.completion_tokens, Some(60));
    assert_eq!(usage.total_tokens, Some(440));
}
