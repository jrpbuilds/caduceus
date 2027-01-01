use super::*;

#[tokio::test]
async fn duplicate_tool_call_breaks_to_forced_final() {
    // Supersedes the single-strike break: the
    // identical action+observation repeating with zero
    // evidence growth earns a strike per repeat round and
    // breaks to the forced-final pass at the second strike.
    // Repeat rounds execute — the observation must be served
    // before the pair can be judged — so all three reads run.
    let root = tempdir("loop-dup-break");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response("c1", "read_file", r#"{"path":"src/main.rs"}"#),
            tool_response("c2", "read_file", r#"{"path":"src/main.rs"}"#),
            tool_response("c3", "read_file", r#"{"path":"src/main.rs"}"#),
            json_response(FINDING_JSON),
        ],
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
    .expect("duplicate break completes via the final pass");
    let review = result.review.expect("review");
    assert!(
        review.summary.contains("Incomplete review"),
        "duplicate break must surface the degraded final pass"
    );
    assert!(
        review
            .summary
            .contains("repeated tool calls with no progress"),
        "degraded reason must name the no-progress break: {}",
        review.summary
    );
    assert_eq!(
        review.findings.len(),
        1,
        "findings survive the duplicate break"
    );
    assert_eq!(
        result.meta.tool_calls, 3,
        "first serve plus two struck repeats execute"
    );
    // The first strike delivers the stall scaffold with the
    // lane inventory before the break.
    let lane_requests = correctness_lane_requests(&client);
    assert!(
        lane_requests.iter().any(|r| r.messages.iter().any(|m| {
            m.content.as_deref().is_some_and(|c| {
                c.contains("Repeated tool calls produced no new evidence")
                    && c.contains("files read: src/main.rs")
                    && c.contains("Repeated: read_file:src/main.rs")
            })
        })),
        "stall scaffold names the repeated action and inventory after the first strike"
    );
}

#[tokio::test]
async fn evidence_growth_resets_no_progress_strikes() {
    // A zero-growth repeat earns a strike, a round
    // growing evidence (a search with hits) resets it, and a
    // further repeat of the original pair — now with growth
    // since it last occurred — resets again instead of
    // breaking. The lane then emits cleanly.
    let root = tempdir("loop-growth-reset");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response("c1", "read_file", r#"{"path":"src/main.rs"}"#),
            tool_response("c2", "read_file", r#"{"path":"src/main.rs"}"#),
            tool_response("c3", "search", r#"{"pattern":"println"}"#),
            tool_response("c4", "read_file", r#"{"path":"src/main.rs"}"#),
            json_response(FINDING_JSON),
        ],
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
    .expect("growth-reset lane completes cleanly");
    let review = result.review.expect("review");
    assert!(
        !review.summary.contains("Incomplete review"),
        "evidence growth must reset strikes, not degrade: {}",
        review.summary
    );
    assert_eq!(review.findings.len(), 1);
    assert_eq!(result.meta.tool_calls, 4);
}

#[tokio::test]
async fn alternating_zero_growth_repeats_break() {
    // Zero-growth cell: A/B/A reads of two files.
    // The first cycle legitimately grows evidence (each file
    // served first time), but by the third round the evidence
    // set has stopped growing while pairs keep repeating:
    // B's second occurrence is the first zero-growth strike
    // and A's third is the second — break to the forced-final
    // pass with findings preserved.
    let root = tempdir("loop-alternating-stuck");
    let h = harness_with_big_files(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response("c1", "read_file", r#"{"path":"src/big0.txt"}"#),
            tool_response("c2", "read_file", r#"{"path":"src/big1.txt"}"#),
            tool_response("c3", "read_file", r#"{"path":"src/big0.txt"}"#),
            tool_response("c4", "read_file", r#"{"path":"src/big1.txt"}"#),
            tool_response("c5", "read_file", r#"{"path":"src/big0.txt"}"#),
            json_response(FINDING_JSON),
        ],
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
    .expect("alternating stuck lane completes via the final pass");
    let review = result.review.expect("review");
    assert!(
        review
            .summary
            .contains("repeated tool calls with no progress"),
        "alternating zero-growth repeats must break: {}",
        review.summary
    );
    assert_eq!(review.findings.len(), 1, "findings survive the break");
    assert_eq!(result.meta.tool_calls, 5);
}

#[tokio::test]
async fn alternating_with_growth_survives() {
    // Growth cell: the same A/B pattern survives
    // when each repeat follows new evidence (distinct searches
    // with hits) — the pair repeats are progress, not stuck.
    let root = tempdir("loop-alternating-growth");
    let h = harness_with_big_files(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response("c1", "read_file", r#"{"path":"src/big0.txt"}"#),
            tool_response("c2", "read_file", r#"{"path":"src/big1.txt"}"#),
            tool_response("c3", "search", r#"{"pattern":"line 7 of big file 0"}"#),
            tool_response("c4", "read_file", r#"{"path":"src/big0.txt"}"#),
            tool_response("c5", "search", r#"{"pattern":"line 8 of big file 1"}"#),
            tool_response("c6", "read_file", r#"{"path":"src/big1.txt"}"#),
            json_response(FINDING_JSON),
        ],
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
    .expect("alternating-with-growth lane completes cleanly");
    let review = result.review.expect("review");
    assert!(
        !review.summary.contains("Incomplete review"),
        "alternating repeats with growth must not degrade: {}",
        review.summary
    );
    assert_eq!(review.findings.len(), 1);
    assert_eq!(result.meta.tool_calls, 6);
}

#[tokio::test]
async fn growth_interleaved_rereads_complete_cleanly() {
    // Live shape (2026-12-18 taps): re-reads of one file
    // interleaved with new searches are a progressing lane,
    // not farming — every repeat here follows new evidence,
    // so no strike is earned and the zero-growth occurrence
    // counter never advances. The lane emits cleanly; a lane
    // that truly spins still breaks on strikes (see
    // loop_stats_second_strike_breaks) or the token ceiling.
    let root = tempdir("loop-farming");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response("c1", "read_file", r#"{"path":"src/main.rs"}"#),
            tool_response("c2", "search", r#"{"pattern":"println"}"#),
            tool_response("c3", "read_file", r#"{"path":"src/main.rs"}"#),
            tool_response("c4", "search", r#"{"pattern":"fn main"}"#),
            tool_response("c5", "read_file", r#"{"path":"src/main.rs"}"#),
            tool_response("c6", "search", r#"{"pattern":"world"}"#),
            tool_response("c7", "read_file", r#"{"path":"src/main.rs"}"#),
            json_response(FINDING_JSON),
        ],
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
    .expect("growth-interleaved lane completes cleanly");
    let review = result.review.expect("review");
    assert!(
        !review
            .summary
            .contains("repeated tool calls with no progress"),
        "growth-interleaved re-reads must not trip the detector: {}",
        review.summary
    );
    assert_eq!(review.findings.len(), 1);
    assert_eq!(result.meta.tool_calls, 7);
}

#[tokio::test]
async fn reread_after_append_only_shaping_counts_as_repeat() {
    // Under append-only shaping: six distinct reads
    // fill the retained window, but append-only shaping
    // never rewrites the first big0 serve (kept verbatim at
    // its append) — re-issuing that identical read is a
    // zero-growth repeat earning one strike (below the
    // limit), so the lane still emits cleanly instead of
    // breaking. (Baseline excused it as a diet recovery.)
    let root = tempdir("loop-diet-recovery");
    let h = harness_with_big_files(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response("c1", "read_file", r#"{"path":"src/big0.txt"}"#),
            tool_response("c2", "read_file", r#"{"path":"src/big1.txt"}"#),
            tool_response("c3", "read_file", r#"{"path":"src/big2.txt"}"#),
            tool_response("c4", "read_file", r#"{"path":"src/big3.txt"}"#),
            tool_response("c5", "read_file", r#"{"path":"src/big4.txt"}"#),
            tool_response("c6", "read_file", r#"{"path":"src/big5.txt"}"#),
            tool_response("c7", "read_file", r#"{"path":"src/big0.txt"}"#),
            json_response(FINDING_JSON),
        ],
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
    .expect("diet-recovery lane completes cleanly");
    let review = result.review.expect("review");
    assert!(
        !review.summary.contains("Incomplete review"),
        "re-read recovering a dieted result must not trip: {}",
        review.summary
    );
    assert_eq!(review.findings.len(), 1);
    assert_eq!(result.meta.tool_calls, 7);
}

/// AC2f: a clean lane still carries its stats row —
/// clean lanes are the calibration denominators, and rows
/// align 1:1 with the usage splits in lane order.
#[tokio::test]
async fn loop_stats_clean_lane_row_present() {
    let root = tempdir("loop-stats-clean");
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
    .expect("clean loop completes");
    assert_eq!(
        capture.finder_lane_loop_stats.len(),
        capture.finder_lane_usage_responses.len(),
        "stats align 1:1 with usage splits"
    );
    assert_eq!(
        capture.finder_lane_loop_stats.len(),
        3,
        "every launched lane has a stats row"
    );
    let stats = correctness_stats(&capture);
    assert_eq!(stats.break_reason, CaptureLoopBreakReason::Clean);
    assert!(!stats.final_pass_ran, "clean exit never enters B9");
    assert_eq!(stats.rounds_run, 1);
    assert_eq!(stats.executed_calls, 0);
    assert_eq!(
        stats.stall_nudge_outcome,
        CaptureStallNudgeOutcome::NotFired
    );
    assert_eq!(stats.first_repeat_round, None);
    assert_eq!(stats.final_pass_completion_tokens, None);
}

/// AC2a: round-2 bare repeat earns the first strike and
/// the stall nudge; the next round gathering new evidence
/// judges the nudge complied, and the lane emits cleanly.
#[tokio::test]
async fn loop_stats_repeat_then_comply() {
    let root = tempdir("loop-stats-comply");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response("c1", "read_file", r#"{"path":"src/main.rs"}"#),
            tool_response("c2", "read_file", r#"{"path":"src/main.rs"}"#),
            tool_response("c3", "search", r#"{"pattern":"println"}"#),
            tool_response("c4", "read_file", r#"{"path":"src/main.rs"}"#),
            json_response(FINDING_JSON),
        ],
        vec![],
        vec![],
        vec![verifier_confirmed()],
    );
    let (result, capture) = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs(&h.cfg, LoopBudgets::default()),
    )
    .await
    .expect("comply lane completes cleanly");
    assert_eq!(result.review.expect("review").findings.len(), 1);
    let stats = correctness_stats(&capture);
    assert_eq!(stats.break_reason, CaptureLoopBreakReason::Clean);
    assert_eq!(stats.first_repeat_round, Some(2));
    assert_eq!(stats.first_strike_round, Some(2));
    assert_eq!(stats.strikes_earned_total, 1);
    assert!(stats.stall_nudge_fired, "first strike fired the nudge");
    assert_eq!(
        stats.stall_nudge_outcome,
        CaptureStallNudgeOutcome::CompliedNewEvidence
    );
    assert_eq!(stats.repeat_events_total, 2);
    assert_eq!(stats.repeat_pairs_distinct, 1);
    assert_eq!(stats.max_pair_occurrences, 3);
    assert_eq!(stats.rounds_run, 5);
    assert_eq!(stats.executed_calls, 4);
    assert_eq!(stats.stubbed_calls, 0);
    assert_eq!(stats.evidence_keys_distinct, 2);
    assert_eq!(stats.paths_read_distinct, 1);
    assert_eq!(stats.searches_with_hits_distinct, 1);
    assert_eq!(stats.results_empty_or_error, 0);
    assert_eq!(stats.diet_excuses_taken, 0);
    assert!(!stats.final_pass_ran);
}

/// AC2b: repeating again right after the nudge earns
/// the second strike and breaks on the strikes clause; the
/// degraded string stays byte-identical to the pre-tap shape.
#[tokio::test]
async fn loop_stats_second_strike_breaks() {
    let root = tempdir("loop-stats-strikes");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response("c1", "read_file", r#"{"path":"src/main.rs"}"#),
            tool_response("c2", "read_file", r#"{"path":"src/main.rs"}"#),
            tool_response("c3", "read_file", r#"{"path":"src/main.rs"}"#),
            json_response(FINDING_JSON),
        ],
        vec![],
        vec![],
        vec![verifier_confirmed()],
    );
    let (result, capture) = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs(&h.cfg, LoopBudgets::default()),
    )
    .await
    .expect("struck lane completes via the final pass");
    assert_eq!(
        result.meta.degraded_reason.as_deref(),
        Some(
            "repeated tool calls with no progress; \
             findings emitted in a final pass"
        ),
        "degraded note byte-identical under the tap"
    );
    let stats = correctness_stats(&capture);
    assert_eq!(
        stats.break_reason,
        CaptureLoopBreakReason::NoProgressStrikes
    );
    assert_eq!(stats.first_strike_round, Some(2));
    assert_eq!(stats.strikes_earned_total, 2);
    assert_eq!(stats.first_repeat_round, Some(2));
    assert_eq!(
        stats.stall_nudge_outcome,
        CaptureStallNudgeOutcome::RepeatedAgain
    );
    assert_eq!(stats.rounds_run, 3);
    assert_eq!(stats.executed_calls, 3);
    assert_eq!(stats.repeat_events_total, 2);
    assert_eq!(stats.max_pair_occurrences, 3);
    assert!(stats.final_pass_ran);
    assert_eq!(stats.final_pass_completion_tokens, None);
}

/// Lifetime arm (D3): growth between repeats of one pair
/// earns no strikes and never advances the zero-growth cap,
/// but total non-excused occurrences still break at the
/// lifetime limit — growth-farming cannot confer immunity.
/// Live shape: a lane re-reading one hot file between reads
/// of new files must survive occ 4 (see the clean pin below)
/// yet still break at occ 8.
#[tokio::test]
async fn loop_stats_lifetime_occurrence_cap_breaks() {
    let root = tempdir("loop-stats-lifetime");
    let h = harness_with_big_files(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response("c1", "read_file", r#"{"path":"src/main.rs"}"#),
            tool_response("c2", "read_file", r#"{"path":"src/big0.txt"}"#),
            tool_response("c3", "read_file", r#"{"path":"src/main.rs"}"#),
            tool_response("c4", "read_file", r#"{"path":"src/big1.txt"}"#),
            tool_response("c5", "read_file", r#"{"path":"src/main.rs"}"#),
            tool_response("c6", "read_file", r#"{"path":"src/big2.txt"}"#),
            tool_response("c7", "read_file", r#"{"path":"src/main.rs"}"#),
            tool_response("c8", "read_file", r#"{"path":"src/big3.txt"}"#),
            tool_response("c9", "read_file", r#"{"path":"src/main.rs"}"#),
            tool_response("c10", "read_file", r#"{"path":"src/big4.txt"}"#),
            tool_response("c11", "read_file", r#"{"path":"src/main.rs"}"#),
            tool_response("c12", "read_file", r#"{"path":"src/big5.txt"}"#),
            tool_response("c13", "read_file", r#"{"path":"src/main.rs"}"#),
            tool_response("c14", "read_file", r#"{"path":"src/big0.txt"}"#),
            tool_response("c15", "read_file", r#"{"path":"src/main.rs"}"#),
            json_response(FINDING_JSON),
        ],
        vec![],
        vec![],
        vec![verifier_confirmed()],
    );
    let (result, capture) = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs(&h.cfg, LoopBudgets::default()),
    )
    .await
    .expect("lifetime-capped lane completes via the final pass");
    assert_eq!(result.review.expect("review").findings.len(), 1);
    let stats = correctness_stats(&capture);
    assert_eq!(
        stats.break_reason,
        CaptureLoopBreakReason::NoProgressOccurrence
    );
    // The breaking 8th main.rs read follows a big0 re-serve
    // (no new evidence since round 13 either way — diet-
    // excused under baseline eviction, a with-growth repeat
    // under append-only shaping), so it earns the
    // lane's only strike on its way out — the lifetime arm,
    // not strikes, is what breaks it.
    assert_eq!(stats.strikes_earned_total, 1);
    assert_eq!(stats.first_strike_round, Some(15));
    assert!(!stats.stall_nudge_fired, "break round never nudges");
    assert_eq!(stats.repeat_events_total, 8);
    assert_eq!(stats.repeat_pairs_distinct, 2);
    assert_eq!(stats.max_pair_occurrences, 8);
    assert_eq!(stats.rounds_run, 15);
    assert_eq!(stats.executed_calls, 15);
    assert_eq!(stats.evidence_keys_distinct, 7);
    assert_eq!(stats.paths_read_distinct, 7);
    assert!(stats.final_pass_ran);
}

/// Growth between repeats of one pair: every repeat follows
/// new evidence, so no strike is earned and the zero-growth
/// occurrence counter never advances — the lane completes
/// clean below the lifetime cap. (Was the occurrence-cap
/// pin; live taps showed that cap breaking
/// evidence-growing lanes at occ 4, rounds 6–10.)
#[tokio::test]
async fn loop_stats_growth_repeats_skip_occurrence_cap() {
    let root = tempdir("loop-stats-occurrence");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response("c1", "read_file", r#"{"path":"src/main.rs"}"#),
            tool_response("c2", "search", r#"{"pattern":"println"}"#),
            tool_response("c3", "read_file", r#"{"path":"src/main.rs"}"#),
            tool_response("c4", "search", r#"{"pattern":"fn main"}"#),
            tool_response("c5", "read_file", r#"{"path":"src/main.rs"}"#),
            tool_response("c6", "search", r#"{"pattern":"world"}"#),
            tool_response("c7", "read_file", r#"{"path":"src/main.rs"}"#),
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
    .expect("growth-interleaved lane completes cleanly");
    let stats = correctness_stats(&capture);
    assert_eq!(stats.break_reason, CaptureLoopBreakReason::Clean);
    assert_eq!(stats.strikes_earned_total, 0, "growth reset every strike");
    assert_eq!(stats.first_strike_round, None);
    assert!(!stats.stall_nudge_fired, "no strike, no nudge");
    assert_eq!(
        stats.stall_nudge_outcome,
        CaptureStallNudgeOutcome::NotFired
    );
    assert_eq!(stats.repeat_events_total, 3);
    assert_eq!(stats.repeat_pairs_distinct, 1);
    assert_eq!(stats.max_pair_occurrences, 4);
    assert_eq!(stats.rounds_run, 8);
    assert_eq!(stats.executed_calls, 7);
    assert_eq!(stats.evidence_keys_distinct, 4);
    assert_eq!(stats.searches_with_hits_distinct, 3);
    assert!(!stats.final_pass_ran);
}

/// D6 deferred (gen-1): unsupported range args must not
/// register distinct evidence — execution ignores them
/// (schemas advertise no range parameters), so keying on
/// them would count identical serves as fresh ground and
/// reset strikes falsely. Range-aware keys land only when
/// the tools honour ranges.
#[tokio::test]
async fn loop_stats_unsupported_range_args_register_no_evidence() {
    let root = tempdir("loop-stats-range-evidence");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response(
                "c1",
                "read_file",
                r#"{"path":"src/main.rs","start":1,"end":40}"#,
            ),
            tool_response(
                "c2",
                "read_file",
                r#"{"path":"src/main.rs","start":41,"end":80}"#,
            ),
            tool_response(
                "c3",
                "read_file",
                r#"{"path":"src/main.rs","start":1,"end":40}"#,
            ),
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
    .expect("range-reading lane completes cleanly");
    let stats = correctness_stats(&capture);
    assert_eq!(stats.break_reason, CaptureLoopBreakReason::Clean);
    assert_eq!(
        stats.evidence_keys_distinct, 1,
        "ignored range args register no distinct evidence"
    );
    assert_eq!(stats.paths_read_distinct, 1);
}

#[tokio::test]
async fn ranged_read_windows_count_as_new_evidence() {
    let root = tempdir("loop-ranged-windows");
    let h = harness_with_big_files(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response(
                "c1",
                "read_file",
                r#"{"path":"src/big0.txt","start_line":1,"end_line":400}"#,
            ),
            tool_response(
                "c2",
                "read_file",
                r#"{"path":"src/big0.txt","start_line":401,"end_line":800}"#,
            ),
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
    .expect("ranged windows complete cleanly");
    let stats = correctness_stats(&capture);
    assert_eq!(stats.break_reason, CaptureLoopBreakReason::Clean);
    assert_eq!(
        stats.strikes_earned_total, 0,
        "distinct windows must not look like a duplicate-read stall"
    );
    assert!(!stats.stall_nudge_fired);
    assert_eq!(stats.evidence_keys_distinct, 2);
    assert_eq!(
        stats.paths_read_distinct, 1,
        "windows of one file stay file-canonical in paths_read"
    );
}

/// D7 multi-call cell: observations are canonicalised
/// before sorting, so the same two calls re-emitted in a
/// different order with reordered argument keys still match
/// as one pair and break on strikes.
#[tokio::test]
async fn reformatted_multicall_round_still_matches() {
    fn two_searches(
        first_id: &str,
        first_args: &str,
        second_id: &str,
        second_args: &str,
    ) -> ChatResponse {
        ChatResponse {
            content: None,
            raw_message: None,
            tool_calls: vec![
                ToolCall {
                    id: first_id.to_string(),
                    name: "search".to_string(),
                    arguments: first_args.to_string(),
                },
                ToolCall {
                    id: second_id.to_string(),
                    name: "search".to_string(),
                    arguments: second_args.to_string(),
                },
            ],
            usage: None,
            model: "fake-model".to_string(),
            finish_reason: Some("tool_calls".to_string()),
            http_attempts: 0,
            retry_sleep_ms: 0,
        }
    }
    let root = tempdir("loop-reformatted-multicall");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            two_searches(
                "c1",
                r#"{"pattern":"println","path":"src"}"#,
                "c2",
                r#"{"pattern":"fn main","path":"src"}"#,
            ),
            two_searches(
                "c3",
                r#"{"path":"src", "pattern":"fn main"}"#,
                "c4",
                r#"{"path":"src", "pattern":"println"}"#,
            ),
            two_searches(
                "c5",
                r#"{ "pattern" : "println" , "path" : "src" }"#,
                "c6",
                r#"{ "pattern" : "fn main" , "path" : "src" }"#,
            ),
            json_response(FINDING_JSON),
        ],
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
    .expect("reformatted multicall completes via the final pass");
    let review = result.review.expect("review");
    assert!(
        review
            .summary
            .contains("repeated tool calls with no progress"),
        "reordered multicall repeats must still break: {}",
        review.summary
    );
    assert_eq!(review.findings.len(), 1, "findings survive the break");
}

/// D6 tap: a read truncated by the tool cap (1200-line file
/// over the 400-line serve cap) counts in
/// `results_truncated`, separating source-truncated
/// re-reads from hot-file re-checks.
#[tokio::test]
async fn loop_stats_truncated_results_counted() {
    let root = tempdir("loop-stats-truncated");
    let h = harness_with_big_files(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response("c1", "read_file", r#"{"path":"src/big0.txt"}"#),
            tool_response("c2", "read_file", r#"{"path":"src/main.rs"}"#),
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
    .expect("truncated-read lane completes cleanly");
    let stats = correctness_stats(&capture);
    assert_eq!(stats.break_reason, CaptureLoopBreakReason::Clean);
    assert_eq!(stats.results_truncated, 1);
    assert_eq!(stats.results_empty_or_error, 0);
}

/// D7: pair identity is canonical — the same call with
/// reordered keys / different spacing is the same pair, so
/// reformatted repeats still earn strikes and break.
#[tokio::test]
async fn reformatted_duplicate_breaks_to_forced_final() {
    let root = tempdir("loop-reformatted-dup");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response("c1", "search", r#"{"pattern":"println","path":"src"}"#),
            tool_response("c2", "search", r#"{"path":"src", "pattern":"println"}"#),
            tool_response(
                "c3",
                "search",
                r#"{ "pattern" : "println" , "path" : "src" }"#,
            ),
            json_response(FINDING_JSON),
        ],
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
    .expect("reformatted duplicate completes via the final pass");
    let review = result.review.expect("review");
    assert!(
        review
            .summary
            .contains("repeated tool calls with no progress"),
        "reformatted repeats must still break: {}",
        review.summary
    );
    assert_eq!(review.findings.len(), 1, "findings survive the break");
}

/// Zero-growth repeats of one pair, separated by evidence-free
/// new-pair rounds (empty searches) that reset the strike
/// count: strikes never reach the limit, so the
/// evidence-stagnation bound is what breaks the lane.
#[tokio::test]
async fn loop_stats_evidence_stagnation_interleaved_breaks() {
    // F2: zero-growth repeats separated by evidence-free
    // new-pair rounds (empty searches) reset the strike count
    // each time — the shape the zero-growth occurrence cap
    // used to backstop. The evidence-stagnation bound now
    // breaks it first: 6 consecutive rounds with no new
    // evidence (snapshot unchanged) end the lane at round 7.
    let root = tempdir("loop-stats-stagnation-interleaved");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response("c1", "read_file", r#"{"path":"src/main.rs"}"#),
            tool_response("c2", "read_file", r#"{"path":"src/main.rs"}"#),
            tool_response("c3", "search", r#"{"pattern":"zzz_absent_1"}"#),
            tool_response("c4", "read_file", r#"{"path":"src/main.rs"}"#),
            tool_response("c5", "search", r#"{"pattern":"zzz_absent_2"}"#),
            tool_response("c6", "read_file", r#"{"path":"src/main.rs"}"#),
            tool_response("c7", "search", r#"{"pattern":"zzz_absent_3"}"#),
            json_response(FINDING_JSON),
        ],
        vec![],
        vec![],
        vec![verifier_confirmed()],
    );
    let (result, capture) = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs(&h.cfg, LoopBudgets::default()),
    )
    .await
    .expect("stagnating lane completes via the final pass");
    assert_eq!(result.review.expect("review").findings.len(), 1);
    let stats = correctness_stats(&capture);
    assert_eq!(
        stats.break_reason,
        CaptureLoopBreakReason::NoProgressStagnation
    );
    assert_eq!(stats.strikes_earned_total, 3);
    assert_eq!(stats.repeat_events_total, 3);
    assert_eq!(stats.max_pair_occurrences, 4);
    assert_eq!(stats.rounds_run, 7);
    assert_eq!(stats.executed_calls, 7);
    assert!(stats.final_pass_ran);
}

/// Shape under append-only: cyclic re-reads are repeats-
/// with-growth (no strikes — and no diet excuse either:
/// append-only keeps their serves verbatim), but the
/// evidence snapshot stagnates, so the stagnation arm
/// breaks the lane at round 12 long before any interleaved
/// empty search matters. (Under eviction dieting the
/// counted recoveries advanced stagnation to a round-18
/// break.)
#[tokio::test]
async fn loop_stats_recovery_cycle_breaks_via_stagnation() {
    let root = tempdir("loop-stats-recovery-stagnation");
    let h = harness_with_big_files(&root).await;
    let prep = prep_for(&h).await;
    let mut script: Vec<ChatResponse> = Vec::new();
    let mut id = 0;
    for n in 0..6 {
        id += 1;
        script.push(tool_response(
            &format!("c{id}"),
            "read_file",
            &format!(r#"{{"path":"src/big{n}.txt"}}"#),
        ));
    }
    // Cycle-1 re-reads (rounds 7-12) add no new evidence:
    // six stagnant rounds break the lane at round 12,
    // landing forced-final on the findings response queued
    // right after (the empty search and further cycles of
    // the baseline script are never reached — that
    // precedence is the pin).
    for n in 0..6 {
        id += 1;
        script.push(tool_response(
            &format!("c{id}"),
            "read_file",
            &format!(r#"{{"path":"src/big{n}.txt"}}"#),
        ));
    }
    script.push(json_response(FINDING_JSON));
    let client = FakeClient::laned(script, vec![], vec![], vec![verifier_confirmed()]);
    let (result, capture) = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs(&h.cfg, LoopBudgets::default()),
    )
    .await
    .expect("recovery-stagnating lane completes via the final pass");
    assert_eq!(result.review.expect("review").findings.len(), 1);
    let stats = correctness_stats(&capture);
    assert_eq!(
        stats.break_reason,
        CaptureLoopBreakReason::NoProgressStagnation
    );
    assert_eq!(stats.rounds_run, 12);
    assert!(stats.final_pass_ran);
}

/// F2: rotating distinct-argument farming — every
/// round is a brand-new pair (distinct absent patterns), so
/// strikes and occurrence caps never see a repeat. The
/// evidence-stagnation bound breaks the lane at round 6,
/// measurably earlier than any outer wall.
#[tokio::test]
async fn loop_stats_rotating_absent_searches_stagnate() {
    let root = tempdir("loop-stats-rotating-stagnation");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let mut script: Vec<ChatResponse> = (1..=6)
        .map(|i| {
            tool_response(
                &format!("c{i}"),
                "search",
                &format!(r#"{{"pattern":"zzz_absent_{i}"}}"#),
            )
        })
        .collect();
    script.push(json_response(FINDING_JSON));
    let client = FakeClient::laned(script, vec![], vec![], vec![verifier_confirmed()]);
    let (result, capture) = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs(&h.cfg, LoopBudgets::default()),
    )
    .await
    .expect("rotating lane completes via the final pass");
    let review = result.review.expect("review");
    assert_eq!(review.findings.len(), 1);
    assert!(
        review
            .summary
            .contains("no new evidence across consecutive rounds"),
        "degraded reason names the stagnation stop"
    );
    let stats = correctness_stats(&capture);
    assert_eq!(
        stats.break_reason,
        CaptureLoopBreakReason::NoProgressStagnation
    );
    assert_eq!(stats.rounds_run, 6);
    assert_eq!(stats.executed_calls, 6);
    assert_eq!(stats.repeat_events_total, 0);
    assert!(stats.final_pass_ran);
}

/// Append-only candidate: append-only shaping keeps the first
/// big0 serve verbatim (kept at append, never rewritten), so
/// its re-read is a genuine repeat — counted as a repeat
/// event, never diet-excused. (The AC2d excuse now only
/// fires for results dieted at append; was
/// `loop_stats_diet_excuse_counted` under eviction dieting.)
#[tokio::test]
async fn loop_stats_append_retained_reread_counts_as_repeat() {
    let root = tempdir("loop-stats-diet");
    let h = harness_with_big_files(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response("c1", "read_file", r#"{"path":"src/big0.txt"}"#),
            tool_response("c2", "read_file", r#"{"path":"src/big1.txt"}"#),
            tool_response("c3", "read_file", r#"{"path":"src/big2.txt"}"#),
            tool_response("c4", "read_file", r#"{"path":"src/big3.txt"}"#),
            tool_response("c5", "read_file", r#"{"path":"src/big4.txt"}"#),
            tool_response("c6", "read_file", r#"{"path":"src/big5.txt"}"#),
            tool_response("c7", "read_file", r#"{"path":"src/big0.txt"}"#),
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
    .expect("diet-recovery lane completes cleanly");
    let stats = correctness_stats(&capture);
    assert_eq!(
        stats.diet_excuses_taken, 0,
        "big0 was never dieted under append-only shaping"
    );
    assert_eq!(stats.break_reason, CaptureLoopBreakReason::Clean);
    assert_eq!(
        stats.repeat_events_total, 1,
        "the big0 re-read is a genuine repeat and must count"
    );
    assert_eq!(stats.first_repeat_round, Some(7));
    assert_eq!(stats.max_pair_occurrences, 2);
    assert_eq!(stats.repeat_pairs_distinct, 1);
    assert_eq!(stats.rounds_run, 8);
    assert_eq!(stats.executed_calls, 7);
    assert_eq!(stats.evidence_keys_distinct, 6);
    assert_eq!(stats.paths_read_distinct, 6);
}

/// F1, reshaped by append-only: cyclic re-reads across 6
/// paths. Append-only shaping keeps every serve verbatim,
/// so cycle-2 re-reads are repeats-with-growth (evidence
/// grew since each pair last occurred — no strikes, no diet
/// excuse to count). But the evidence snapshot stagnates:
/// six consecutive no-growth rounds (rounds 7-12) break the
/// lane via the stagnation arm instead of the round wall.
/// Findings survive the break. (Under eviction dieting this
/// ran on diet-recovery excuses to the same arm at round
/// 18, via counted recoveries advancing the streak.)
#[tokio::test]
async fn loop_stats_cyclic_repeats_break_via_stagnation() {
    let root = tempdir("loop-stats-cyclic-recovery");
    let h = harness_with_big_files(&root).await;
    let prep = prep_for(&h).await;
    let mut script: Vec<ChatResponse> = Vec::new();
    // Twelve rounds script two full cycles; the stagnation
    // break at round 12 then lands forced-final on the
    // findings response queued right after.
    for round in 0..12 {
        let n = round % 6;
        script.push(tool_response(
            &format!("c{}", round + 1),
            "read_file",
            &format!(r#"{{"path":"src/big{n}.txt"}}"#),
        ));
    }
    script.push(json_response(FINDING_JSON));
    let client = FakeClient::laned(script, vec![], vec![], vec![verifier_confirmed()]);
    let (result, capture) = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs(&h.cfg, LoopBudgets::default()),
    )
    .await
    .expect("cyclic lane completes via the final pass");
    assert_eq!(result.review.expect("review").findings.len(), 1);
    let stats = correctness_stats(&capture);
    // No-growth rounds 7-12 advance the stagnation streak
    // to its limit at round 12 (repeats-with-growth earn no
    // strikes; every serve stayed verbatim, so no excuse
    // either).
    assert_eq!(
        stats.break_reason,
        CaptureLoopBreakReason::NoProgressStagnation
    );
    assert_eq!(stats.rounds_run, 12);
    assert_eq!(
        stats.diet_excuses_taken, 0,
        "append-only keeps cycle serves verbatim, so no excuse can fire"
    );
    assert!(stats.final_pass_ran);
}

/// Growth-accompanied re-reads never break (F1 pin,
/// reshaped by append-only): big0 is re-read after each block of
/// 5 hit-searches (new evidence every block, so strikes
/// reset and the zero-growth occurrence counter never
/// advances). Append-only shaping keeps big0 verbatim — its
/// re-reads are genuine repeats, but each follows growth,
/// so the lane completes clean. (Under eviction dieting
/// the re-reads were diet recoveries whose counted-recov-
/// ery arm broke the lane at round 31; that pathology —
/// cycling to recover truncated evidence — cannot occur
/// when sent bytes never mutate. Outer walls still bound
/// the loop.)
#[tokio::test]
async fn loop_stats_growth_rereads_complete_clean() {
    let root = tempdir("loop-stats-counted-recovery-occurrence");
    let h = harness_with_big_files(&root).await;
    let prep = prep_for(&h).await;
    let mut script: Vec<ChatResponse> = Vec::new();
    let mut id = 0;
    let mut pattern = 0;
    id += 1;
    script.push(tool_response(
        &format!("c{id}"),
        "read_file",
        r#"{"path":"src/big0.txt"}"#,
    ));
    for _block in 0..5 {
        for _ in 0..5 {
            id += 1;
            script.push(tool_response(
                &format!("c{id}"),
                "search",
                &format!(r#"{{"pattern":"line {pattern} of"}}"#),
            ));
            pattern += 1;
        }
        id += 1;
        script.push(tool_response(
            &format!("c{id}"),
            "read_file",
            r#"{"path":"src/big0.txt"}"#,
        ));
    }
    script.push(json_response(FINDING_JSON));
    let client = FakeClient::laned(script, vec![], vec![], vec![verifier_confirmed()]);
    let (result, capture) = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs(&h.cfg, LoopBudgets::default()),
    )
    .await
    .expect("counted-recovery lane completes via the final pass");
    assert_eq!(result.review.expect("review").findings.len(), 1);
    let stats = correctness_stats(&capture);
    assert_eq!(stats.break_reason, CaptureLoopBreakReason::Clean);
    assert_eq!(stats.rounds_run, 32);
    assert_eq!(stats.executed_calls, 31);
    assert_eq!(stats.diet_excuses_taken, 0);
    assert_eq!(
        stats.max_pair_occurrences, 6,
        "first serve plus 5 growth-accompanied re-reads"
    );
    assert!(!stats.final_pass_ran, "clean findings round, no final pass");
}

/// Bucket-scaled diet retention: under B1 budgets (8 retained
/// keys) the same six-read script keeps the first big0 result
/// verbatim, so the big0 re-read is a genuine repeat — counted,
/// never diet-excused. Twin of `loop_stats_diet_excuse_counted`
/// (B0/default budgets, where the re-read IS excused). Small
/// reads: six distinct results fit the 80 KiB byte
/// bound, so only the key cap distinguishes B1 from B0 here.
#[tokio::test]
async fn loop_stats_retained_reread_is_genuine_repeat_b1() {
    let root = tempdir("loop-stats-diet-b1-repeat");
    let h = harness_with_small_files(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response("c1", "read_file", r#"{"path":"src/big0.txt"}"#),
            tool_response("c2", "read_file", r#"{"path":"src/big1.txt"}"#),
            tool_response("c3", "read_file", r#"{"path":"src/big2.txt"}"#),
            tool_response("c4", "read_file", r#"{"path":"src/big3.txt"}"#),
            tool_response("c5", "read_file", r#"{"path":"src/big4.txt"}"#),
            tool_response("c6", "read_file", r#"{"path":"src/big5.txt"}"#),
            tool_response("c7", "read_file", r#"{"path":"src/big0.txt"}"#),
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
        &inputs(&h.cfg, LoopBudgets::tiered(15, 1500)),
    )
    .await
    .expect("retained-repeat lane completes cleanly");
    let stats = correctness_stats(&capture);
    assert_eq!(
        stats.diet_excuses_taken, 0,
        "nothing was dieted under B1 keys=8, so no excuse may fire"
    );
    assert_eq!(
        stats.repeat_events_total, 1,
        "the big0 re-read is a genuine repeat and must count"
    );
    assert_eq!(stats.break_reason, CaptureLoopBreakReason::Clean);
    assert_eq!(stats.rounds_run, 8);
    assert_eq!(stats.executed_calls, 7);
}

/// AC2e: the token ceiling binds at a launch check
/// (that iteration sends no prompt, so rounds_run stops at
/// the last sent round) and the final pass's completion
/// tokens land on the stats row.
#[tokio::test]
async fn loop_stats_token_break_taps_final_completion() {
    let root = tempdir("loop-stats-tokens");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let mut final_response = json_response(FINDING_JSON);
    final_response.usage = Some(TokenUsage {
        prompt_tokens: Some(10),
        completion_tokens: Some(42),
        total_tokens: Some(52),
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
    let client = FakeClient::laned(
        vec![
            tool_response_with_usage("c1", "search", r#"{"pattern":"alpha"}"#, 300_000),
            tool_response_with_usage("c2", "search", r#"{"pattern":"beta"}"#, 300_000),
            final_response,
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
    let (_result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("token-broken lane completes via the final pass");
    let stats = correctness_stats(&capture);
    assert_eq!(stats.break_reason, CaptureLoopBreakReason::Tokens);
    assert!(stats.final_pass_ran);
    assert_eq!(stats.final_pass_completion_tokens, Some(42));
    assert!(stats.token_nudge_50_fired);
    assert!(!stats.token_nudge_80_fired);
    assert_eq!(stats.rounds_run, 2, "the breaking launch sent no prompt");
    assert_eq!(stats.executed_calls, 2);
}
