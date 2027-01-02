use super::*;

#[tokio::test]
async fn call_budget_exhaustion_degrades_with_incomplete_summary() {
    let root = tempdir("loop-calls");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let mut two_calls = tool_response("c1", "read_file", r#"{"path":"src/main.rs"}"#);
    two_calls.tool_calls.push(ToolCall {
        id: "c2".to_string(),
        name: "read_file".to_string(),
        arguments: r#"{"path":"src/main.rs"}"#.to_string(),
    });
    let client = FakeClient::laned(
        vec![two_calls, json_response(FINDING_JSON)],
        vec![],
        vec![],
        vec![verifier_confirmed()],
    );
    let budgets = LoopBudgets {
        max_calls: 1,
        ..LoopBudgets::default()
    };

    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("exhaustion degrades, never hangs");
    let review = result.review.expect("review");
    assert!(
        review.summary.contains("Incomplete review"),
        "summary: {}",
        review.summary
    );
    assert_eq!(result.meta.tool_calls, 1, "second call never executed");
    assert_eq!(review.findings.len(), 1, "final-pass finding kept");
    // Spec M3: the unexecuted c2 is answered with a synthetic
    // budget-error tool message before the forced-final call,
    // so strict providers never see dangling tool_calls.
    let requests = client.requests.lock().expect("lock");
    let final_req = requests
        .iter()
        .find(|r| r.tool_choice.as_deref() == Some("none"))
        .expect("final request");
    assert!(
        !final_req.tools.is_empty(),
        "Tier 1 forced-final keeps tools for prefix caching"
    );
    assert_eq!(final_req.tool_choice.as_deref(), Some("none"));
    assert_eq!(
        final_req.reasoning_effort,
        Some(caduceus::llm::types::ReasoningEffort::Low),
        "Tier 1 forced-final keeps reasoning_effort low"
    );
    assert!(
        final_req.response_format.is_none(),
        "Tier 1 forced-final omits response_format to match tool rounds"
    );
    let answers: Vec<(&str, &str)> = final_req
        .messages
        .iter()
        .filter_map(|m| Some((m.tool_call_id.as_deref()?, m.content.as_deref()?)))
        .collect();
    assert!(
        answers
            .iter()
            .any(|(id, c)| *id == "c2" && c.contains("budget exhausted")),
        "stranded call answered synthetically: {answers:?}"
    );
}

#[tokio::test]
async fn round_budget_exhaustion_still_emits_final_findings() {
    let root = tempdir("loop-rounds");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response("c1", "search", r#"{"pattern":"println"}"#),
            json_response(FINDING_JSON),
        ],
        vec![],
        vec![],
        vec![verifier_confirmed()],
    );
    let budgets = LoopBudgets {
        max_rounds: 1,
        ..LoopBudgets::default()
    };

    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("degraded completion");
    let review = result.review.expect("review");
    assert!(
        review.summary.contains("Incomplete review"),
        "summary: {}",
        review.summary
    );
    assert_eq!(review.findings.len(), 1);
}

#[tokio::test]
async fn token_scaffold_nudge_completes_cleanly_and_keeps_tools_open() {
    // Supersedes the rounds-left nudge: the
    // scaffold nudge keys off token spend and carries the
    // lane inventory. Control cell: the inventory text must
    // not induce premature emit — the search issued after the
    // 50% nudge still executes, and the lane completes clean
    // with its finding, never reaching the forced final.
    let root = tempdir("loop-nudge");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response_with_usage("c1", "read_file", r#"{"path":"src/main.rs"}"#, 260_000),
            tool_response_with_usage("c2", "search", r#"{"pattern":"println"}"#, 200_000),
            json_response(FINDING_JSON),
        ],
        vec![],
        vec![],
        vec![verifier_confirmed()],
    );
    let budgets = LoopBudgets {
        max_rounds: 40,
        max_tokens: 500_000,
        max_prompt_tokens: 0,
        ..LoopBudgets::default()
    };
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("nudged completion succeeds");
    let review = result.review.expect("review");
    assert!(
        !review.summary.contains("Incomplete review"),
        "nudged completion must not be degraded"
    );
    assert_eq!(review.findings.len(), 1, "finding survives the nudge path");
    assert_eq!(
        result.meta.tool_calls, 2,
        "tool call issued after the 50% scaffold nudge must still execute"
    );
    let lane_requests = correctness_lane_requests(&client);
    assert!(
        lane_requests.iter().any(|r| r.messages.iter().any(|m| {
            m.content.as_deref().is_some_and(|c| {
                c.contains("Evidence gathered so far")
                    && c.contains("files read: src/main.rs")
                    && c.contains("half of your token budget")
            })
        })),
        "50% scaffold nudge must carry the lane inventory"
    );
    assert!(
        lane_requests.iter().any(|r| r.messages.iter().any(|m| {
            m.content
                .as_deref()
                .is_some_and(|c| c.contains("80% of your token budget"))
        })),
        "80% scaffold nudge must fire"
    );
    let all_requests = client.requests.lock().expect("lock");
    assert!(
        !all_requests.iter().any(|r| {
            r.tool_choice.as_deref() == Some("none") && client.route(r).finder_index() == Some(0)
        }),
        "correctness lane must complete without a forced-final request"
    );
}

#[tokio::test]
async fn token_bound_evidence_growing_lane_survives_to_token_ceiling() {
    // A long lane that keeps growing evidence
    // (distinct searches with hits) is bounded by tokens, not
    // by the round backstop or the detector — it degrades via
    // the token ceiling to the forced-final pass with
    // findings intact, and the token-keyed scaffold nudge is
    // delivered on the way.
    let root = tempdir("loop-token-long-lane");
    let h = harness_with_big_files(&root).await;
    let prep = prep_for(&h).await;
    // Exactly ten searches: the eleventh queued response is
    // consumed by the forced-final call after the ceiling
    // breaks the loop at the next launch.
    let mut queue: Vec<ChatResponse> = (0..10)
        .map(|i| {
            tool_response_with_usage(
                &format!("c{i}"),
                "search",
                &format!("{{\"pattern\":\"line {i} of big file 0\"}}"),
                100,
            )
        })
        .collect();
    queue.push(json_response(FINDING_JSON));
    let client = FakeClient::laned(queue, vec![], vec![], vec![verifier_confirmed()]);
    let budgets = LoopBudgets {
        max_rounds: 40,
        max_tokens: 1000,
        ..LoopBudgets::default()
    };
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("token-bound lane completes via the final pass");
    let review = result.review.expect("review");
    assert!(
        review.summary.contains("token budget exhausted"),
        "token ceiling must be the binding budget: {}",
        review.summary
    );
    assert!(
        !review.summary.contains("round budget exhausted"),
        "rounds backstop must not cut an evidence-growing lane: {}",
        review.summary
    );
    assert_eq!(review.findings.len(), 1, "findings survive the ceiling");
    assert_eq!(
        result.meta.tool_calls, 10,
        "lane runs until tokens bind (10 x 100), not to the round backstop"
    );
    let lane_requests = correctness_lane_requests(&client);
    assert!(
        lane_requests.iter().any(|r| r.messages.iter().any(|m| {
            m.content.as_deref().is_some_and(|c| {
                c.contains("Evidence gathered so far") && c.contains("80% of your token budget")
            })
        })),
        "scaffold nudge must be delivered on a token-bound lane"
    );
}

#[test]
fn bucket_budgets_by_files_and_churn() {
    // Bucket derivation (supersedes file-count tiers):
    // edges F<=5/C<=250, F<=15/C<=1500, F<=60/C<=6000, else
    // B3; a review takes the smallest bucket whose both
    // bounds hold. Rounds 40/56/72/96 and token walls
    // 1.3M/1.8M/2.6M/3.4M land together (rounds x rate +
    // final-pass allowance: measured p95 31.1k tok/round
    // for B0/B1, 35k planning rate for B2/B3 pending
    // large-PR captures; v4 captures 27 runs/81 lanes,
    // KM t95=30 — derivation report 2026-12-18). Edges
    // are percentile-anchored, NOT calibratable from
    // dogfood captures (no F/C logged there); admission
    // F/C logging settles them.
    let b0 = LoopBudgets::tiered(5, 250);
    assert_eq!(
        (
            b0.max_rounds,
            b0.max_calls,
            b0.max_tool_bytes,
            b0.max_tokens
        ),
        (40, 160, 2 * 1024 * 1024, 2_200_000)
    );
    // Diet retention keys and cumulative verbatim byte bounds scale
    // with the bucket (B0=5/128 KiB, B1=8/192 KiB, B2=10/256 KiB,
    // B3=12/256 KiB).
    assert_eq!(b0.diet_retain_keys, 5);
    assert_eq!(b0.diet_retain_bytes, 128 * 1024);
    assert_eq!(LoopBudgets::tiered(0, 0).max_rounds, 40);
    assert_eq!(LoopBudgets::default().diet_retain_keys, 5);
    assert_eq!(LoopBudgets::default().diet_retain_bytes, 128 * 1024);
    // Either bound exceeded promotes to the next bucket.
    assert_eq!(LoopBudgets::tiered(6, 250).max_rounds, 56);
    assert_eq!(LoopBudgets::tiered(5, 251).max_rounds, 56);
    assert_eq!(LoopBudgets::tiered(6, 250).diet_retain_keys, 8);
    assert_eq!(LoopBudgets::tiered(5, 251).diet_retain_keys, 8);
    assert_eq!(LoopBudgets::tiered(6, 250).diet_retain_bytes, 192 * 1024);
    assert_eq!(LoopBudgets::tiered(5, 251).diet_retain_bytes, 192 * 1024);
    let b1 = LoopBudgets::tiered(15, 1500);
    assert_eq!(
        (
            b1.max_rounds,
            b1.max_calls,
            b1.max_tool_bytes,
            b1.max_tokens
        ),
        (56, 224, 3 * 1024 * 1024, 3_100_000)
    );
    assert_eq!(b1.diet_retain_keys, 8);
    assert_eq!(b1.diet_retain_bytes, 192 * 1024);
    assert_eq!(LoopBudgets::tiered(16, 1500).max_rounds, 72);
    assert_eq!(LoopBudgets::tiered(15, 1501).max_rounds, 72);
    assert_eq!(LoopBudgets::tiered(16, 1500).diet_retain_keys, 10);
    assert_eq!(LoopBudgets::tiered(15, 1501).diet_retain_keys, 10);
    assert_eq!(LoopBudgets::tiered(16, 1500).diet_retain_bytes, 256 * 1024);
    assert_eq!(LoopBudgets::tiered(15, 1501).diet_retain_bytes, 256 * 1024);
    let b2 = LoopBudgets::tiered(60, 6000);
    assert_eq!(
        (
            b2.max_rounds,
            b2.max_calls,
            b2.max_tool_bytes,
            b2.max_tokens
        ),
        (72, 288, 4 * 1024 * 1024, 4_000_000)
    );
    assert_eq!(b2.diet_retain_keys, 10);
    assert_eq!(b2.diet_retain_bytes, 256 * 1024);
    assert_eq!(LoopBudgets::tiered(61, 6000).max_rounds, 96);
    assert_eq!(LoopBudgets::tiered(60, 6001).max_rounds, 96);
    assert_eq!(LoopBudgets::tiered(61, 6000).diet_retain_keys, 12);
    assert_eq!(LoopBudgets::tiered(60, 6001).diet_retain_keys, 12);
    assert_eq!(LoopBudgets::tiered(61, 6000).diet_retain_bytes, 256 * 1024);
    assert_eq!(LoopBudgets::tiered(60, 6001).diet_retain_bytes, 256 * 1024);
    let b3 = LoopBudgets::tiered(500, 50_000);
    assert_eq!(
        (
            b3.max_rounds,
            b3.max_calls,
            b3.max_tool_bytes,
            b3.max_tokens
        ),
        (96, 384, 4 * 1024 * 1024, 5_300_000)
    );
    assert_eq!(b3.diet_retain_keys, 12);
    assert_eq!(b3.diet_retain_bytes, 256 * 1024);
}

#[test]
fn bucketed_recommended_matches_tiered() {
    // tiered() delegates to bucketed(Recommended): identical
    // walls at every bucket edge (behaviour-neutral S1+S2).
    for (files, churn) in [(0, 0), (5, 250), (15, 1500), (60, 6000), (500, 50_000)] {
        let t = LoopBudgets::tiered(files, churn);
        let b = LoopBudgets::bucketed(
            files,
            churn,
            BudgetPreset::Recommended,
            &ExpertLimits::default(),
        );
        assert_eq!(
            (b.max_rounds, b.max_calls, b.max_tool_bytes, b.max_tokens),
            (t.max_rounds, t.max_calls, t.max_tool_bytes, t.max_tokens),
            "{files}/{churn}"
        );
    }
}

#[test]
fn bucketed_frugal_scales_geometry_preserving() {
    // Frugal geometry: rounds ×0.6 floored at measured pooled t90
    // (30); tokens/calls scale by the same effective ratio;
    // tool bytes unchanged.
    let cases = [
        ((5, 250), (30, 120, 2 * 1024 * 1024, 1_650_000)),
        ((15, 1500), (33, 134, 3 * 1024 * 1024, 1_860_000)),
        ((60, 6000), (43, 172, 4 * 1024 * 1024, 2_400_000)),
        ((500, 50_000), (57, 230, 4 * 1024 * 1024, 3_180_000)),
    ];
    for ((files, churn), want) in cases {
        let b = LoopBudgets::bucketed(files, churn, BudgetPreset::Frugal, &ExpertLimits::default());
        assert_eq!(
            (b.max_rounds, b.max_calls, b.max_tool_bytes, b.max_tokens),
            want,
            "{files}/{churn}"
        );
    }
}

#[test]
fn bucketed_frugal_token_wall_binds_after_rounds_at_p95_rate() {
    // Geometry invariant behind the frugal revision: at the
    // measured p95 burn rate (54,472 tok/round, v8 refresh
    // behind the re-rate) the frugal token wall must
    // not bind before the rounds wall in any bucket
    // (the rejected ×0.5-tokens shape violated this at B0).
    for (files, churn) in [(5, 250), (15, 1500), (60, 6000), (500, 50_000)] {
        let b = LoopBudgets::bucketed(files, churn, BudgetPreset::Frugal, &ExpertLimits::default());
        assert!(
            b.max_tokens >= b.max_rounds as u64 * 54_472,
            "{files}/{churn}: {} tokens < {} rounds x 54472",
            b.max_tokens,
            b.max_rounds
        );
    }
}

#[test]
fn bucketed_expert_limits_replace_single_fields() {
    let limits = ExpertLimits {
        rounds: None,
        calls: Some(999),
        tokens: Some(42),
        tool_bytes: None,
    };
    let b = LoopBudgets::bucketed(5, 250, BudgetPreset::Expert, &limits);
    assert_eq!(
        (b.max_rounds, b.max_calls, b.max_tool_bytes, b.max_tokens),
        (40, 999, 2 * 1024 * 1024, 42)
    );
    // Overrides apply under Expert only (config load rejects the
    // combination elsewhere; bucketed stays total regardless).
    let f = LoopBudgets::bucketed(5, 250, BudgetPreset::Frugal, &limits);
    assert_eq!((f.max_rounds, f.max_tokens), (30, 1_650_000));
}

#[tokio::test]
async fn token_ceiling_breaks_to_forced_final_with_findings() {
    // Crossing the token ceiling breaks to the B9
    // forced-final pass (bounded retry path) with findings
    // intact and the spend named in the degraded reason.
    let root = tempdir("loop-token-ceiling");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response_with_usage("c1", "search", r#"{"pattern":"alpha"}"#, 300_000),
            tool_response_with_usage("c2", "search", r#"{"pattern":"beta"}"#, 300_000),
            json_response(FINDING_JSON),
        ],
        vec![],
        vec![],
        vec![verifier_confirmed()],
    );
    let budgets = LoopBudgets {
        max_rounds: 16,
        max_tokens: 500_000,
        max_prompt_tokens: 0,
        ..LoopBudgets::default()
    };
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("token ceiling completes via the final pass");
    let review = result.review.expect("review");
    assert_eq!(
        review.findings.len(),
        1,
        "findings survive the token ceiling"
    );
    assert!(
        review.summary.contains("token budget exhausted"),
        "degraded reason must name the token ceiling"
    );
}

#[tokio::test]
async fn token_nudges_fire_at_half_and_eighty_percent() {
    // 50% and 80% of the token ceiling each nudge once;
    // a model that then emits findings completes cleanly.
    let root = tempdir("loop-token-nudges");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response_with_usage("c1", "search", r#"{"pattern":"alpha"}"#, 260_000),
            tool_response_with_usage("c2", "search", r#"{"pattern":"beta"}"#, 200_000),
            json_response(FINDING_JSON),
        ],
        vec![],
        vec![],
        vec![verifier_confirmed()],
    );
    let budgets = LoopBudgets {
        max_rounds: 16,
        max_tokens: 500_000,
        max_prompt_tokens: 0,
        ..LoopBudgets::default()
    };
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("nudged token completion succeeds");
    let review = result.review.expect("review");
    assert!(
        !review.summary.contains("Incomplete review"),
        "token-nudged completion must not be degraded"
    );
    assert_eq!(review.findings.len(), 1);
    let requests = client.requests.lock().expect("lock");
    let has_marker = |needle: &str| {
        requests.iter().any(|r| {
            r.messages
                .iter()
                .any(|m| m.content.as_deref().is_some_and(|c| c.contains(needle)))
        })
    };
    assert!(
        has_marker("half of your token budget"),
        "50% nudge must fire"
    );
    assert!(
        has_marker("80% of your token budget"),
        "80% nudge must fire"
    );
}

/// Count distinct `Coverage inventory:` user messages in
/// the correctness lane's final request (token-keyed nudges
/// and the saturation guard share the wording; history
/// resend would double-count across requests, so only the
/// last request's message set is counted).
fn coverage_inventory_messages(client: &FakeClient) -> usize {
    let requests = correctness_lane_requests(client);
    requests
        .last()
        .map(|r| {
            r.messages
                .iter()
                .filter(|m| {
                    m.content
                        .as_deref()
                        .is_some_and(|c| c.contains("Coverage inventory:"))
                })
                .count()
        })
        .unwrap_or(0)
}

/// With `coverage_token_nudge` on, the finder loop
/// fires a one-shot coverage inventory at 35% and 65% of the
/// lane token ceiling, each recorded in the capture tap row.
#[tokio::test]
async fn coverage_token_nudges_fire_at_35_and_65_percent() {
    let root = tempdir("loop-coverage-token-nudges");
    let h = harness_with_trimmed_prime(&root).await;
    // Production posture: both switches default off at the
    // config layer (rollout is opt-in until the soak).
    assert!(!caduceus::infra::config::coverage_token_nudge(&h.cfg));
    assert!(!caduceus::infra::config::saturation_clean_exit_guard(
        &h.cfg
    ));
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response_with_usage("c1", "search", r#"{"pattern":"alpha"}"#, 200_000),
            tool_response_with_usage("c2", "search", r#"{"pattern":"beta"}"#, 150_000),
            json_response(FINDING_JSON),
        ],
        vec![],
        vec![],
        vec![verifier_confirmed()],
    );
    let budgets = LoopBudgets {
        max_rounds: 16,
        max_tokens: 500_000,
        max_prompt_tokens: 0,
        coverage_token_nudge: true,
        ..LoopBudgets::default()
    };
    let (result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("coverage-nudged completion succeeds");
    let review = result.review.expect("review");
    assert_eq!(review.findings.len(), 1);
    assert_eq!(
        coverage_inventory_messages(&client),
        2,
        "35% and 65% inventory nudges must each fire once"
    );
    let stats = correctness_stats(&capture);
    assert!(stats.coverage_token_nudge_35_fired);
    assert!(stats.coverage_token_nudge_65_fired);
    assert!(!stats.saturation_guard_fired);
}

#[tokio::test]
async fn coverage_token_nudges_jump_past_both_thresholds_fire_only_65() {
    // A first evaluation already past 65%
    // must consume the 35% threshold (mirrors the 50/80 pair);
    // otherwise the 35% inventory fires late on the next round
    // with stale "35% used" wording at >=65% actual usage.
    let root = tempdir("loop-coverage-token-nudge-jump");
    let h = harness_with_trimmed_prime(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response_with_usage("c1", "search", r#"{"pattern":"alpha"}"#, 400_000),
            tool_response_with_usage("c2", "search", r#"{"pattern":"beta"}"#, 5_000),
            json_response(FINDING_JSON),
        ],
        vec![],
        vec![],
        vec![verifier_confirmed()],
    );
    let budgets = LoopBudgets {
        max_rounds: 16,
        max_tokens: 500_000,
        max_prompt_tokens: 0,
        coverage_token_nudge: true,
        ..LoopBudgets::default()
    };
    let (result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("jump completion succeeds");
    let review = result.review.expect("review");
    assert_eq!(review.findings.len(), 1);
    assert_eq!(
        coverage_inventory_messages(&client),
        1,
        "only the 65% inventory may fire when tokens jump past both thresholds"
    );
    let stats = correctness_stats(&capture);
    assert!(stats.coverage_token_nudge_65_fired);
    assert!(
        !stats.coverage_token_nudge_35_fired,
        "35% threshold is consumed by the 65% fire"
    );
}

/// The saturation guard refuses a first clean exit when
/// coverage is under half the changed set and evidence is
/// still growing — one inventory nudge, then the loop
/// continues; a second volunteer exits clean.
#[tokio::test]
async fn saturation_guard_reinvites_once_on_growing_evidence_low_coverage() {
    let root = tempdir("loop-saturation-guard-fires");
    let h = harness_with_trimmed_prime(&root).await;
    let prep = prep_for(&h).await;
    assert!(prep.changed_files.len() > 2, "wide harness prep");
    let client = FakeClient::laned(
        vec![
            tool_response("c1", "read_file", r#"{"path":"src/f0.rs"}"#),
            json_response(FINDING_JSON),
            tool_response("c2", "read_file", r#"{"path":"src/f1.rs"}"#),
            json_response(FINDING_JSON),
        ],
        vec![],
        vec![],
        vec![verifier_confirmed()],
    );
    let budgets = LoopBudgets {
        max_rounds: 16,
        saturation_clean_exit_guard: true,
        ..LoopBudgets::default()
    };
    let (result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("guarded completion succeeds");
    let review = result.review.expect("review");
    assert_eq!(review.findings.len(), 1);
    assert_eq!(
        coverage_inventory_messages(&client),
        1,
        "guard inventory must fire exactly once"
    );
    let stats = correctness_stats(&capture);
    assert!(stats.saturation_guard_fired);
    assert_eq!(stats.break_reason, CaptureLoopBreakReason::Clean);
}

/// When evidence has saturated (consecutive zero-growth
/// tool rounds), the guard stays silent and the first
/// volunteer clean exit stands.
#[tokio::test]
async fn saturation_guard_passes_through_when_evidence_saturated() {
    let root = tempdir("loop-saturation-guard-saturated");
    let h = harness_with_trimmed_prime(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response("c1", "search", r#"{"pattern":"zzz-one"}"#),
            tool_response("c2", "search", r#"{"pattern":"zzz-two"}"#),
            tool_response("c3", "search", r#"{"pattern":"zzz-three"}"#),
            json_response(FINDING_JSON),
        ],
        vec![],
        vec![],
        vec![verifier_confirmed()],
    );
    let budgets = LoopBudgets {
        max_rounds: 16,
        saturation_clean_exit_guard: true,
        ..LoopBudgets::default()
    };
    let (result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("saturated completion succeeds");
    let review = result.review.expect("review");
    assert_eq!(review.findings.len(), 1);
    assert_eq!(
        coverage_inventory_messages(&client),
        0,
        "saturated evidence must not trigger the guard"
    );
    let stats = correctness_stats(&capture);
    assert!(!stats.saturation_guard_fired);
    assert_eq!(stats.break_reason, CaptureLoopBreakReason::Clean);
}

#[tokio::test]
async fn coverage_token_nudges_ignore_inlined_verbatim_diffs() {
    let root = tempdir("loop-coverage-token-nudges-inlined");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response_with_usage("c1", "search", r#"{"pattern":"alpha"}"#, 200_000),
            tool_response_with_usage("c2", "search", r#"{"pattern":"beta"}"#, 150_000),
            json_response(FINDING_JSON),
        ],
        vec![],
        vec![],
        vec![verifier_confirmed()],
    );
    let budgets = LoopBudgets {
        max_rounds: 16,
        max_tokens: 500_000,
        max_prompt_tokens: 0,
        coverage_token_nudge: true,
        ..LoopBudgets::default()
    };
    let (_result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("inlined completion succeeds");
    assert_eq!(
        coverage_inventory_messages(&client),
        0,
        "already-inlined diffs must not fire coverage token nudges"
    );
    let stats = correctness_stats(&capture);
    assert!(!stats.coverage_token_nudge_35_fired);
    assert!(!stats.coverage_token_nudge_65_fired);
}

#[tokio::test]
async fn saturation_guard_ignores_inlined_verbatim_diffs() {
    let root = tempdir("loop-saturation-guard-inlined");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response("c1", "search", r#"{"pattern":"alpha"}"#),
            json_response(FINDING_JSON),
        ],
        vec![],
        vec![],
        vec![verifier_confirmed()],
    );
    let budgets = LoopBudgets {
        max_rounds: 16,
        saturation_clean_exit_guard: true,
        ..LoopBudgets::default()
    };
    let (_result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("inlined guarded completion succeeds");
    assert_eq!(
        coverage_inventory_messages(&client),
        0,
        "already-inlined diffs must not fire the saturation guard"
    );
    let stats = correctness_stats(&capture);
    assert!(!stats.saturation_guard_fired);
}

#[tokio::test]
async fn blind_gateway_never_fires_token_ceiling() {
    // Responses without usage count zero — even a
    // 1-token ceiling never fires on a blind gateway.
    let root = tempdir("loop-token-blind");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response("c1", "search", r#"{"pattern":"alpha"}"#),
            tool_response("c2", "search", r#"{"pattern":"beta"}"#),
            json_response(FINDING_JSON),
        ],
        vec![],
        vec![],
        vec![verifier_confirmed()],
    );
    let budgets = LoopBudgets {
        max_rounds: 16,
        max_tokens: 1,
        ..LoopBudgets::default()
    };
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("blind completion succeeds");
    let review = result.review.expect("review");
    assert!(
        !review.summary.contains("Incomplete review"),
        "blind gateway must never degrade on tokens"
    );
    assert_eq!(review.findings.len(), 1);
}

#[test]
fn default_budget_constants_match_spec() {
    // Bucket derivation supersedes the tier table; the
    // default budgets are the B0 micro bucket.
    use caduceus::review::engine::r#loop::{BUCKET_B0, BUCKET_B1, BUCKET_B2, BUCKET_B3};
    assert_eq!(BUCKET_B0, (40, 160, 2 * 1024 * 1024, 2_200_000, 5));
    assert_eq!(BUCKET_B1, (56, 224, 3 * 1024 * 1024, 3_100_000, 8));
    assert_eq!(BUCKET_B2, (72, 288, 4 * 1024 * 1024, 4_000_000, 10));
    assert_eq!(BUCKET_B3, (96, 384, 4 * 1024 * 1024, 5_300_000, 12));
    let default = caduceus::review::engine::r#loop::LoopBudgets::default();
    assert_eq!(
        (
            default.max_rounds,
            default.max_calls,
            default.max_tool_bytes,
            default.max_tokens,
            default.diet_retain_keys
        ),
        BUCKET_B0
    );
}

#[tokio::test]
async fn bucket_wall_admits_full_rounds_at_measured_p95_burn() {
    // Re-rate pin: at the measured v8 p95 burn rate
    // (54,472 tok/round) a B0 lane spends its rounds budget
    // without the token wall forcing the final pass first;
    // at the pre-re-rate 1.3M wall this lane token-binds at
    // ~24 rounds. Single-lane geometry
    // (no pool contention): multi-lane reviews share the 6M
    // ceiling, which is ceiling-bound in aggregate at the
    // re-rated walls (loop.rs derivation comment).
    let root = tempdir("loop-608-wall-burn");
    // Big-file harness: each distinct search pattern matches a
    // new line, so evidence grows every round and neither the
    // strike nor the stagnation detector fires mid-script.
    let h = harness_with_big_files(&root).await;
    let prep = prep_for(&h).await;
    let mut script: Vec<ChatResponse> = Vec::new();
    for i in 0..35 {
        if i % 7 == 6 {
            let start = (i / 7) * 50 + 1;
            script.push(tool_response_with_usage(
                &format!("c{}", i + 1),
                "read_file",
                &format!(
                    r#"{{"path":"src/big0.txt","start_line":{start},"end_line":{}}}"#,
                    start + 49
                ),
                54_472,
            ));
        } else {
            script.push(tool_response_with_usage(
                &format!("c{}", i + 1),
                "search",
                &format!(r#"{{"pattern":"line {i} of"}}"#),
                54_472,
            ));
        }
    }
    script.push(json_response(FINDING_JSON));
    let client = FakeClient::laned(script, vec![], vec![], vec![verifier_confirmed()]);
    // B0 budgets: 40 rounds under the 2.2M wall; 35 rounds at
    // 54,472 tok/round (~1.91M) stays inside it.
    let budgets = LoopBudgets::tiered(2, 100);
    assert_eq!(budgets.max_tokens, 2_200_000);
    let (result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("p95-burn lane completes clean");
    let review = result.review.expect("review");
    assert_eq!(review.findings.len(), 1, "findings survive the burn");
    assert!(
        !review.summary.contains("token budget exhausted"),
        "token wall must not force the final pass: {}",
        review.summary
    );
    let stats = correctness_stats(&capture);
    assert_eq!(stats.break_reason, CaptureLoopBreakReason::Clean);
    assert!(
        !stats.final_pass_ran,
        "clean exit never enters the final pass"
    );
    assert_eq!(stats.rounds_run, 36);
}

#[tokio::test]
async fn tool_bytes_exhaustion_keeps_final_findings() {
    let root = tempdir("loop-tool-bytes");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response("c1", "read_file", r#"{"path":"src/main.rs"}"#),
            json_response(FINDING_JSON),
        ],
        vec![],
        vec![],
        vec![verifier_confirmed()],
    );
    let budgets = LoopBudgets {
        max_tool_bytes: 10,
        ..LoopBudgets::default()
    };
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("byte exhaustion degrades with final findings");
    let review = result.review.expect("review");
    assert!(
        review.summary.contains("Incomplete review"),
        "{:?}",
        review.summary
    );
    assert_eq!(review.findings.len(), 1, "final-pass finding kept");
    assert_eq!(result.meta.tool_calls, 1);
}

#[tokio::test]
async fn forced_final_tier1_matches_preceding_tool_round_prefix() {
    let root = tempdir("loop-final-tier1-prefix");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response("c1", "read_file", r#"{"path":"src/main.rs"}"#),
            json_response(FINDING_JSON),
        ],
        vec![],
        vec![],
        vec![verifier_confirmed()],
    );
    let budgets = LoopBudgets {
        max_rounds: 1,
        tool_batching: true,
        ..LoopBudgets::default()
    };

    let (result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("Tier 1 forced-final completes");
    assert_eq!(result.review.expect("review").findings.len(), 1);
    let stats = correctness_stats(&capture);
    assert!(stats.final_pass_ran);
    assert!(!stats.forced_final_fallback_used);

    let requests = client.requests.lock().expect("lock");
    let lane_reqs: Vec<&ChatRequest> = requests
        .iter()
        .filter(|r| client.route(r).finder_index() == Some(0))
        .collect();
    assert_eq!(
        lane_reqs.len(),
        2,
        "one tool round plus Tier 1 forced final"
    );
    let tool_req = lane_reqs[0];
    let final_req = lane_reqs[1];
    assert_eq!(tool_req.tool_choice.as_deref(), Some("auto"));
    assert_eq!(final_req.tool_choice.as_deref(), Some("none"));
    assert_eq!(
        serde_json::to_value(&final_req.tools).expect("final tools"),
        serde_json::to_value(&tool_req.tools).expect("tool round tools"),
        "Tier 1 tool definitions match preceding tool round"
    );
    assert_eq!(final_req.parallel_tool_calls, tool_req.parallel_tool_calls);
    assert_eq!(final_req.reasoning_effort, tool_req.reasoning_effort);
    assert_eq!(
        final_req.response_format.is_none(),
        tool_req.response_format.is_none()
    );
    assert_eq!(final_req.max_tokens, tool_req.max_tokens);
    assert!(
        final_req.messages.len() > tool_req.messages.len(),
        "forced-final appends tool outputs and user prompt"
    );
    for (before, after) in tool_req.messages.iter().zip(final_req.messages.iter()) {
        assert_eq!(before.role, after.role);
        assert_eq!(before.content, after.content);
        assert_eq!(before.tool_call_id, after.tool_call_id);
    }
    let last_msg = final_req.messages.last().expect("appended prompt");
    assert!(
        last_msg
            .content
            .as_deref()
            .is_some_and(|c| c.contains("Tool budget exhausted. Emit your findings now")),
        "appended prompt requests final findings"
    );
}

#[test]
fn pool_and_ceiling_math_under_twenty_million_default() {
    use caduceus::infra::config::{DEFAULT_TOKEN_CEILING, DEFAULT_TOKEN_CEILING_FRUGAL};
    use caduceus::review::engine::r#loop::{
        pool_cap_tokens, FinderPool, FloorGuard, BUCKET_B0, BUCKET_B1, BUCKET_B2, BUCKET_B3,
        VERIFIER_MINIMUM_TOKENS,
    };

    assert_eq!(DEFAULT_TOKEN_CEILING, 20_000_000);
    assert_eq!(DEFAULT_TOKEN_CEILING_FRUGAL, 10_000_000);

    let cases = [
        ("B0", BUCKET_B0.3, 6_600_000, 5_500_000),
        ("B1", BUCKET_B1.3, 9_300_000, 7_750_000),
        ("B2", BUCKET_B2.3, 12_000_000, 10_000_000),
        ("B3", BUCKET_B3.3, 15_900_000, 13_250_000),
    ];
    let mut prev_drain_stop = 0u64;
    for (name, wall, expected_cap, expected_drain_stop) in cases {
        let cap = pool_cap_tokens(DEFAULT_TOKEN_CEILING, wall, 3, VERIFIER_MINIMUM_TOKENS);
        assert_eq!(cap, expected_cap, "{name} pool cap == 3 * wall");
        assert!(
            DEFAULT_TOKEN_CEILING - cap >= 4_000_000,
            "{name} keeps >= 4M verifier/synth headroom"
        );
        let pool = FinderPool::new(cap, wall, 3);
        let _g0 = FloorGuard::new(&pool, 0);
        let _g1 = FloorGuard::new(&pool, 1);
        let _g2 = FloorGuard::new(&pool, 2);
        pool.add_spent(expected_drain_stop - 1);
        assert!(!pool.drained_for(0), "{name} not drained 1 token below");
        pool.add_spent(1);
        assert!(
            pool.drained_for(0),
            "{name} drained at {expected_drain_stop}"
        );
        assert!(
            expected_drain_stop > prev_drain_stop,
            "{name} drain-stop strictly monotonic"
        );
        prev_drain_stop = expected_drain_stop;
    }
}

#[test]
fn proportional_context_split_128k_200k_and_256k() {
    use caduceus::review::engine::finder::{
        build_messages_with_prime_budget, effective_diet_retain_bytes,
        effective_prime_trim_budget_bytes, effective_prompt_limit, DEFAULT_CONTEXT_WINDOW_TOKENS,
        DEFAULT_MAX_PROMPT_TOKENS, PRIME_TRIM_BUDGET_BYTES,
    };
    use caduceus::review::engine::prep::{AddedLine, ChangedFile, PrepBundle};
    use caduceus::review::{RepositoryId, ReviewTarget};

    let limit_128k = effective_prompt_limit(128_000);
    assert_eq!(limit_128k, 103_424);
    assert_eq!(effective_prime_trim_budget_bytes(limit_128k), 124_108);
    assert_eq!(
        effective_diet_retain_bytes(128 * 1024, limit_128k),
        128 * 1024
    );
    assert_eq!(effective_diet_retain_bytes(192 * 1024, limit_128k), 139_622);
    assert_eq!(effective_diet_retain_bytes(256 * 1024, limit_128k), 139_622);

    let limit_200k = effective_prompt_limit(200_000);
    assert_eq!(limit_200k, 175_424);
    assert_eq!(DEFAULT_CONTEXT_WINDOW_TOKENS, 200_000);
    assert_eq!(limit_200k, DEFAULT_MAX_PROMPT_TOKENS);
    assert_eq!(effective_prime_trim_budget_bytes(limit_200k), 210_508);
    assert_eq!(effective_diet_retain_bytes(256 * 1024, limit_200k), 236_822);

    let limit_256k = effective_prompt_limit(256_000);
    assert_eq!(
        effective_prime_trim_budget_bytes(limit_256k),
        PRIME_TRIM_BUDGET_BYTES
    );
    assert_eq!(
        effective_diet_retain_bytes(256 * 1024, limit_256k),
        256 * 1024
    );

    let files: Vec<ChangedFile> = (0..18)
        .map(|i| ChangedFile {
            path: format!("src/f{i}.rs"),
            orig_path: None,
            status: 'M',
            diff: format!("@@ -1 +1 @@ MARKER{i}\n+{}", "x".repeat(40 * 1024)),
            added_lines: vec![AddedLine {
                line: 1,
                text: String::new(),
            }],
        })
        .collect();
    let prep = PrepBundle {
        schema_version: 1,
        target: ReviewTarget {
            repository: RepositoryId {
                owner: "o".to_string(),
                repo: "r".to_string(),
            },
            pull_request: 1,
            head_sha: "h".to_string(),
            base_sha: "b".to_string(),
            base_ref: "main".to_string(),
            merge_base: "b".to_string(),
        },
        pr_title: "t".to_string(),
        pr_body: String::new(),
        discussion: String::new(),
        changed_files: files,
        skipped_files: Vec::new(),
        prior_findings: Vec::new(),
    };
    let cap_128k = effective_prime_trim_budget_bytes(limit_128k);
    let prompt = build_messages_with_prime_budget(&prep, None, None, &LANES[0], cap_128k);
    let user = prompt.messages[1].content.as_deref().expect("user prime");
    let verbatim_count = (0..18)
        .filter(|i| user.contains(&format!("MARKER{i}")))
        .count();
    assert!(
        verbatim_count <= 3,
        "128k cap trims tail files: {verbatim_count}"
    );
    assert!(
        user.len() <= cap_128k + 8 * 1024,
        "128k prime stays tightly bounded: {} bytes (cap {cap_128k})",
        user.len()
    );
}

#[tokio::test]
async fn max_prompt_tokens_breaks_cleanly_to_forced_final() {
    let root = tempdir("loop-context-window-break");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response_with_usage("c1", "read_file", r#"{"path":"src/main.rs"}"#, 103_400),
            json_response(FINDING_JSON),
        ],
        vec![],
        vec![],
        vec![verifier_confirmed()],
    );
    let budgets = LoopBudgets {
        max_rounds: 16,
        max_tokens: 1_000_000,
        max_prompt_tokens: 103_424,
        ..LoopBudgets::default()
    };
    let (result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("context window break completes via forced-final");
    let review = result.review.expect("review");
    assert_eq!(review.findings.len(), 1, "final-pass finding kept");
    assert!(
        review
            .summary
            .contains("context window prompt limit reached"),
        "summary names context window guard: {}",
        review.summary
    );
    let stats = correctness_stats(&capture);
    assert_eq!(stats.break_reason, CaptureLoopBreakReason::ContextWindow);
    assert!(stats.final_pass_ran);
    assert_eq!(stats.peak_prompt_tokens, 103_400);
    assert_eq!(stats.rounds_run, 1);
}

#[tokio::test]
async fn post_nudge_grace_cutoff_breaks_to_forced_final() {
    let root = tempdir("loop-post-nudge-grace");
    let h = harness_with_big_files(&root).await;
    let prep = prep_for(&h).await;
    let mut script = vec![tool_response_with_usage(
        "c0",
        "search",
        r#"{"pattern":"line 0 of"}"#,
        850,
    )];
    for i in 1..=3 {
        script.push(tool_response_with_usage(
            &format!("c{i}"),
            "search",
            &format!(r#"{{"pattern":"line {i} of"}}"#),
            10,
        ));
    }
    script.push(json_response(FINDING_JSON));
    let client = FakeClient::laned(script, vec![], vec![], vec![verifier_confirmed()]);
    let budgets = LoopBudgets {
        max_rounds: 16,
        max_tokens: 1000,
        ..LoopBudgets::default()
    };
    let (result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("grace cutoff completes via forced-final");
    let review = result.review.expect("review");
    assert_eq!(review.findings.len(), 1);
    assert!(
        review
            .summary
            .contains("token budget grace rounds exhausted"),
        "summary names grace cutoff: {}",
        review.summary
    );
    let stats = correctness_stats(&capture);
    assert_eq!(stats.break_reason, CaptureLoopBreakReason::Tokens);
    assert!(stats.token_nudge_80_fired);
    assert!(stats.final_pass_ran);
    assert_eq!(stats.rounds_run, 4, "nudge round + 2 more tool rounds");
}

#[tokio::test]
async fn search_only_streak_nudges_and_stagnates_to_forced_final() {
    let root = tempdir("loop-search-only-streak");
    let h = harness_with_big_files(&root).await;
    let prep = prep_for(&h).await;
    let mut script: Vec<ChatResponse> = (0..13)
        .map(|i| {
            tool_response(
                &format!("c{i}"),
                "search",
                &format!(r#"{{"pattern":"line {i} of"}}"#),
            )
        })
        .collect();
    script.push(json_response(FINDING_JSON));
    let client = FakeClient::laned(script, vec![], vec![], vec![verifier_confirmed()]);
    let budgets = LoopBudgets {
        max_rounds: 30,
        ..LoopBudgets::default()
    };
    let (result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("search-only streak breaks cleanly via forced-final");
    let review = result.review.expect("review");
    assert_eq!(review.findings.len(), 1);
    let stats = correctness_stats(&capture);
    assert_eq!(
        stats.break_reason,
        CaptureLoopBreakReason::NoProgressStagnation
    );
    assert_eq!(
        stats.rounds_run, 13,
        "8 search rounds + 5 stagnation rounds"
    );
    assert!(stats.final_pass_ran);
    let lane_reqs = correctness_lane_requests(&client);
    assert!(
        lane_reqs.iter().any(|r| r.messages.iter().any(|m| {
            m.content
                .as_deref()
                .is_some_and(|c| c.contains("only search calls for 8 consecutive rounds"))
        })),
        "search-only nudge must be delivered at streak threshold"
    );
}

async fn harness_with_synthetic_bucket(
    root: &Path,
    file_count: usize,
    total_churn: usize,
) -> Harness {
    let base_per = total_churn / file_count;
    let rem = total_churn % file_count;
    let mut builder = fixtures::BareRepoBuilder::new();
    for i in 0..file_count {
        builder.base_file(&format!("src/m{i}.rs"), format!("// base {i}\n"));
    }
    for i in 0..file_count {
        let lines = base_per + usize::from(i < rem);
        let mut body = format!("// head {i}\n");
        for l in 0..lines.saturating_sub(1) {
            body.push_str(&format!("pub fn f_{i}_{l}() {{}}\n"));
        }
        builder.head_file(&format!("src/m{i}.rs"), body);
    }
    let (mirror, base, head) = builder.build_mirror(&root.join("mirror.git"), "o", "r");
    let mut cfg = Config::test_defaults(root);
    cfg.repo_storage_root = root.join("repos");
    cfg.git_timeout_seconds = 30;
    let runner = GitRunner::new(&cfg);
    let tools = RepoTools::new(mirror.clone(), runner.clone(), &base, &head)
        .await
        .expect("tools");
    let target = ReviewTarget {
        repository: RepositoryId {
            owner: "o".to_string(),
            repo: "r".to_string(),
        },
        pull_request: 1,
        head_sha: head,
        base_sha: base.clone(),
        base_ref: "main".to_string(),
        merge_base: base,
    };
    Harness {
        cfg,
        runner,
        mirror,
        tools,
        target,
    }
}

#[tokio::test]
async fn synthetic_b2_and_b3_batched_loops_clean_under_128k_and_200k() {
    use caduceus::review::engine::finder::effective_prompt_limit;

    let scenarios = [
        ("b2-128k", 22usize, 1_702usize, 128_000u64),
        ("b2-200k", 22, 1_702, 200_000),
        ("b3-128k", 65, 6_500, 128_000),
        ("b3-200k", 65, 6_500, 200_000),
    ];
    for (label, files, churn, ctx_window) in scenarios {
        let root = tempdir(&format!("loop-{label}"));
        let h = harness_with_synthetic_bucket(&root, files, churn).await;
        let prep = prep_for(&h).await;
        let limit = effective_prompt_limit(ctx_window);
        let make_lane = |lane_idx: usize| {
            let mut batch = tool_response_with_usage(
                &format!("l{lane_idx}-c0"),
                "read_file",
                r#"{"path":"src/m0.rs","start_line":1,"end_line":20}"#,
                40_000,
            );
            batch.tool_calls.push(ToolCall {
                id: format!("l{lane_idx}-c1"),
                name: "read_file".to_string(),
                arguments: r#"{"path":"src/m1.rs","start_line":1,"end_line":20}"#.to_string(),
            });
            vec![batch, json_response(FINDING_JSON)]
        };
        let client = FakeClient::laned(
            make_lane(0),
            make_lane(1),
            make_lane(2),
            vec![verifier_confirmed()],
        );
        let mut budgets = LoopBudgets::tiered(files, churn);
        budgets.max_prompt_tokens = limit;
        budgets.tool_batching = true;
        let (result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
            .await
            .expect("synthetic large PR review succeeds");
        assert!(!capture.ceiling_pre_gate, "{label}: no ceiling pre-gate");
        assert!(result.meta.gate_ran, "{label}: gate ran");
        assert_eq!(
            capture.finder_lane_loop_stats.len(),
            3,
            "{label}: all 3 lanes ran"
        );
        for row in &capture.finder_lane_loop_stats {
            assert_eq!(
                row.break_reason,
                CaptureLoopBreakReason::Clean,
                "{label} lane {} clean",
                row.lane
            );
            assert!(
                row.peak_prompt_tokens < limit,
                "{label} lane {} peak {} < {limit}",
                row.lane,
                row.peak_prompt_tokens
            );
        }
        let review = result.review.expect("review");
        assert!(
            !review.summary.contains("Incomplete review"),
            "{label}: no degraded summary: {}",
            review.summary
        );
    }
}

/// Sum of per-message content/tool-call/extra bytes plus the
/// serialised tool-schema bytes — mirrors the loop's
/// `send_bytes` computation (`prompt_part_bytes` over all
/// messages + `schema_bytes`) so tests can assert against the
/// same projection input the loop sees.
fn request_send_bytes(request: &ChatRequest) -> u64 {
    let msg_bytes: usize = request
        .messages
        .iter()
        .map(|m| {
            let mut b = m.content.as_deref().map_or(0, str::len);
            if let Some(calls) = &m.tool_calls {
                for call in calls {
                    b = b
                        .saturating_add(call.id.len())
                        .saturating_add(call.name.len())
                        .saturating_add(call.arguments.len());
                }
            }
            if !m.extra.is_empty() {
                b = b.saturating_add(serde_json::to_string(&m.extra).map_or(0, |s| s.len()));
            }
            b
        })
        .sum();
    let schema_bytes = serde_json::to_vec(&request.tools).map_or(0, |v| v.len());
    u64::try_from(msg_bytes.saturating_add(schema_bytes)).unwrap_or(u64::MAX)
}

/// Extend `prep` with `count` synthetic single-line changed
/// files whose diffs are `diff_bytes` each. Keeps the file
/// count and churn under the prime-trim bucket edges so the
/// prime carries every diff verbatim.
fn extend_prep_with_bulk_diffs(prep: &mut PrepBundle, count: usize, diff_bytes: usize) {
    use caduceus::review::engine::prep::AddedLine;
    for i in 0..count {
        prep.changed_files.push(ChangedFile {
            path: format!("src/bulk{i}.rs"),
            orig_path: None,
            status: 'M',
            diff: format!("@@ -1 +1 @@\n+{}", "x".repeat(diff_bytes)),
            added_lines: vec![AddedLine {
                line: 1,
                text: String::new(),
            }],
        });
    }
}

#[test]
fn project_prompt_tokens_calibrates_and_clamps_observed_ratio() {
    use caduceus::review::engine::r#loop::project_prompt_tokens;

    // No prior observation: fall back to the static 3 B/tok estimate.
    assert_eq!(project_prompt_tokens(30_001, 0, 0), 10_001);
    // Degenerate zero observed bytes also falls back.
    assert_eq!(project_prompt_tokens(30_001, 50_000, 0), 10_001);
    // Code-heavy ~4 B/tok prior: delta extrapolates at the observed density.
    assert_eq!(project_prompt_tokens(332_000, 80_000, 320_000), 83_000);
    // Fractional ~3.7 B/tok prior.
    assert_eq!(project_prompt_tokens(373_700, 100_000, 370_000), 101_000);
    // Unusually loose prior (10 B/tok) clamps at 4 B/tok.
    assert_eq!(project_prompt_tokens(865_536, 80_000, 800_000), 96_384);
    // Dense prior (2 B/tok, CJK/symbols).
    assert_eq!(project_prompt_tokens(120_000, 50_000, 100_000), 60_000);
    // Synthetic hyper-dense (obs_tokens > obs_bytes) clamps at 1 B/tok.
    assert_eq!(project_prompt_tokens(3_000, 50_000, 1_000), 52_000);
    // Equal or shrunk send_bytes returns the prior observation.
    assert_eq!(project_prompt_tokens(320_000, 80_000, 320_000), 80_000);
    assert_eq!(project_prompt_tokens(100_000, 80_000, 320_000), 80_000);
    // Overflow saturates rather than wrapping.
    assert_eq!(project_prompt_tokens(u64::MAX, u64::MAX - 10, 1), u64::MAX);
    assert_eq!(
        project_prompt_tokens(u64::MAX, u64::MAX - 10, u64::MAX / 2),
        u64::MAX
    );
}

#[tokio::test]
async fn calibrated_context_window_admits_code_heavy_payload_past_naive_byte_limit() {
    use caduceus::review::engine::finder::{effective_prompt_limit, PROMPT_BYTES_PER_TOKEN};

    let root = tempdir("loop-calibrated-admits");
    let h = harness_with_big_files_inner(&root, false, 400, 110, false).await;
    let mut prep = prep_for(&h).await;
    extend_prep_with_bulk_diffs(&mut prep, 10, 25 * 1024);
    assert!(
        prep.changed_files.len() <= 15 && prep.reviewable_churn() <= 1500,
        "prime trim must stay inactive: {} files, {} churn",
        prep.changed_files.len(),
        prep.reviewable_churn()
    );

    let client = FakeClient::laned(
        vec![
            tool_response_with_usage(
                "c1",
                "read_file",
                r#"{"path":"src/big0.txt","start_line":1,"end_line":400}"#,
                66_000,
            ),
            tool_response_with_usage("c2", "read_file", r#"{"path":"src/main.rs"}"#, 81_500),
            json_response(FINDING_JSON),
        ],
        vec![],
        vec![],
        vec![verifier_confirmed()],
    );
    let limit = effective_prompt_limit(128_000);
    let budgets = LoopBudgets {
        max_rounds: 16,
        max_tokens: 1_000_000,
        max_prompt_tokens: limit,
        diet_retain_bytes: 256 * 1024,
        ..LoopBudgets::default()
    };

    let (result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("calibrated lane completes clean");
    let review = result.review.expect("review");

    // The Round-2 send carries the ~60 KiB big0.txt result on top
    // of the ~265 KiB prime: its raw bytes exceed the naive
    // 3 B/tok byte ceiling, which is the pre-fix trip condition.
    let lane_reqs = correctness_lane_requests(&client);
    assert_eq!(lane_reqs.len(), 3, "three tool-round sends");
    let round2_bytes = request_send_bytes(&lane_reqs[1]);
    let naive_byte_ceiling = limit * PROMPT_BYTES_PER_TOKEN as u64;
    assert!(
        round2_bytes > naive_byte_ceiling,
        "round-2 send bytes {round2_bytes} must exceed naive ceiling {naive_byte_ceiling}"
    );

    let stats = correctness_stats(&capture);
    assert_eq!(stats.break_reason, CaptureLoopBreakReason::Clean);
    assert!(!stats.final_pass_ran, "clean exit never enters final pass");
    assert_eq!(stats.rounds_run, 3);
    assert_eq!(stats.peak_prompt_tokens, 81_500);
    assert_eq!(review.findings.len(), 1);
}

#[tokio::test]
async fn calibrated_context_window_breaks_on_sudden_large_append() {
    use caduceus::review::engine::finder::effective_prompt_limit;

    let root = tempdir("loop-calibrated-breaks");
    let h = harness_with_big_files_inner(&root, false, 400, 110, false).await;
    let mut prep = prep_for(&h).await;
    extend_prep_with_bulk_diffs(&mut prep, 10, 25 * 1024);

    let client = FakeClient::laned(
        vec![
            tool_response_with_usage(
                "c1",
                "read_file",
                r#"{"path":"src/big0.txt","start_line":1,"end_line":400}"#,
                66_000,
            ),
            tool_response_with_usage(
                "c2",
                "read_file",
                r#"{"path":"src/big1.txt","start_line":1,"end_line":400}"#,
                90_000,
            ),
            json_response(FINDING_JSON),
        ],
        vec![],
        vec![],
        vec![verifier_confirmed()],
    );
    let budgets = LoopBudgets {
        max_rounds: 16,
        max_tokens: 1_000_000,
        max_prompt_tokens: effective_prompt_limit(128_000),
        diet_retain_bytes: 256 * 1024,
        ..LoopBudgets::default()
    };

    let (result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("calibrated lane breaks to forced-final");
    let review = result.review.expect("review");

    let stats = correctness_stats(&capture);
    assert_eq!(stats.break_reason, CaptureLoopBreakReason::ContextWindow);
    assert!(stats.final_pass_ran);
    assert_eq!(stats.rounds_run, 2);
    assert_eq!(stats.peak_prompt_tokens, 90_000);
    assert_eq!(review.findings.len(), 1);
    assert!(
        review
            .summary
            .contains("context window prompt limit reached"),
        "summary names context window guard: {}",
        review.summary
    );
}

#[tokio::test]
async fn context_window_80pct_nudge_fires_once_keeps_tools_and_skips_when_disabled() {
    let root = tempdir("loop-ctx-nudge-80");
    let h = harness_with_big_files_inner(&root, false, 120, 40, false).await;
    let prep = prep_for(&h).await;

    // 80% of 100_000 is 80_000; 85_000 triggers the one-shot nudge without breaking.
    let client = FakeClient::laned(
        vec![
            tool_response_with_usage("c1", "read_file", r#"{"path":"src/main.rs"}"#, 85_000),
            tool_response_with_usage("c2", "read_file", r#"{"path":"src/main.rs"}"#, 86_000),
            json_response(FINDING_JSON),
        ],
        vec![],
        vec![],
        vec![verifier_confirmed()],
    );
    let budgets = LoopBudgets {
        max_rounds: 16,
        max_tokens: 10_000_000,
        max_prompt_tokens: 100_000,
        diet_retain_bytes: 256 * 1024,
        ..LoopBudgets::default()
    };
    let (_result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("lane completes cleanly");
    let stats = correctness_stats(&capture);
    assert!(stats.context_window_nudge_fired);
    assert!(!stats.token_nudge_50_fired);
    assert!(!stats.token_nudge_80_fired);
    assert_eq!(stats.break_reason, CaptureLoopBreakReason::Clean);

    let lane_reqs = correctness_lane_requests(&client);
    assert_eq!(lane_reqs.len(), 3);
    // Tools remain open on the nudged round.
    assert!(!lane_reqs[1].tools.is_empty());
    let nudge_count = lane_reqs
        .last()
        .unwrap()
        .messages
        .iter()
        .filter(|m| {
            m.content
                .as_deref()
                .is_some_and(|c| c.contains("Context window nearly full"))
        })
        .count();
    assert_eq!(nudge_count, 1, "wrap-up nudge must fire exactly once");

    // Disabled guard (max_prompt_tokens == 0) never fires the nudge.
    let disabled_client = FakeClient::laned(
        vec![
            tool_response_with_usage("c1", "read_file", r#"{"path":"src/main.rs"}"#, 85_000),
            json_response(FINDING_JSON),
        ],
        vec![],
        vec![],
        vec![verifier_confirmed()],
    );
    let disabled_budgets = LoopBudgets {
        max_rounds: 16,
        max_tokens: 10_000_000,
        max_prompt_tokens: 0,
        diet_retain_bytes: 256 * 1024,
        ..LoopBudgets::default()
    };
    let (_res2, cap2) = run_engine(
        &disabled_client,
        &prep,
        &h.tools,
        &inputs(&h.cfg, disabled_budgets),
    )
    .await
    .expect("disabled lane completes");
    assert!(!correctness_stats(&cap2).context_window_nudge_fired);
}

#[tokio::test]
async fn reactive_context_length_400_on_tool_round_and_tier1_compacts_safely() {
    use caduceus::llm::types::Role;
    use std::sync::{Arc, Mutex};

    struct ContextOverflowClient {
        fallback: FakeClient,
        requests: Arc<Mutex<Vec<ChatRequest>>>,
        calls: Arc<Mutex<usize>>,
        fail_tier1: bool,
    }

    impl ChatClient for ContextOverflowClient {
        fn complete<'a>(
            &'a self,
            request: ChatRequest,
            _cancel: Option<tokio_util::sync::CancellationToken>,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = CaduceusResult<ChatResponse>> + Send + 'a>,
        > {
            if self.fallback.route(&request).finder_index() != Some(0) {
                return self.fallback.complete(request, None);
            }
            self.requests.lock().unwrap().push(request);
            let mut calls = self.calls.lock().unwrap();
            *calls += 1;
            let fail_tier1 = self.fail_tier1;
            match *calls {
                1 => Box::pin(async move {
                    Ok(tool_response(
                        "c1",
                        "read_file",
                        r#"{"path":"src/main.rs"}"#,
                    ))
                }),
                2 => Box::pin(async move {
                    Err(CaduceusError::LlmApi {
                        status: 400,
                        message: "maximum context length exceeded".to_string(),
                    })
                }),
                3 if fail_tier1 => Box::pin(async move {
                    Err(CaduceusError::LlmApi {
                        status: 400,
                        message: "context_length_exceeded on forced final".to_string(),
                    })
                }),
                _ => Box::pin(async move { Ok(json_response(FINDING_JSON)) }),
            }
        }
    }

    let root = tempdir("loop-reactive-ctx-400");
    let h = harness_with_big_files_inner(&root, false, 120, 40, false).await;
    let prep = prep_for(&h).await;

    // Case A: tool-round 400 compacts and recovers in Tier 1.
    let reqs_a = Arc::new(Mutex::new(Vec::new()));
    let client_a = ContextOverflowClient {
        fallback: FakeClient::laned(vec![], vec![], vec![], vec![verifier_confirmed()]),
        requests: Arc::clone(&reqs_a),
        calls: Arc::new(Mutex::new(0)),
        fail_tier1: false,
    };
    let budgets = LoopBudgets {
        max_rounds: 16,
        max_tokens: 1_000_000,
        max_prompt_tokens: 175_424,
        diet_retain_bytes: 256 * 1024,
        ..LoopBudgets::default()
    };
    let (res_a, cap_a) = run_engine(&client_a, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("tier1 recovers");
    let stats_a = correctness_stats(&cap_a);
    assert_eq!(stats_a.break_reason, CaptureLoopBreakReason::ContextWindow);
    assert!(stats_a.final_pass_ran);
    assert!(!stats_a.forced_final_fallback_used);
    assert_eq!(res_a.review.unwrap().findings.len(), 1);
    assert_eq!(reqs_a.lock().unwrap().len(), 3);

    // Case B: Tier 1 context-length 400 triggers aggressive compaction + Tier 2
    // with zero tool-role messages and no duplicated forced-final prompt.
    let reqs_b = Arc::new(Mutex::new(Vec::new()));
    let client_b = ContextOverflowClient {
        fallback: FakeClient::laned(vec![], vec![], vec![], vec![verifier_confirmed()]),
        requests: Arc::clone(&reqs_b),
        calls: Arc::new(Mutex::new(0)),
        fail_tier1: true,
    };
    let (res_b, cap_b) = run_engine(&client_b, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("tier2 recovers");
    let stats_b = correctness_stats(&cap_b);
    assert_eq!(stats_b.break_reason, CaptureLoopBreakReason::ContextWindow);
    assert!(stats_b.final_pass_ran);
    assert!(stats_b.forced_final_fallback_used);
    assert_eq!(res_b.review.unwrap().findings.len(), 1);

    let recorded_b = reqs_b.lock().unwrap();
    // 1 tool ok + 1 tool 400 + 1 tier1 400 (no retry!) + 1 tier2 ok = 4 sends.
    assert_eq!(recorded_b.len(), 4);
    let tier2 = &recorded_b[3];
    assert!(tier2.tools.is_empty());
    assert!(
        tier2.messages.iter().all(|m| m.role != Role::Tool),
        "tier2 must have zero tool-role messages after aggressive compaction"
    );
    let ff_count = tier2
        .messages
        .iter()
        .filter(|m| {
            m.content
                .as_deref()
                .is_some_and(|c| c.contains("Tool budget exhausted."))
        })
        .count();
    assert_eq!(ff_count, 1, "forced-final prompt must not be duplicated");
}

#[test]
fn compact_messages_for_forced_final_stages_1_2_and_3() {
    use caduceus::llm::types::{ChatMessage, Role, ToolCall};
    use caduceus::review::engine::r#loop::compact_messages_for_forced_final;

    let assistant_with_call = |id: &str| ChatMessage {
        role: Role::Assistant,
        content: None,
        tool_calls: Some(vec![ToolCall {
            id: id.to_string(),
            name: "read_file".to_string(),
            arguments: r#"{"path":"a.rs"}"#.to_string(),
        }]),
        tool_call_id: None,
        extra: Default::default(),
    };
    let tool_msg = |id: &str, body: String| ChatMessage {
        role: Role::Tool,
        content: Some(body),
        tool_calls: None,
        tool_call_id: Some(id.to_string()),
        extra: Default::default(),
    };

    // Stage 1: large tool result shrinks with zero lost pairs.
    let mut msgs_s1 = vec![
        ChatMessage::system("sys"),
        ChatMessage::user("prime"),
        assistant_with_call("c1"),
        tool_msg("c1", "x".repeat(40_000)),
        ChatMessage::user("trailing nudge"),
    ];
    let changed = compact_messages_for_forced_final(&mut msgs_s1, 2, 100_000, false);
    assert!(changed);
    assert_eq!(msgs_s1.len(), 4, "pair kept, trailing user nudge stripped");
    assert_eq!(msgs_s1[2].role, Role::Assistant);
    assert_eq!(msgs_s1[3].role, Role::Tool);
    assert!(msgs_s1[3].content.as_deref().unwrap().len() < 10_000);

    // Stage 2: aggressive mode drops all groups leaving only prime.
    let mut msgs_s2 = vec![
        ChatMessage::system("sys"),
        ChatMessage::user("prime"),
        tool_msg("orphan", "orphan".to_string()),
        ChatMessage::user("leading nudge"),
        assistant_with_call("c1"),
        tool_msg("c1", "a".repeat(200)),
        assistant_with_call("c2"),
        tool_msg("c2", "b".repeat(200)),
        ChatMessage::user("trailing nudge"),
    ];
    assert!(compact_messages_for_forced_final(
        &mut msgs_s2,
        2,
        100_000,
        true
    ));
    assert_eq!(msgs_s2.len(), 2);

    // Stage 2 non-aggressive preserves atomic (Assistant, Tool+) groups,
    // no orphan Tool messages, and no adjacent User messages.
    let mut msgs_atomic = vec![
        ChatMessage::system("sys"),
        ChatMessage::user("prime"),
        assistant_with_call("c1"),
        tool_msg("c1", "a".repeat(5_000)),
        ChatMessage::user("mid nudge"),
        assistant_with_call("c2"),
        tool_msg("c2", "b".repeat(2_000)),
    ];
    compact_messages_for_forced_final(&mut msgs_atomic, 2, 2_000, false);
    for (idx, m) in msgs_atomic.iter().enumerate() {
        if m.role == Role::Tool {
            assert!(idx > 0 && msgs_atomic[idx - 1].role == Role::Assistant);
        }
        if idx > 0 {
            assert!(
                !(m.role == Role::User && msgs_atomic[idx - 1].role == Role::User),
                "no adjacent User messages at {idx}"
            );
        }
    }

    // Stage 2 trims trailing User inside a surviving [Assistant(text), User] repair pair.
    let mut msgs_repair_tail = vec![
        ChatMessage::system("sys"),
        ChatMessage::user("prime"),
        assistant_with_call("c1"),
        tool_msg("c1", "a".repeat(20_000)),
        ChatMessage::assistant("bad json reply"),
        ChatMessage::user("repair prompt"),
    ];
    assert!(compact_messages_for_forced_final(
        &mut msgs_repair_tail,
        2,
        100,
        false
    ));
    assert_eq!(msgs_repair_tail.len(), 3);
    assert_eq!(msgs_repair_tail[2].role, Role::Assistant);
    assert_eq!(
        msgs_repair_tail[2].content.as_deref(),
        Some("bad json reply")
    );

    // Stage 3: oversized prime truncates at section boundary and keeps system.
    let prime_body = format!(
        "header{}\n\n## Untrusted data: tail\n```rust\n{}",
        "h".repeat(6_000),
        "z".repeat(40_000)
    );
    let mut msgs_s3 = vec![
        ChatMessage::system("sys-schema"),
        ChatMessage::user(prime_body),
    ];
    assert!(compact_messages_for_forced_final(
        &mut msgs_s3,
        2,
        2_000,
        true
    ));
    assert_eq!(msgs_s3[0].content.as_deref(), Some("sys-schema"));
    let trimmed = msgs_s3[1].content.as_deref().unwrap();
    assert!(trimmed.contains("Prime diff truncated after context-window overflow"));
    assert!(trimmed.len() < 12_000);
}
