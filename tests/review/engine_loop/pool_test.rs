use super::*;

/// Give the harness a small review token
/// ceiling so the shared finder pool binds below the walls.
fn set_small_review_ceiling(h: &mut Harness, token_ceiling: u64) {
    h.cfg.review = Some(caduceus::infra::config::ReviewConfig {
        token_ceiling,
        ..review_support::oci_with_ci()
    });
}

#[test]
fn pool_cap_formula_pins() {
    // P = min(ceiling − V, wall × N); 0 means the pool is
    // disabled (ceiling off, or nothing left after the carve).
    assert_eq!(VERIFIER_MINIMUM_TOKENS, 100_000);
    assert_eq!(
        pool_cap_tokens(0, 1_800_000, 3, VERIFIER_MINIMUM_TOKENS),
        0,
        "ceiling 0 disables the pool"
    );
    assert_eq!(
        pool_cap_tokens(6_000_000, 3_100_000, 3, VERIFIER_MINIMUM_TOKENS),
        5_900_000,
        "ceiling-bound at B1 geometry: the derived wall exceeds its 6M share"
    );
    assert_eq!(
        pool_cap_tokens(6_000_000, 2_200_000, 3, VERIFIER_MINIMUM_TOKENS),
        5_900_000,
        "ceiling-bound at B0 geometry too: 3 x 2.2M exceeds the 6M share"
    );
    assert_eq!(
        pool_cap_tokens(6_000_000, 1_800_000, 3, VERIFIER_MINIMUM_TOKENS),
        5_400_000,
        "wall-bound raw arithmetic (pre-#608 B1 wall)"
    );
    assert_eq!(
        pool_cap_tokens(6_000_000, 0, 3, VERIFIER_MINIMUM_TOKENS),
        5_900_000,
        "unlimited wall leaves only the verifier carve"
    );
    assert_eq!(
        pool_cap_tokens(3_000_000, 1_800_000, 3, VERIFIER_MINIMUM_TOKENS),
        2_900_000,
        "ceiling-bound at frugal-sized geometry (raw arithmetic)"
    );
    assert_eq!(
        pool_cap_tokens(100_000, 1_800_000, 3, VERIFIER_MINIMUM_TOKENS),
        0,
        "ceiling at the verifier minimum leaves no pool"
    );
    assert_eq!(
        pool_cap_tokens(50_000, 1_800_000, 3, VERIFIER_MINIMUM_TOKENS),
        0
    );
    assert_eq!(
        pool_cap_tokens(150_000, 0, 3, VERIFIER_MINIMUM_TOKENS),
        50_000
    );
}

#[test]
fn finder_pool_counter_and_c_lite_floors() {
    // Wall 400k, 3 lanes: C-lite floor is 25% of wall per lane.
    // Lanes register their floors at launch (mod.rs wiring).
    let pool = FinderPool::new(300_000, 400_000, 3);
    pool.register_lane(0);
    pool.register_lane(1);
    pool.register_lane(2);
    assert_eq!(pool.cap(), 300_000);
    assert_eq!(pool.spent(), 0);
    assert_eq!(
        pool.borrowable_for(0),
        100_000,
        "own floor stays borrowable; the other two are held back"
    );
    pool.add_spent(260_000);
    assert_eq!(pool.spent(), 260_000);
    assert_eq!(
        pool.borrowable_for(0),
        0,
        "borrowable saturates at zero, never underflows"
    );
    pool.release_lane(1);
    assert_eq!(pool.floors_held(), 200_000);
    pool.release_lane(1);
    assert_eq!(
        pool.floors_held(),
        200_000,
        "release is idempotent: a double release frees one floor once"
    );
    pool.release_lane(0);
    pool.release_lane(2);
    assert_eq!(pool.floors_held(), 0);
    assert_eq!(
        pool.borrowable_for(0),
        40_000,
        "with every floor released, borrowable is cap − spent"
    );
    // Unlimited wall: no per-lane floor is held back.
    let unwalled = FinderPool::new(5_900_000, 0, 3);
    assert_eq!(unwalled.borrowable_for(0), 5_900_000);
    assert_eq!(unwalled.floors_held(), 0);
}

#[test]
fn finder_pool_spend_saturates_instead_of_wrapping() {
    // Counted tokens are provider-reported
    // and untrusted (usage.total_tokens rides verbatim), so
    // the shared counter must saturate like the lane-local
    // totals — a wrapping fetch-add would roll pooled spend
    // back near zero on a near-u64::MAX report and silently
    // disable the pool checks for the rest of the review.
    let pool = FinderPool::new(300_000, 400_000, 3);
    pool.add_spent(u64::MAX - 10);
    assert_eq!(pool.spent(), u64::MAX - 10);
    pool.add_spent(20);
    assert_eq!(
        pool.spent(),
        u64::MAX,
        "saturates at u64::MAX instead of wrapping to 10"
    );
    pool.add_spent(20);
    assert_eq!(pool.spent(), u64::MAX, "stays pinned at the ceiling");
}

#[test]
fn shared_usd_nudge_threshold_is_exact_without_a_token_cap() {
    let pool = FinderPool::new(0, 0, 3).with_usd_ceiling(Some(u64::MAX));
    pool.add_spent_usd(u64::MAX - u64::MAX / 4 - 1);
    assert!(!pool.usd_ceiling_near());
    pool.add_spent_usd(1);
    assert!(pool.usd_ceiling_near());
    assert!(!pool.usd_ceiling_exhausted());
    assert!(!FinderPool::new(0, 0, 3)
        .with_usd_ceiling(Some(0))
        .usd_ceiling_near());
}

#[test]
fn finder_pool_drain_line_at_zero_borrowable() {
    // A lane drains exactly when its
    // borrowable headroom hits zero — pooled spend drawn
    // down to the other undrained lanes' held floors
    // (100k each here). The lane's own floor is spendable
    // to the last token, and a sibling's release re-opens
    // headroom for the lanes still running.
    let pool = FinderPool::new(300_000, 400_000, 3);
    pool.register_lane(0);
    pool.register_lane(1);
    pool.register_lane(2);
    assert!(
        !pool.drained_for(0),
        "at zero spend every lane holds its floor"
    );
    pool.add_spent(99_999);
    assert!(
        !pool.drained_for(0),
        "one borrowable token short of the line"
    );
    pool.add_spent(1);
    assert!(
        pool.drained_for(0),
        "borrowable exhausted at the floor line"
    );
    assert!(pool.drained_for(1), "symmetric for a held sibling");
    pool.release_lane(1);
    assert!(
        !pool.drained_for(0),
        "a released sibling floor re-opens headroom"
    );
    assert_eq!(pool.borrowable_for(0), 100_000);
    // Unlimited wall: no floors are held, so the drain line
    // is the pool cap itself.
    let unwalled = FinderPool::new(5_900_000, 0, 3);
    unwalled.add_spent(5_899_999);
    assert!(!unwalled.drained_for(0));
    unwalled.add_spent(1);
    assert!(unwalled.drained_for(0), "spend at the cap drains the lane");
}

#[test]
fn floor_guard_registers_on_creation_and_releases_on_drop() {
    // The RAII guard is the release
    // mechanism on every lane exit — normal return and
    // catch-unwind panic both pass through drop, so the
    // panic-arm release is pinned here by construction
    // rather than by a manual release site in run_engine.
    let pool = FinderPool::new(300_000, 400_000, 3);
    assert_eq!(pool.floors_held(), 0);
    {
        let _guard = FloorGuard::new(&pool, 1);
        assert_eq!(
            pool.floors_held(),
            100_000,
            "guard registers the lane floor on creation"
        );
        assert_eq!(
            pool.borrowable_for(0),
            200_000,
            "another lane's borrowable excludes the guarded floor"
        );
    }
    assert_eq!(pool.floors_held(), 0, "guard releases on drop");
    assert_eq!(pool.borrowable_for(0), 300_000);
}

#[test]
fn finder_pool_floor_never_exceeds_own_borrowable_share() {
    // The floor is min(wall/4, cap/lanes), so
    // at zero spend borrowable_for never drops below the
    // lane's own floor — even when the ceiling (hence the
    // cap) sits far below the bucket wall.
    // Ceiling-below-wall geometry (cap 300k, wall 500k):
    let pool = FinderPool::new(300_000, 500_000, 3);
    pool.register_lane(0);
    pool.register_lane(1);
    pool.register_lane(2);
    assert_eq!(pool.floors_held(), 300_000, "3 floors capped at the cap");
    assert_eq!(
        pool.borrowable_for(0),
        100_000,
        "own floor (cap share) stays borrowable at zero spend"
    );
    // Tiny-cap geometry (ceiling 150k ⇒ cap 50k, wall 150k):
    let tiny = FinderPool::new(50_000, 150_000, 3);
    tiny.register_lane(0);
    tiny.register_lane(1);
    tiny.register_lane(2);
    assert_eq!(
        tiny.floors_held(),
        49_998,
        "floor = cap/3, integer division"
    );
    assert_eq!(
        tiny.borrowable_for(0),
        16_668,
        "borrowable saturates at the own-floor share, never below it"
    );
}

#[tokio::test]
async fn pool_drain_stop_labels_pool_and_preserves_run() {
    // Supersedes the advisory pin at this
    // geometry): ceiling 400k makes P = min(400_000 −
    // 100_000, 400_000 × 3) = 300_000 (the wall term uses the
    // ceiling-clamped effective wall, 400k, not the raw 500k
    // bucket wall). The correctness lane's 260k first
    // response crosses the 75% nudge line and, with sibling
    // floors held, exhausts its borrowable headroom; if the
    // siblings have already released, its scripted second
    // response takes pooled spend past P itself — either
    // way a round-boundary check drain-stops it with the
    // distinct `pool` break. Which round stops it (and
    // which siblings pool-break at round 0) is therefore
    // interleaving-dependent; the label, the pooled total
    // (260k, or 310k counting the second scripted response
    // whether spent in-loop or consumed by the forced
    // final), and run completion are not.
    let root = tempdir("loop-pool-nudge");
    let mut h = harness(&root).await;
    set_small_review_ceiling(&mut h, 400_000);
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response_with_usage("c1", "search", r#"{"pattern":"alpha"}"#, 260_000),
            tool_response_with_usage("c2", "search", r#"{"pattern":"beta"}"#, 50_000),
            json_response(FINDING_JSON),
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
    let (result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("drain-stop run completes");
    let _review = result.review.expect("review publishes past the drain-stop");
    assert!(
        capture
            .finder_lane_loop_stats
            .iter()
            .any(|row| row.break_reason == CaptureLoopBreakReason::Pool),
        "at least one lane ends on the pool drain-stop, distinctly labelled"
    );
    for row in &capture.finder_lane_loop_stats {
        assert!(
            matches!(
                row.break_reason,
                CaptureLoopBreakReason::Pool | CaptureLoopBreakReason::Clean
            ),
            "lane {} break must be pool or clean, never its token wall: {:?}",
            row.lane,
            row.break_reason
        );
    }
    assert!(
        matches!(capture.pooled_finder_tokens, 260_000 | 310_000),
        "pooled spend is the hot lane's scripted spend (260k drained at \
         round 1, 310k once the second response is spent or consumed by \
         the forced final): {}",
        capture.pooled_finder_tokens
    );
}

#[tokio::test]
async fn pool_drain_stop_bounds_pooled_spend_in_flight_and_final() {
    // Ceiling 400k → P = 300_000, floors
    // 100k, effective wall 400k. Every lane scripts a 350k
    // first response: a lane may land that one in-flight
    // response (its round-0 check passes before pooled
    // spend closes over it), but any later round-start
    // check faces borrowable zero — pooled ≥ 350k already
    // exceeds P − Σ floors for every holder state — and
    // drain-stops into the forced final. Per-lane countable
    // spend is thus at most one in-loop scripted response
    // plus one forced-final response (token-bearing here,
    // 10k), keeping pooled spend
    // within `P + one in-flight and one forced-final
    // response per lane`. Which lanes land their first
    // response in-loop is interleaving-dependent (a lane
    // drained at round 0 consumes its 350k scripted
    // response in the forced final instead: 350k either
    // way, vs 360k for in-loop-plus-final); the bound, the
    // distinct `pool` label, and finding survival are not.
    let root = tempdir("loop-pool-drain-bound");
    let mut h = harness(&root).await;
    set_small_review_ceiling(&mut h, 400_000);
    let prep = prep_for(&h).await;
    let finding_with_usage = |tokens: u64| {
        let mut response = json_response(FINDING_JSON);
        response.usage = Some(TokenUsage {
            prompt_tokens: Some(tokens),
            completion_tokens: Some(0),
            total_tokens: Some(tokens),
            input_uncached: None,
            cache_read: None,
            cache_write: None,
            output_visible: None,
            reasoning: None,
            reported_charged_micro_usd: None,
            upstream_micro_usd: None,
            is_byok: None,
            legs_complete: false,
            ..Default::default()
        });
        response
    };
    let lane_script = || {
        vec![
            tool_response_with_usage("c1", "search", r#"{"pattern":"alpha"}"#, 350_000),
            finding_with_usage(10_000),
            finding_with_usage(10_000),
        ]
    };
    let client = FakeClient::laned(
        lane_script(),
        lane_script(),
        lane_script(),
        vec![verifier_confirmed()],
    );
    let budgets = LoopBudgets {
        max_rounds: 16,
        max_tokens: 500_000,
        max_prompt_tokens: 0,
        ..LoopBudgets::default()
    };
    let (result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("drain-bound run completes");
    let review = result.review.expect("review");
    assert!(
        !review.findings.is_empty(),
        "forced-final salvage keeps findings past the drain-stop"
    );
    // Per-lane countable total is 350k (drained at round 0,
    // scripted response consumed by the forced final) or
    // 360k (350k in-loop + 10k token-bearing forced final);
    // the first lane in poll order always lands its in-loop
    // response, so the pooled total sits in [1.06M, 1.08M] —
    // above the in-loop-only ceiling of 3 × 350k exactly
    // when a token-bearing forced final is counted (gen-3).
    assert!(
        (1_060_000..=1_080_000).contains(&capture.pooled_finder_tokens),
        "pooled spend reflects one in-loop plus one forced-final response \
         per lane at the scripted sizes: {}",
        capture.pooled_finder_tokens
    );
    assert!(
        capture.pooled_finder_tokens <= 300_000 + 3 * (350_000 + 10_000),
        "pooled spend within P + one in-flight and one forced-final \
         response per lane: {}",
        capture.pooled_finder_tokens
    );
    assert!(
        capture
            .finder_lane_loop_stats
            .iter()
            .any(|row| row.break_reason == CaptureLoopBreakReason::Pool),
        "at least one lane ends on the pool drain-stop"
    );
    for row in &capture.finder_lane_loop_stats {
        assert!(
            matches!(
                row.break_reason,
                CaptureLoopBreakReason::Pool | CaptureLoopBreakReason::Clean
            ),
            "lane {} must not end on its token wall here: {:?}",
            row.lane,
            row.break_reason
        );
    }
}

#[tokio::test]
async fn pool_nudge_silent_below_three_quarters_of_pool() {
    // Below 75% of the pool no lane records
    // a pool nudge (same geometry as the firing pin).
    let root = tempdir("loop-pool-nudge-quiet");
    let mut h = harness(&root).await;
    set_small_review_ceiling(&mut h, 400_000);
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response_with_usage("c1", "search", r#"{"pattern":"alpha"}"#, 100_000),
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
    let (result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("quiet pool run completes");
    let review = result.review.expect("review");
    assert_eq!(review.findings.len(), 1);
    assert!(
        capture
            .finder_lane_loop_stats
            .iter()
            .all(|row| !row.pool_nudge_fired),
        "no lane nudges below 75% of the pool"
    );
    assert_eq!(capture.pooled_finder_tokens, 100_000);
}

fn set_usd_ceiling(h: &mut Harness, usd_ceiling_micro: u64, rates: UsdRates) {
    h.cfg.apply_usd_posture(
        Some(usd_ceiling_micro),
        [
            ("fake-model".to_string(), rates.clone()),
            ("fake-verifier".to_string(), rates),
        ]
        .into(),
        false,
    );
}

#[tokio::test]
async fn pool_nudge_fires_once_per_lane() {
    // The pool nudge is one-shot per lane.
    // S3 geometry (the 400k geometry of the original pin now
    // drain-stops before any nudge can repeat): ceiling 6M
    // makes P = min(5.9M, 500k × 3) = 1.5M with 125k floors
    // — the recommended inert shape where the cap equals
    // the summed lane walls. All lanes script 400k round-0
    // responses, crossing the 75% nudge line (1.125M)
    // pooled, while the scripted pooled maximum (1.24M)
    // stays below the drain line (borrowable zero at pooled
    // 1.25M with all floors held), so lanes keep running
    // clean and every later round-start check still sees
    // the crossed pool. Without the one-shot guard each
    // check would push another nudge message into the
    // history; assert no single recorded request carries
    // more than one marker, at least one lane nudged (the
    // last round-0 finisher necessarily observes the full
    // crossing at its round-1 check), and no lane ends on
    // the pool at this inert geometry.
    let root = tempdir("loop-pool-nudge-once");
    let mut h = harness(&root).await;
    set_small_review_ceiling(&mut h, 6_000_000);
    let prep = prep_for(&h).await;
    let sibling_script = || {
        vec![
            tool_response_with_usage("c1", "search", r#"{"pattern":"alpha"}"#, 400_000),
            tool_response_with_usage("c2", "search", r#"{"pattern":"beta"}"#, 10_000),
        ]
    };
    let client = FakeClient::laned(
        vec![
            tool_response_with_usage("c1", "search", r#"{"pattern":"alpha"}"#, 400_000),
            tool_response_with_usage("c2", "search", r#"{"pattern":"beta"}"#, 10_000),
            tool_response_with_usage("c3", "search", r#"{"pattern":"gamma"}"#, 10_000),
            json_response(FINDING_JSON),
        ],
        sibling_script(),
        sibling_script(),
        vec![verifier_confirmed()],
    );
    let budgets = LoopBudgets {
        max_rounds: 16,
        max_tokens: 500_000,
        max_prompt_tokens: 0,
        ..LoopBudgets::default()
    };
    let (result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("one-shot nudge run completes");
    let review = result.review.expect("review");
    assert_eq!(review.findings.len(), 1);
    assert!(
        capture
            .finder_lane_loop_stats
            .iter()
            .any(|row| row.pool_nudge_fired),
        "at least one lane observes the pooled crossing and nudges"
    );
    assert!(
        capture
            .finder_lane_loop_stats
            .iter()
            .all(|row| row.break_reason == CaptureLoopBreakReason::Clean),
        "below the drain line every lane still ends clean at this geometry"
    );
    assert_eq!(
        capture.pooled_finder_tokens, 1_240_000,
        "scripted pooled spend lands between the nudge line and the drain line"
    );
    let requests = client.requests.lock().expect("lock");
    let marker = "shared review token pool";
    let max_per_request = requests
        .iter()
        .map(|r| {
            r.messages
                .iter()
                .map(|m| {
                    m.content
                        .as_deref()
                        .map(|c| c.matches(marker).count())
                        .unwrap_or(0)
                })
                .sum::<usize>()
        })
        .max()
        .unwrap_or(0);
    assert_eq!(
        max_per_request, 1,
        "pool nudge is one-shot per lane: no request history carries it twice"
    );
}

#[tokio::test]
async fn pool_disabled_at_zero_ceiling_never_nudges() {
    // Ceiling 0 disables the pool at the
    // launch site. The spend geometry DISCRIMINATES: pooled
    // 1.2M crosses 75% of the would-be wall-bound cap
    // (500k × 3 = 1.5M, threshold 1.125M), so a regression
    // that built the pool at ceiling 0 would record a nudge
    // on the last lane to check — this pin would catch it.
    let root = tempdir("loop-pool-disabled");
    let mut h = harness(&root).await;
    set_small_review_ceiling(&mut h, 0);
    let prep = prep_for(&h).await;
    let lane_script = || {
        vec![
            tool_response_with_usage("c1", "search", r#"{"pattern":"alpha"}"#, 400_000),
            json_response(FINDING_JSON),
        ]
    };
    let client = FakeClient::laned(
        lane_script(),
        lane_script(),
        lane_script(),
        vec![verifier_confirmed()],
    );
    let budgets = LoopBudgets {
        max_rounds: 16,
        max_tokens: 500_000,
        max_prompt_tokens: 0,
        ..LoopBudgets::default()
    };
    let (result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("ceiling-off run completes");
    let review = result.review.expect("review");
    assert_eq!(review.findings.len(), 1);
    assert_eq!(capture.pooled_finder_tokens, 1_200_000);
    assert!(
        capture
            .finder_lane_loop_stats
            .iter()
            .all(|row| !row.pool_nudge_fired),
        "disabled pool never nudges, even past the would-be threshold"
    );
}

#[tokio::test]
async fn cached_input_reaches_bucket_wall_without_a_max_rate_usd_clamp() {
    let root = tempdir("loop-cached-usd");
    let mut h = harness(&root).await;
    set_usd_ceiling(
        &mut h,
        1_500_000,
        usd824_card(300_000_000, 6_000_000, 1_200_000_000),
    );
    let prep = prep_for(&h).await;
    let mut budgets = LoopBudgets::tiered(5, 250);
    // Synthetic prompt_tokens (1.3M) model cumulative cached-input billing,
    // not a 128k context-window prompt.
    budgets.max_prompt_tokens = 0;
    // The first round alone exceeds the 1.25M tokens that $1.50 would buy as output.
    let mut first = tool_response("c1", "search", r#"{"pattern":"alpha"}"#);
    first.usage = Some(full824_usage(100_000, 1_200_000, 0, 0, 0));
    let mut second = tool_response("c2", "search", r#"{"pattern":"beta"}"#);
    second.usage = Some(full824_usage(100_000, 790_000, 0, 0, 0));
    let mut last = json_response(FINDING_JSON);
    last.usage = Some(full824_usage(0, 9_000, 0, 1_000, 0));
    let mut sibling = json_response(r#"{"findings":[]}"#);
    sibling.usage = Some(full824_usage(100_000, 900_000, 0, 0, 0));
    let mut verifier = verifier_confirmed();
    verifier.usage = Some(full824_usage(1_000, 0, 0, 100, 0));
    let client = SynthUsageClient {
        inner: FakeClient::laned(
            vec![first, second, last],
            vec![sibling.clone()],
            vec![sibling],
            vec![verifier],
        ),
        synth_usage: full824_usage(1_000, 0, 0, 100, 0),
    };
    let (result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("cached-input run");
    assert_eq!(result.review.expect("review").findings.len(), 1);
    assert_eq!(capture.bucket_token_wall, 2_200_000);
    assert_eq!(
        capture.pooled_finder_tokens,
        capture.bucket_token_wall + 2_000_000
    );
    assert_eq!(result.meta.degraded_reason, None);
    assert_eq!(result.meta.finder_usd_micro, Some(143_994));
    assert_eq!(capture.pooled_judged_micro_usd, 144_834);
    assert!(capture.pooled_judged_micro_usd < capture.review_usd_ceiling_micro);
    assert_eq!(capture.finder_lane_loop_stats[0].rounds_run, 3);
    assert!(capture
        .finder_lane_loop_stats
        .iter()
        .all(|row| row.break_reason == CaptureLoopBreakReason::Clean && !row.pool_nudge_fired));
}

#[tokio::test]
async fn shared_usd_nudge_fires_at_three_quarters_with_token_headroom() {
    let root = tempdir("loop-pool-usd");
    let mut h = harness(&root).await;
    set_usd_ceiling(&mut h, 200, usd824_card(1_000_000, 0, 1_000_000));
    let prep = prep_for(&h).await;
    let lane_script = || {
        vec![
            tool_response_with_usage("c1", "search", r#"{"pattern":"alpha"}"#, 50_000),
            json_response(FINDING_JSON),
        ]
    };
    let client = FakeClient::laned(
        lane_script(),
        lane_script(),
        lane_script(),
        vec![verifier_confirmed()],
    );
    let budgets = LoopBudgets {
        max_rounds: 16,
        max_tokens: 500_000,
        max_prompt_tokens: 0,
        ..LoopBudgets::default()
    };
    let (result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("shared USD nudge run completes");
    let review = result.review.expect("review");
    assert_eq!(review.findings.len(), 1);
    assert_eq!(capture.pooled_finder_tokens, 150_000);
    assert_eq!(capture.pooled_judged_micro_usd, 150);
    assert!(
        capture
            .finder_lane_loop_stats
            .iter()
            .any(|row| row.pool_nudge_fired),
        "75% of the USD ceiling triggers a warning at only 10% of the token pool"
    );
    assert!(client
        .requests
        .lock()
        .expect("lock")
        .iter()
        .any(|request| request.messages.iter().any(|message| message
            .content
            .as_deref()
            .is_some_and(|text| text.contains("shared review USD budget")))));
}

#[tokio::test]
async fn shared_pool_usd_ceiling_stops_parallel_lanes_in_loop() {
    // Only pooled spend crosses the ceiling. Each lane spends 150 µUSD in its first round.
    let root = tempdir("loop-pool-usd-stop");
    let mut h = harness(&root).await;
    set_usd_ceiling(&mut h, 200, usd824_card(1_000_000, 0, 1_000_000));
    let prep = prep_for(&h).await;
    let lane_script = || {
        vec![
            tool_response_with_usage("c1", "search", r#"{"pattern":"alpha"}"#, 150_000),
            json_response(FINDING_JSON),
        ]
    };
    let client = FakeClient::laned(
        lane_script(),
        lane_script(),
        lane_script(),
        vec![verifier_confirmed()],
    );
    let budgets = LoopBudgets {
        max_rounds: 16,
        max_tokens: 500_000,
        max_prompt_tokens: 0,
        ..LoopBudgets::default()
    };
    let (result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("shared USD ceiling stop completes via forced-final");
    let review = result.review.expect("review");
    assert_eq!(review.findings.len(), 1);
    assert!(
        capture
            .finder_lane_loop_stats
            .iter()
            .any(|row| row.break_reason == CaptureLoopBreakReason::Pool),
        "crossing the shared USD ceiling breaks lanes on Pool: {:?}",
        capture.finder_lane_loop_stats
    );
    assert!(
        result
            .meta
            .degraded_reason
            .as_deref()
            .unwrap_or("")
            .contains("shared review USD ceiling reached"),
        "degraded reason names the shared USD ceiling: {:?}",
        result.meta.degraded_reason
    );
}
