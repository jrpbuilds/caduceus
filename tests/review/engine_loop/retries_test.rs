use super::*;

#[tokio::test]
async fn loop_model_refusal_surfaces_in_partial_without_repair() {
    // A refusal-shaped response (content_filter finish +
    // refusal field, no content/tool calls) is deterministic
    // for the prompt: it must surface as a terminal typed
    // refusal naming the reason — never a repair round,
    // never a degraded decode failure. All lanes refusing
    // is the L4 S5 zero-Ok shape: the run publishes the
    // honest partial (terminal refusal classes named, the
    // typed reason preserved on the wire records) instead
    // of refusing publication.
    let root = tempdir("loop-refusal");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![refusal_response("content blocked: policy refusal")],
        vec![refusal_response("content blocked: policy refusal")],
        vec![refusal_response("content blocked: policy refusal")],
        vec![verifier_confirmed()],
    );
    let (result, _capture) = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs(&h.cfg, LoopBudgets::default()),
    )
    .await
    .expect("all-lanes refusal publishes the honest partial");
    let review = result.review.expect("review present");
    assert!(
        review.findings.is_empty(),
        "every lane refused: nothing published but the partial"
    );
    assert!(
        review.summary.starts_with("**Incomplete review:**"),
        "the partial never reads clean"
    );
    let degraded = result
        .meta
        .degraded_reason
        .as_deref()
        .expect("degraded note present");
    for lane in ["core/correctness", "core/security", "core/performance"] {
        assert!(
            degraded.contains(&format!("lane {lane} failed (terminal)")),
            "degraded names the terminal refusal class for {lane}"
        );
    }
    let wire = &result.meta.lane_failures[0].message;
    assert!(
        wire.contains("model refusal"),
        "typed refusal rides the wire record: {wire}"
    );
    assert!(
        wire.contains("content blocked: policy refusal"),
        "refusal reason preserved on the wire: {wire}"
    );
    assert_eq!(
        correctness_lane_requests(&client).len(),
        1,
        "no repair round spent on a refusal"
    );
}

#[tokio::test]
async fn single_shot_model_refusal_surfaces_in_partial_without_repair() {
    // Single-shot twins the loop pin: refusal on the first
    // response is terminal typed, with no repair attempt
    // spent; all lanes refusing publishes the L4 S5 partial
    // with the typed reason on the wire records.
    let root = tempdir("single-refusal");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![refusal_response("single-shot refusal reason")],
        vec![refusal_response("single-shot refusal reason")],
        vec![refusal_response("single-shot refusal reason")],
        vec![verifier_confirmed()],
    );
    let mut inp = inputs(&h.cfg, LoopBudgets::default());
    inp.use_tools = false;
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inp)
        .await
        .expect("single-shot refusal publishes the honest partial");
    let review = result.review.expect("review present");
    assert!(
        review.findings.is_empty(),
        "every lane refused: nothing published but the partial"
    );
    assert!(
        review.summary.starts_with("**Incomplete review:**"),
        "the partial never reads clean"
    );
    let wire = &result.meta.lane_failures[0].message;
    assert!(
        wire.contains("model refusal"),
        "typed refusal rides the wire record: {wire}"
    );
    assert!(
        wire.contains("single-shot refusal reason"),
        "refusal reason preserved on the wire: {wire}"
    );
    assert_eq!(
        client.requests.lock().expect("lock").len(),
        3,
        "one send per lane, no repair attempt"
    );
}

#[tokio::test]
async fn final_pass_model_refusal_degrades_with_named_reason() {
    // Budget exhaustion routes to the forced-final pass, whose
    // design degrades instead of aborting (M3) — a refusal there
    // still degrades, but NAMES the refusal instead of a generic
    // decode failure.
    let root = tempdir("loop-final-refusal");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let mut two_calls = tool_response("c1", "read_file", r#"{"path":"src/main.rs"}"#);
    two_calls.tool_calls.push(ToolCall {
        id: "c2".to_string(),
        name: "read_file".to_string(),
        arguments: r#"{"path":"src/main.rs"}"#.to_string(),
    });
    let client = FakeClient::laned(
        vec![two_calls, refusal_response("final refusal reason")],
        vec![],
        vec![],
        vec![verifier_confirmed()],
    );
    let budgets = LoopBudgets {
        max_calls: 1,
        ..LoopBudgets::default()
    };
    let (result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("final refusal degrades, never aborts");
    let review = result.review.expect("review");
    assert!(
        review.summary.contains("final synthesis refused"),
        "degraded note names the refusal: {}",
        review.summary
    );
    assert!(
        review.summary.contains("final refusal reason"),
        "refusal reason preserved in degraded note: {}",
        review.summary
    );
    assert_eq!(review.findings.len(), 0, "no findings from a refused final");
    let stats = correctness_stats(&capture);
    assert!(stats.final_pass_ran);
    assert!(
        !stats.forced_final_fallback_used,
        "refusal on Tier 1 must never invoke Tier 2 fallback"
    );
    let requests = client.requests.lock().expect("lock");
    let lane_reqs: Vec<&ChatRequest> = requests
        .iter()
        .filter(|r| client.route(r).finder_index() == Some(0))
        .collect();
    assert_eq!(
        lane_reqs.len(),
        2,
        "one tool round plus Tier 1 refusal — no Tier 2 request"
    );
    assert_eq!(lane_reqs[1].tool_choice.as_deref(), Some("none"));
}

struct FailOnceFinalClient {
    fallback: FakeClient,
    calls: Mutex<u32>,
    requests: Mutex<Vec<ChatRequest>>,
}

impl ChatClient for FailOnceFinalClient {
    fn complete(
        &self,
        request: ChatRequest,
        _cancel: Option<CancellationToken>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = CaduceusResult<ChatResponse>> + Send + '_>,
    > {
        if self.fallback.route(&request).finder_index() != Some(0) {
            return self.fallback.complete(request, None);
        }
        self.requests.lock().expect("lock").push(request);
        let mut calls = self.calls.lock().expect("lock");
        *calls += 1;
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
                    status: 503,
                    message: "gateway down".to_string(),
                })
            }),
            _ => Box::pin(async move { Ok(json_response(FINDING_JSON)) }),
        }
    }
}

#[tokio::test]
async fn forced_final_retry_recovers_findings_after_one_transport_failure() {
    // The B9 final call fails once on
    // transport; the single bounded retry succeeds and the
    // findings publish with the degraded reason intact —
    // never the empty PASS.
    let root = tempdir("loop-final-retry");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = FailOnceFinalClient {
        fallback: FakeClient::laned(vec![], vec![], vec![], vec![verifier_confirmed()]),
        calls: Mutex::new(0),
        requests: Mutex::new(Vec::new()),
    };
    let budgets = LoopBudgets {
        max_rounds: 1,
        ..LoopBudgets::default()
    };
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("retried final completes");
    let review = result.review.expect("review");
    assert_eq!(review.findings.len(), 1, "retry must recover the findings");
    assert!(
        review.summary.contains("Incomplete review"),
        "degraded reason must stay intact after retry"
    );
    assert_eq!(result.meta.tool_calls, 1);
    assert_eq!(
        client.requests.lock().expect("lock").len(),
        3,
        "one finder round plus two final attempts"
    );
}

#[derive(Clone, Copy)]
enum FinalScript {
    Terminal401,
    SlowTransient,
    CancelThenTransient,
}

struct ScriptedFinalClient {
    fallback: FakeClient,
    script: FinalScript,
    calls: Mutex<u32>,
    requests: Mutex<Vec<ChatRequest>>,
}

impl ChatClient for ScriptedFinalClient {
    fn complete(
        &self,
        request: ChatRequest,
        cancel: Option<CancellationToken>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = CaduceusResult<ChatResponse>> + Send + '_>,
    > {
        if self.fallback.route(&request).finder_index() != Some(0) {
            return self.fallback.complete(request, None);
        }
        self.requests.lock().expect("lock").push(request);
        let mut calls = self.calls.lock().expect("lock");
        *calls += 1;
        let attempt = *calls;
        let script = self.script;
        if attempt == 1 {
            return Box::pin(async move {
                Ok(tool_response(
                    "c1",
                    "read_file",
                    r#"{"path":"src/main.rs"}"#,
                ))
            });
        }
        match script {
            FinalScript::Terminal401 => Box::pin(async move {
                Err(CaduceusError::LlmApi {
                    status: 401,
                    message: "unauthorized".to_string(),
                })
            }),
            FinalScript::SlowTransient => Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(900)).await;
                Err(CaduceusError::LlmApi {
                    status: 503,
                    message: "gateway down".to_string(),
                })
            }),
            FinalScript::CancelThenTransient => Box::pin(async move {
                if let Some(token) = &cancel {
                    token.cancel();
                }
                Err(CaduceusError::LlmApi {
                    status: 503,
                    message: "gateway down".to_string(),
                })
            }),
        }
    }
}

#[tokio::test]
async fn terminal_final_failure_is_not_retried_and_names_cause() {
    // A terminal final-call failure (401)
    // degrades at once — no second send — with the cause in
    // the degraded reason.
    let root = tempdir("loop-final-terminal");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = ScriptedFinalClient {
        fallback: FakeClient::laned(vec![], vec![], vec![], vec![]),
        script: FinalScript::Terminal401,
        calls: Mutex::new(0),
        requests: Mutex::new(Vec::new()),
    };
    let budgets = LoopBudgets {
        max_rounds: 1,
        ..LoopBudgets::default()
    };
    let (result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("terminal final failure degrades");
    let review = result.review.expect("review");
    assert!(
        review.findings.is_empty(),
        "terminal failure degrades empty"
    );
    assert!(
        review.summary.contains("status 401"),
        "degraded reason must name the terminal cause"
    );
    assert_eq!(
        client.requests.lock().expect("lock").len(),
        2,
        "terminal failure must not be retried"
    );
    assert!(!correctness_stats(&capture).forced_final_fallback_used);
}

#[tokio::test]
async fn final_retry_stops_at_deadline_without_second_send() {
    // When the deadline expires while the
    // first final attempt is in flight, the retry loop
    // degrades without a second send.
    let root = tempdir("loop-final-deadline-retry");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = ScriptedFinalClient {
        fallback: FakeClient::laned(vec![], vec![], vec![], vec![]),
        script: FinalScript::SlowTransient,
        calls: Mutex::new(0),
        requests: Mutex::new(Vec::new()),
    };
    let budgets = LoopBudgets {
        max_rounds: 1,
        deadline: Some(Instant::now() + Duration::from_millis(500)),
        ..LoopBudgets::default()
    };
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("deadline-stopped retry degrades");
    let review = result.review.expect("review");
    assert!(review.findings.is_empty(), "deadline stop degrades empty");
    assert!(
        review.summary.contains("Incomplete review"),
        "deadline stop must surface the degraded reason"
    );
    assert_eq!(
        client.requests.lock().expect("lock").len(),
        2,
        "no second final send after the deadline"
    );
}

#[tokio::test]
async fn final_retry_cancellation_between_attempts_propagates() {
    // Cancellation landing between final
    // attempts propagates as Cancelled — never a degrade.
    let root = tempdir("loop-final-cancel-retry");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = ScriptedFinalClient {
        fallback: FakeClient::laned(vec![], vec![], vec![], vec![]),
        script: FinalScript::CancelThenTransient,
        calls: Mutex::new(0),
        requests: Mutex::new(Vec::new()),
    };
    let budgets = LoopBudgets {
        max_rounds: 1,
        ..LoopBudgets::default()
    };
    let mut engine_inputs = inputs(&h.cfg, budgets);
    engine_inputs.cancel = Some(CancellationToken::new());
    let result = run_engine(&client, &prep, &h.tools, &engine_inputs).await;
    assert!(
        matches!(result, Err(CaduceusError::Cancelled)),
        "cancellation between final attempts must propagate"
    );
}

#[tokio::test]
async fn within_budget_garbage_repairs_once_then_degrades() {
    let root = tempdir("loop-garbage");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            json_response("garbage one"),
            json_response("garbage two"),
            json_response("garbage three"),
            json_response("garbage four"),
        ],
        vec![],
        vec![],
        vec![],
    );
    let (result, capture) = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs(&h.cfg, LoopBudgets::default()),
    )
    .await
    .expect("garbage degrades to incomplete, never hard-aborts (B9)");
    let review = result.review.expect("review");
    assert!(review.findings.is_empty());
    assert!(
        review.summary.contains("Incomplete review"),
        "summary: {}",
        review.summary
    );
    let requests = client.requests.lock().expect("lock");
    assert_eq!(
        requests.len(),
        6,
        "round, repair round, Tier 1 forced final, Tier 2 fallback"
    );
    assert!(correctness_stats(&capture).forced_final_fallback_used);
    // The failed assistant reply is echoed before the repair note.
    let second = requests
        .iter()
        .find(|r| {
            r.messages
                .iter()
                .filter_map(|m| m.content.as_deref())
                .any(|c| c == "garbage one")
        })
        .expect("repair request");
    assert!(
        second
            .messages
            .iter()
            .filter_map(|m| m.content.as_deref())
            .any(|c| c == "garbage one"),
        "clean short failed reply echoed unchanged (bounded scrubbed echo)"
    );
    assert!(
        second
            .messages
            .iter()
            .filter_map(|m| m.content.as_deref())
            .any(|c| c.contains("could not be used")),
        "repair note follows the echo"
    );
}

#[tokio::test]
async fn forced_final_decode_failure_degrades_empty_pass() {
    let root = tempdir("loop-final-garbage");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response("c1", "read_file", r#"{"path":"src/main.rs"}"#),
            json_response("not a findings document"),
            json_response("still not a findings document"),
        ],
        vec![],
        vec![],
        vec![],
    );
    let budgets = LoopBudgets {
        max_rounds: 1,
        ..LoopBudgets::default()
    };
    let (result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("final decode failure degrades, never aborts");
    let review = result.review.expect("review");
    assert!(review.findings.is_empty());
    assert_eq!(format!("{:?}", review.verdict), "Pass");
    assert!(
        review.summary.contains("Incomplete review"),
        "summary: {}",
        review.summary
    );
    assert!(
        review
            .summary
            .contains("final synthesis could not be decoded"),
        "summary: {}",
        review.summary
    );
    assert!(
        !review.summary.contains("**Provisional:** no verifier yet"),
        "entered degraded loop summary carries no provisional line: {}",
        review.summary
    );
    assert_eq!(result.meta.tool_calls, 1);
    assert!(correctness_stats(&capture).forced_final_fallback_used);
}

struct FailAfterClient {
    fallback: FakeClient,
    first: ChatResponse,
    calls: Mutex<u32>,
}

impl ChatClient for FailAfterClient {
    fn complete(
        &self,
        request: ChatRequest,
        _cancel: Option<CancellationToken>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = CaduceusResult<ChatResponse>> + Send + '_>,
    > {
        if self.fallback.route(&request).finder_index() != Some(0) {
            return self.fallback.complete(request, None);
        }
        let mut calls = self.calls.lock().expect("lock");
        *calls += 1;
        if *calls == 1 {
            let first = self.first.clone();
            Box::pin(async move { Ok(first) })
        } else {
            Box::pin(async move {
                Err(CaduceusError::LlmApi {
                    status: 503,
                    message: "gateway down".to_string(),
                })
            })
        }
    }
}

#[tokio::test]
async fn final_call_transport_failure_degrades_not_aborts() {
    let root = tempdir("loop-final-transport");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = FailAfterClient {
        fallback: FakeClient::laned(vec![], vec![], vec![], vec![]),
        first: tool_response("c1", "read_file", r#"{"path":"src/main.rs"}"#),
        calls: Mutex::new(0),
    };
    let budgets = LoopBudgets {
        max_rounds: 1,
        ..LoopBudgets::default()
    };
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("final transport failure degrades (spec M3)");
    let review = result.review.expect("review");
    assert!(review.findings.is_empty());
    assert!(
        review.summary.contains("Incomplete review"),
        "summary: {}",
        review.summary
    );
    assert_eq!(result.meta.tool_calls, 1);
}

#[tokio::test]
async fn loop_malformed_candidate_drops_without_repair() {
    // The arranged loop path shares the single-shot
    // decode: one malformed item drops counted, the valid
    // finding publishes, zero repair rounds consumed.
    let root = tempdir("loop-decode-mixed");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let valid_inner = FINDING_JSON
        .trim_start_matches("{\"findings\":[")
        .trim_end_matches("]}");
    // Overflow applied to the item itself: replacing inside
    // the whole document made the item fail on the nested
    // `findings` field instead.
    let malformed = valid_inner.replace("\"confidence\":80", "\"confidence\":999");
    let doc = format!("{{\"findings\":[{malformed},{valid_inner}]}}");
    let client = FakeClient::laned(
        vec![json_response(&doc)],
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
    .expect("mixed loop doc completes first pass");
    let review = result.review.expect("review");
    assert_eq!(review.findings.len(), 1);
    assert!(
        review
            .summary
            .contains("**Dropped candidates:** invalid_candidate 1"),
        "decode drop counted"
    );
    assert_eq!(
        client.requests.lock().expect("lock").len(),
        5,
        "zero repair rounds consumed; one verifier call; one synth call"
    );
}

#[tokio::test]
async fn loop_forced_final_all_malformed_degrades_with_drops() {
    // Forced-final doc with only malformed items degrades
    // through the incomplete path with drops counted.
    let root = tempdir("loop-decode-finalbad");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let malformed = FINDING_JSON.replace(
        "\"remediation\":null}",
        "\"remediation\":null,\"bogus\":true}",
    );
    let inner = malformed
        .trim_start_matches("{\"findings\":[")
        .trim_end_matches("]}");
    let final_doc = format!("{{\"findings\":[{inner},{inner}]}}");
    let client = FakeClient::laned(
        vec![
            tool_response("c1", "read_file", r#"{"path":"src/main.rs"}"#),
            json_response(&final_doc),
        ],
        vec![],
        vec![],
        vec![],
    );
    let budgets = LoopBudgets {
        max_rounds: 1,
        ..LoopBudgets::default()
    };
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("forced-final all-malformed degrades, never aborts");
    let review = result.review.expect("review");
    assert!(review.findings.is_empty());
    assert!(
        review.summary.contains("Incomplete review"),
        "incomplete summary"
    );
    assert!(
        review
            .summary
            .contains("**Dropped candidates:** invalid_candidate 2"),
        "final-pass decode drops counted"
    );
    assert_eq!(result.meta.tool_calls, 1);
}

#[tokio::test]
async fn loop_many_malformed_items_bounded_drops_and_repair_prompt() {
    // Arranged main path, all-malformed:
    // 500 tiny malformed items yield a bounded repair prompt
    // (reasons truncated like single-shot), an aggregate
    // excess drop, and an exact invalid_candidate count of
    // 500 in the final summary — never an execution error.
    let root = tempdir("loop-decode-manybad");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    // Distinct titles per item: the label tail (t099) is only
    // observable if truncation did NOT engage — its absence
    // below proves the 2048-byte reasons cap cut the join.
    let items = (0..500)
        .map(|i| format!("{{\"title\":\"t{i:03}\"}}"))
        .collect::<Vec<_>>()
        .join(",");
    let doc = format!("{{\"findings\":[{items}]}}");
    let client = FakeClient::laned(
        vec![json_response(&doc), json_response(&doc)],
        vec![],
        vec![],
        vec![],
    );

    let (result, _capture) = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs(&h.cfg, LoopBudgets::default()),
    )
    .await
    .expect("arranged all-malformed degrades, never aborts");
    let review = result.review.expect("review");
    assert!(review.findings.is_empty());
    assert!(
        review
            .summary
            .contains("**Dropped candidates:** invalid_candidate 500"),
        "aggregate excess counting preserves exact total"
    );
    let requests = client.requests.lock().expect("lock");
    assert_eq!(requests.len(), 4, "round + one repair round");
    let repair_note = requests
        .iter()
        .flat_map(|r| r.messages.iter())
        .filter_map(|m| m.content.as_deref())
        .find(|c| c.contains("could not be used"))
        .expect("repair note present");
    // Contract: reasons truncated to MAX_REPAIR_NOTE_BYTES
    // (2048) + the fixed repair template around them
    // (~160 bytes: prefix framing + instruction suffix,
    // budgeted here at 256 with slack).
    assert!(
        repair_note.len() <= 2048 + 256,
        "repair prompt within the 2048 reasons cap plus template"
    );
    assert!(
        repair_note.contains("(+400 more undecodable candidates)"),
        "aggregate excess label present after the 100-label cap"
    );
    assert!(
        repair_note.contains("invalid_candidate: t000"),
        "head labels survive truncation"
    );
    assert!(
        !repair_note.contains("t099"),
        "tail label beyond the truncation point is cut"
    );
}

#[tokio::test]
async fn loop_all_dropped_repair_echoes_reply_before_note() {
    // Finder-echo residual, loop side: the all-dropped
    // repair branch echoes the failed assistant reply
    // immediately before the user repair note — the same shape
    // the decode-error branch pin
    // (`within_budget_garbage_repairs_once_then_degrades`)
    // asserts for garbage replies. The single-shot finder
    // echoes at parity (F1; pinned in
    // engine_slice_test.rs). All three sites ride one
    // bounded, scrubbed helper (256 KiB cap, credential-pattern
    // and secret-value scrub, truncation marker) — this clean
    // short reply passes through unchanged.
    let root = tempdir("loop-all-dropped-echo");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let doc = r#"{"findings":[{"title":"t000"},{"title":"t001"}]}"#;
    let client = FakeClient::laned(
        vec![json_response(doc), json_response(r#"{"findings":[]}"#)],
        vec![],
        vec![],
        vec![],
    );
    let (result, _capture) = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs(&h.cfg, LoopBudgets::default()),
    )
    .await
    .expect("all-dropped repair recovers clean on the next round");
    let review = result.review.expect("review");
    assert!(review.findings.is_empty());
    let requests = client.requests.lock().expect("lock");
    let repair = requests
        .iter()
        .find(|r| {
            r.messages.iter().any(|m| {
                m.content.as_deref().is_some_and(|c| {
                    c.contains("Your reply could not be used: all candidates were dropped")
                })
            })
        })
        .expect("repair request");
    let note_idx = repair
        .messages
        .iter()
        .position(|m| {
            m.content
                .as_deref()
                .is_some_and(|c| c.contains("could not be used"))
        })
        .expect("repair note index");
    assert!(note_idx >= 1, "note follows the echoed reply");
    let echo = &repair.messages[note_idx - 1];
    assert_eq!(
        echo.role,
        caduceus::llm::types::Role::Assistant,
        "message before the note is the assistant echo"
    );
    assert_eq!(
        echo.content.as_deref(),
        Some(doc),
        "clean short failed reply echoed unchanged (bounded scrubbed echo) \
         immediately before the note"
    );
    let note = repair.messages[note_idx]
        .content
        .clone()
        .expect("note content");
    assert!(
        note.contains("invalid_candidate: t000"),
        "all-dropped reasons ride in the note after the echo: {note}"
    );
}

#[tokio::test]
async fn loop_decode_repair_echo_bounds_oversized_reply() {
    // Loop decode side: an oversized undecodable reply
    // carrying the egress secret value is echoed through the
    // one bounded helper — scrubbed first, then capped at
    // 256 KiB with an explicit omission marker, so the repair
    // request stays inside the prompt budget.
    let root = tempdir("loop-decode-echo-bounded");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let garbage = format!(
        "HEAD-SENTINEL CANARY-LOOP-DECODE-SECRET-840 {} TAIL-SENTINEL",
        "y".repeat(300 * 1024)
    );
    let client = FakeClient::laned(
        vec![json_response(&garbage), json_response(r#"{"findings":[]}"#)],
        vec![],
        vec![],
        vec![],
    );
    let mut inp = inputs(&h.cfg, LoopBudgets::default());
    inp.secret = Some("CANARY-LOOP-DECODE-SECRET-840".to_string());
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inp)
        .await
        .expect("decode repair recovers clean on the next round");
    let review = result.review.expect("review");
    assert!(review.findings.is_empty());
    let requests = client.requests.lock().expect("lock");
    let repair = requests
        .iter()
        .find(|r| {
            r.messages.iter().any(|m| {
                m.content
                    .as_deref()
                    .is_some_and(|c| c.contains("Your reply could not be used:"))
            })
        })
        .expect("repair request");
    let note_idx = repair
        .messages
        .iter()
        .position(|m| {
            m.content
                .as_deref()
                .is_some_and(|c| c.contains("could not be used"))
        })
        .expect("repair note index");
    assert!(note_idx >= 1, "note follows the echoed reply");
    let echo = &repair.messages[note_idx - 1];
    assert_eq!(
        echo.role,
        caduceus::llm::types::Role::Assistant,
        "message before the note is the assistant echo"
    );
    let echo = echo.content.as_deref().expect("echo content");
    assert!(
        echo.starts_with("HEAD-SENTINEL"),
        "echo head survives the bound"
    );
    assert!(
        !echo.contains("CANARY-LOOP-DECODE-SECRET-840"),
        "raw secret value absent from echo"
    );
    assert!(
        echo.contains("\u{00ab}redacted\u{00bb}"),
        "secret value redacted in echo"
    );
    assert!(
        !echo.contains("TAIL-SENTINEL"),
        "tail past the 256 KiB cap is cut"
    );
    assert!(
        echo.len() <= 256 * 1024 + 80,
        "echo bounded at the 256 KiB cap plus marker: {} bytes",
        echo.len()
    );
    assert!(
        echo.contains("bytes omitted"),
        "explicit truncation marker present: ...{}",
        &echo[echo.len().saturating_sub(80)..]
    );
}

#[tokio::test]
async fn loop_all_dropped_repair_echo_scrubs_credential() {
    // Loop all-dropped side: a dropped reply whose title
    // carries a credential pattern and the egress secret value
    // is echoed scrubbed — the raw token and secret never ride
    // the repair request (and so never persist via request
    // capture), while the head and the redaction marker survive.
    let root = tempdir("loop-all-dropped-echo-scrubbed");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let doc = r#"{"findings":[{"title":"leak ghp_1234567890abcdef CANARY-LOOP-DROPPED-SECRET-840 end"}]}"#;
    let client = FakeClient::laned(
        vec![json_response(doc), json_response(r#"{"findings":[]}"#)],
        vec![],
        vec![],
        vec![],
    );
    let mut inp = inputs(&h.cfg, LoopBudgets::default());
    inp.secret = Some("CANARY-LOOP-DROPPED-SECRET-840".to_string());
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inp)
        .await
        .expect("all-dropped repair recovers clean on the next round");
    let review = result.review.expect("review");
    assert!(review.findings.is_empty());
    let requests = client.requests.lock().expect("lock");
    let repair = requests
        .iter()
        .find(|r| {
            r.messages.iter().any(|m| {
                m.content.as_deref().is_some_and(|c| {
                    c.contains("Your reply could not be used: all candidates were dropped")
                })
            })
        })
        .expect("repair request");
    let note_idx = repair
        .messages
        .iter()
        .position(|m| {
            m.content
                .as_deref()
                .is_some_and(|c| c.contains("could not be used"))
        })
        .expect("repair note index");
    assert!(note_idx >= 1, "note follows the echoed reply");
    let echo = &repair.messages[note_idx - 1];
    assert_eq!(
        echo.role,
        caduceus::llm::types::Role::Assistant,
        "message before the note is the assistant echo"
    );
    let echo = echo.content.as_deref().expect("echo content");
    assert!(
        !echo.contains("ghp_1234567890abcdef"),
        "raw credential pattern absent from echo: {echo}"
    );
    assert!(
        !echo.contains("CANARY-LOOP-DROPPED-SECRET-840"),
        "raw secret value absent from echo: {echo}"
    );
    assert!(
        echo.contains("\u{00ab}redacted\u{00bb}"),
        "credential pattern redacted in echo: {echo}"
    );
    assert!(
        echo.contains("leak"),
        "clean echo head survives scrubbing: {echo}"
    );
}

#[tokio::test]
async fn forced_final_degraded_ok_preserves_harvested_salvage() {
    // A tool round emits one valid finding and one malformed item
    // alongside tool calls, then call budget exhausts and the
    // forced-final pass degrades (refusal or undecodable JSON).
    // Salvaged captures, drops, and suspect_decode_failures must
    // survive on the degraded Ok(FinderOutcome) instead of being
    // discarded as empty vectors.
    let mixed_salvage = r#"{"findings":[
        {"severity":"warning","category":"correctness","confidence":80,"title":"salvaged finding","body":"println in library code","path":"src/main.rs","line":2,"line_end":2,"symbol":null,"evidence":[{"path":"src/main.rs","line_start":2,"line_end":2}],"repro":null,"remediation":null},
        {"title":"broken item","severity":"not-a-severity"}
    ]}"#;

    for (tag, final_replies, expected_note, expect_fallback) in [
        (
            "refusal",
            vec![refusal_response("final refusal reason")],
            "final synthesis refused",
            false,
        ),
        (
            "undecodable",
            vec![
                json_response("not valid json at all"),
                json_response("still not valid json"),
            ],
            "final synthesis could not be decoded",
            true,
        ),
    ] {
        let root = tempdir(&format!("loop-salvage-{tag}"));
        let h = harness(&root).await;
        let prep = prep_for(&h).await;
        let mut two_calls = tool_response("c1", "read_file", r#"{"path":"src/main.rs"}"#);
        two_calls.content = Some(mixed_salvage.to_string());
        two_calls.tool_calls.push(ToolCall {
            id: "c2".to_string(),
            name: "read_file".to_string(),
            arguments: r#"{"path":"src/main.rs"}"#.to_string(),
        });
        let mut lane_replies = vec![two_calls];
        lane_replies.extend(final_replies);
        let client = FakeClient::laned(lane_replies, vec![], vec![], vec![verifier_confirmed()]);
        let budgets = LoopBudgets {
            max_calls: 1,
            ..LoopBudgets::default()
        };
        let (result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
            .await
            .expect("degraded forced-final publishes");
        let review = result.review.expect("review");
        assert!(
            review.summary.contains(expected_note),
            "{tag}: expected degraded note '{expected_note}' in {}",
            review.summary
        );
        assert!(
            review
                .findings
                .iter()
                .any(|f| f.title == "salvaged finding"),
            "{tag}: salvaged finding must survive degraded forced-final Ok"
        );
        assert!(
            capture.suspect_decode_failures >= 1,
            "{tag}: salvaged suspect decode failure must survive"
        );
        assert!(
            !capture.finder_drops.is_empty(),
            "{tag}: salvaged drops must survive"
        );
        assert_eq!(
            correctness_stats(&capture).forced_final_fallback_used,
            expect_fallback,
            "{tag}: unexpected forced_final_fallback_used"
        );
    }
}

struct Http400Tier1Client {
    fallback: FakeClient,
    calls: Mutex<u32>,
    requests: Mutex<Vec<ChatRequest>>,
}

impl ChatClient for Http400Tier1Client {
    fn complete(
        &self,
        request: ChatRequest,
        _cancel: Option<CancellationToken>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = CaduceusResult<ChatResponse>> + Send + '_>,
    > {
        if self.fallback.route(&request).finder_index() != Some(0) {
            return self.fallback.complete(request, None);
        }
        self.requests.lock().expect("lock").push(request);
        let mut calls = self.calls.lock().expect("lock");
        *calls += 1;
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
                    message: "tool_choice none rejected".to_string(),
                })
            }),
            _ => Box::pin(async move {
                let mut ok = json_response(FINDING_JSON);
                ok.usage = Some(TokenUsage {
                    prompt_tokens: Some(200),
                    completion_tokens: Some(20),
                    total_tokens: Some(220),
                    ..TokenUsage::default()
                });
                Ok(ok)
            }),
        }
    }
}

#[tokio::test]
async fn forced_final_http_400_falls_back_to_strict_tier2() {
    let root = tempdir("loop-final-400-fallback");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = Http400Tier1Client {
        fallback: FakeClient::laned(vec![], vec![], vec![], vec![verifier_confirmed()]),
        calls: Mutex::new(0),
        requests: Mutex::new(Vec::new()),
    };
    let budgets = LoopBudgets {
        max_rounds: 1,
        ..LoopBudgets::default()
    };
    let (result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("HTTP 400 falls back to Tier 2");
    assert_eq!(result.review.expect("review").findings.len(), 1);
    let stats = correctness_stats(&capture);
    assert!(stats.final_pass_ran);
    assert!(stats.forced_final_fallback_used);

    let requests = client.requests.lock().expect("lock");
    assert_eq!(requests.len(), 3, "tool round, Tier 1 400, Tier 2 fallback");
    assert!(!requests[1].tools.is_empty());
    assert_eq!(requests[1].tool_choice.as_deref(), Some("none"));

    let tier2 = &requests[2];
    assert!(tier2.tools.is_empty(), "Tier 2 sends no tools");
    assert!(
        tier2.parallel_tool_calls.is_none(),
        "Tier 2 clears parallel_tool_calls"
    );
    assert!(
        tier2.tool_choice.is_none(),
        "Tier 2 clears tool_choice when tools is empty"
    );
    assert!(
        tier2.response_format.is_some(),
        "Tier 2 sends strict response_format"
    );
    assert_eq!(
        tier2.reasoning_effort,
        Some(caduceus::llm::types::ReasoningEffort::None),
        "Tier 2 turns reasoning off"
    );
    let stamped: Vec<&TokenUsage> = capture
        .finder_usage_responses
        .iter()
        .flatten()
        .filter(|u| u.total_tokens == Some(220))
        .collect();
    assert_eq!(stamped.len(), 1);
    assert_eq!(
        stamped[0].prompt_schema_bytes,
        Some(0),
        "Tier 2 stamps schema bytes as 0"
    );
}

#[tokio::test]
async fn forced_final_tier1_content_or_tool_failures_record_usage_and_fall_back() {
    let cases: [(&str, ChatResponse, u64); 3] = [
        (
            "prose",
            {
                let mut r = json_response("Here is a prose summary without JSON.");
                r.usage = Some(TokenUsage {
                    prompt_tokens: Some(100),
                    completion_tokens: Some(11),
                    total_tokens: Some(111),
                    ..TokenUsage::default()
                });
                r
            },
            111,
        ),
        (
            "spurious_tool_calls",
            {
                let mut r = tool_response("spurious", "read_file", r#"{"path":"src/main.rs"}"#);
                r.content = Some(FINDING_JSON.to_string());
                r.usage = Some(TokenUsage {
                    prompt_tokens: Some(120),
                    completion_tokens: Some(10),
                    total_tokens: Some(130),
                    ..TokenUsage::default()
                });
                r
            },
            130,
        ),
        (
            "empty_content",
            {
                let mut r = json_response("   ");
                r.usage = Some(TokenUsage {
                    prompt_tokens: Some(90),
                    completion_tokens: Some(5),
                    total_tokens: Some(95),
                    ..TokenUsage::default()
                });
                r
            },
            95,
        ),
    ];

    for (tag, tier1_reply, tier1_tokens) in cases {
        let root = tempdir(&format!("loop-final-fallback-{tag}"));
        let h = harness(&root).await;
        let prep = prep_for(&h).await;
        let mut tier2_reply = json_response(FINDING_JSON);
        tier2_reply.usage = Some(TokenUsage {
            prompt_tokens: Some(200),
            completion_tokens: Some(22),
            total_tokens: Some(222),
            ..TokenUsage::default()
        });
        let client = FakeClient::laned(
            vec![
                tool_response("c1", "read_file", r#"{"path":"src/main.rs"}"#),
                tier1_reply,
                tier2_reply,
            ],
            vec![],
            vec![],
            vec![],
        );
        let pool = FinderPool::new(100_000, 10_000, 1);
        let budgets = LoopBudgets {
            max_rounds: 1,
            ..LoopBudgets::default()
        };
        let finder_inputs = FinderInputs {
            voice_cfg: &h.cfg,
            secret: None,
            cancel: None,
            instruction: None,
            deadline: None,
            leg_weights: LegWeights::FACE,
        };
        let executor = RepoToolExecutor {
            tools: h.tools.clone(),
        };
        let outcome = run_finder_loop_with(
            &client,
            "fake-model",
            &prep,
            &h.tools,
            &finder_inputs,
            budgets,
            false,
            &LANES[0],
            0,
            Some(&pool),
            &executor,
            None,
            None,
        )
        .await
        .expect("Tier 2 fallback recovers findings");
        assert_eq!(
            outcome.captures.len(),
            1,
            "{tag}: Tier 2 finding must survive"
        );
        let stats = outcome.loop_stats.expect("loop stats");
        assert!(stats.final_pass_ran, "{tag}: final_pass_ran");
        assert!(
            stats.forced_final_fallback_used,
            "{tag}: forced_final_fallback_used must be set"
        );
        assert_eq!(
            stats.final_pass_completion_tokens,
            Some(22),
            "{tag}: completion tokens come from Tier 2 response"
        );
        assert_eq!(
            pool.spent(),
            tier1_tokens + 222,
            "{tag}: pool must record both Tier 1 and Tier 2 usage without double-counting"
        );
        let stamped: Vec<&TokenUsage> = outcome.usage_responses.iter().flatten().collect();
        assert_eq!(
            stamped.len(),
            2,
            "{tag}: both Tier 1 and Tier 2 usage responses must be recorded"
        );
        assert_eq!(stamped[0].total_tokens, Some(tier1_tokens));
        assert!(
            stamped[0].prompt_schema_bytes.expect("tier1 schema") > 0,
            "{tag}: Tier 1 keeps non-zero schema bytes"
        );
        assert_eq!(stamped[1].total_tokens, Some(222));
        assert_eq!(
            stamped[1].prompt_schema_bytes,
            Some(0),
            "{tag}: Tier 2 stamps schema bytes as 0"
        );

        let requests = client.requests.lock().expect("lock");
        assert_eq!(requests.len(), 3, "{tag}: tool round, Tier 1, Tier 2");
        let tier2 = &requests[2];
        assert!(tier2.tools.is_empty(), "{tag}: Tier 2 sends no tools");
        assert!(tier2.parallel_tool_calls.is_none());
        assert!(tier2.tool_choice.is_none());
        assert!(tier2.response_format.is_some());
        assert_eq!(
            tier2.reasoning_effort,
            Some(caduceus::llm::types::ReasoningEffort::None)
        );
    }
}
