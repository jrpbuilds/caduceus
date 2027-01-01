use super::*;

#[tokio::test]
async fn tests_blocking_capped_in_tool_loop() {
    // Shared-seam proof: the tool-loop path funnels
    // through the same `resolve_candidates` conversion as
    // single-shot, so the tests-category cap fires identically.
    let root = tempdir("loop-tests-cap");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let body = r#"{"findings":[{"severity":"blocking","category":"tests","confidence":70,"title":"missing coverage","body":"untested branch","path":"src/main.rs","line":1,"line_end":1,"symbol":null,"evidence":[{"path":"src/main.rs","line_start":1,"line_end":1}],"repro":null,"remediation":null}]}"#;
    let client = FakeClient::laned(
        vec![json_response(body)],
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
    let review = result.review.expect("review");
    assert_eq!(review.findings.len(), 1, "exactly one converted finding");
    assert_eq!(
        review.findings[0].severity,
        Severity::Warning,
        "loop path caps tests blocking to warning"
    );
    assert_eq!(
        review.findings[0].proposed_severity,
        Some(Severity::Blocking),
        "loop path stamps the finder proposal"
    );
    assert_eq!(
        review.findings[0].confidence, 70,
        "confidence untouched by cap"
    );
}

#[tokio::test]
async fn tool_round_then_findings_completes_clean() {
    let root = tempdir("loop-tools");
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

    let (result, _capture) = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs(&h.cfg, LoopBudgets::default()),
    )
    .await
    .expect("loop completes");
    let review = result.review.expect("review");
    assert_eq!(review.findings.len(), 1);
    assert!(
        !review.summary.contains("Incomplete review"),
        "summary: {}",
        review.summary
    );
    assert_eq!(result.meta.tool_calls, 1);

    // The tool result fed back is labelled untrusted.
    let requests = client.requests.lock().expect("lock");
    assert_eq!(
        requests.len(),
        6,
        "tool rounds plus lane first passes plus verifier and synth calls"
    );
    let second = requests
        .iter()
        .find(|r| {
            r.messages.iter().any(|m| {
                m.content
                    .as_deref()
                    .is_some_and(|c| c.contains("untrusted tool result"))
            })
        })
        .expect("tool result request");
    let tool_text = second
        .messages
        .iter()
        .filter_map(|m| m.content.as_deref())
        .find(|c| c.contains("untrusted tool result"))
        .expect("labelled tool result");
    assert!(
        tool_text.contains("println!"),
        "served content: {tool_text}"
    );
}

#[tokio::test]
async fn malformed_arguments_become_tool_errors_not_run_failures() {
    let root = tempdir("loop-malformed");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response("c1", "read_file", "not json at all"),
            json_response(r#"{"findings":[]}"#),
        ],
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
    .expect("malformed args do not fail the run (B3)");
    let review = result.review.expect("review");
    assert!(review.findings.is_empty());
    let requests = client.requests.lock().expect("lock");
    let err_text = requests
        .iter()
        .flat_map(|r| r.messages.iter())
        .filter_map(|m| m.content.as_deref())
        .find(|c| c.contains("invalid arguments"))
        .expect("per-call error fed back");
    assert!(
        err_text.contains("read_file"),
        "error names tool: {err_text}"
    );
}

#[tokio::test]
async fn tool_round_requests_carry_no_response_format() {
    // I2: tool rounds never set response_format — the
    // recorded probe decision drops the param at providers
    // (probe dropped-params), so the loop shapes tool rounds
    // with tool_choice only. Pinned on the wire requests,
    // with tools present as the positive control that these
    // are genuine tool rounds.
    let root = tempdir("loop-request-shape");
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
    let (result, _capture) = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs(&h.cfg, LoopBudgets::default()),
    )
    .await
    .expect("engine run");
    let review = result.review.expect("review");
    assert_eq!(review.findings.len(), 1, "findings: {:?}", review.findings);

    let lane_requests = correctness_lane_requests(&client);
    assert!(
        !lane_requests.is_empty(),
        "tool rounds must be captured for the shape pin"
    );
    for request in &lane_requests {
        assert!(
            !request.tools.is_empty(),
            "captured requests are tool rounds (tools present)"
        );
        assert!(
            request.response_format.is_none(),
            "tool rounds carry no response_format (probe decision): {:?}",
            request.response_format
        );
    }
}

#[tokio::test]
async fn unknown_tool_recovers_as_per_call_error() {
    let root = tempdir("loop-unknown-tool");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response("c1", "delete_everything", "{}"),
            json_response(r#"{"findings":[]}"#),
        ],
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
    .expect("unknown tool does not fail the run");
    let review = result.review.expect("review");
    assert!(review.findings.is_empty());
    assert!(
        !review.summary.contains("Incomplete review"),
        "clean completion: {}",
        review.summary
    );
    let requests = client.requests.lock().expect("lock");
    let err_text = requests
        .iter()
        .flat_map(|r| r.messages.iter())
        .filter_map(|m| m.content.as_deref())
        .find(|c| c.contains("unknown tool"))
        .expect("unknown-tool error fed back");
    assert!(err_text.contains("delete_everything"), "{err_text}");
}

#[tokio::test]
async fn assistant_echo_preserves_extra_ids_order_and_round_shape() {
    let root = tempdir("loop-echo");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let mut resp = tool_response("c1", "read_file", r#"{"path":"src/main.rs"}"#);
    resp.tool_calls.push(ToolCall {
        id: "c2".to_string(),
        name: "list_files".to_string(),
        arguments: r#"{"prefix":"src"}"#.to_string(),
    });
    resp.raw_message = Some(serde_json::json!({
        "role": "assistant",
        "content": null,
        "thinking_blocks": [{"type": "thinking", "thinking": "plan"}],
    }));
    let client = FakeClient::laned(
        vec![resp, json_response(r#"{"findings":[]}"#)],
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
    .expect("loop completes");
    assert_eq!(result.meta.tool_calls, 2, "both parallel calls executed");
    let requests = client.requests.lock().expect("lock");
    let lane_requests: Vec<&ChatRequest> = requests
        .iter()
        .filter(|r| client.route(r).finder_index() == Some(0))
        .collect();
    assert_eq!(lane_requests.len(), 2, "tool round + findings round");
    assert_eq!(
        lane_requests[0].tool_choice.as_deref(),
        Some("auto"),
        "tool rounds set tool_choice"
    );
    assert_eq!(
        lane_requests[0].reasoning_effort,
        Some(caduceus::llm::types::ReasoningEffort::Low),
        "D14 tool-round reasoning"
    );
    let second = lane_requests[1];
    let assistant = second
        .messages
        .iter()
        .find(|m| m.tool_calls.is_some())
        .expect("assistant echo present");
    assert!(
        assistant.extra.get("thinking_blocks").is_some(),
        "provider extra preserved verbatim: {:?}",
        assistant.extra
    );
    let tool_ids: Vec<&str> = second
        .messages
        .iter()
        .filter_map(|m| m.tool_call_id.as_deref())
        .collect();
    assert_eq!(tool_ids, vec!["c1", "c2"], "parallel results in call order");
}

#[tokio::test]
async fn list_files_non_string_prefix_is_per_call_error() {
    let root = tempdir("loop-prefix-type");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response("c1", "list_files", r#"{"prefix":42}"#),
            json_response(r#"{"findings":[]}"#),
        ],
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
    .expect("bad prefix type degrades per-call, never widens");
    let review = result.review.expect("review");
    assert!(review.findings.is_empty());
    let requests = client.requests.lock().expect("lock");
    let err_text = requests
        .iter()
        .flat_map(|r| r.messages.iter())
        .filter_map(|m| m.content.as_deref())
        .find(|c| c.contains("must be a string"))
        .expect("per-call type error fed back");
    assert!(err_text.contains("list_files"), "{err_text}");
}

#[tokio::test]
async fn read_file_non_integer_start_line_is_per_call_error() {
    let root = tempdir("loop-start-line-type");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response(
                "c1",
                "read_file",
                r#"{"path":"src/main.rs","start_line":1.5}"#,
            ),
            json_response(r#"{"findings":[]}"#),
        ],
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
    .expect("float start_line degrades per-call");
    let review = result.review.expect("review");
    assert!(review.findings.is_empty());
    let requests = client.requests.lock().expect("lock");
    let err_text = requests
        .iter()
        .flat_map(|r| r.messages.iter())
        .filter_map(|m| m.content.as_deref())
        .find(|c| c.contains("invalid arguments"))
        .expect("per-call type error fed back");
    assert!(
        err_text.contains("start_line"),
        "error names the field: {err_text}"
    );
}

#[tokio::test]
async fn search_context_lines_over_max_is_per_call_error() {
    let root = tempdir("loop-context-max");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(
        vec![
            tool_response("c1", "search", r#"{"pattern":"println","context_lines":6}"#),
            json_response(r#"{"findings":[]}"#),
        ],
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
    .expect("over-max context degrades per-call");
    let review = result.review.expect("review");
    assert!(review.findings.is_empty());
    let requests = client.requests.lock().expect("lock");
    let err_text = requests
        .iter()
        .flat_map(|r| r.messages.iter())
        .filter_map(|m| m.content.as_deref())
        .find(|c| c.contains("invalid arguments"))
        .expect("per-call bound error fed back");
    assert!(
        err_text.contains("context_lines"),
        "error names the field: {err_text}"
    );
}

#[tokio::test]
async fn batched_scoped_search_and_ranged_read_keep_distinct_coverage_keys() {
    // Same-path scoped searches and ranged windows of one file
    // must not share a diet coverage key: colliding keys would
    // truncate the earlier result before the model sees it.
    let root = tempdir("loop-coverage-keys");
    let h = harness_with_big_files(&root).await;
    let prep = prep_for(&h).await;
    let mut batch = tool_response(
        "c1",
        "search",
        r#"{"pattern":"of big file 0","path":"src/","context_lines":0}"#,
    );
    batch.tool_calls.push(ToolCall {
        id: "c2".to_string(),
        name: "search".to_string(),
        arguments: r#"{"pattern":"of big file 1","path":"src/","context_lines":0}"#.to_string(),
    });
    batch.tool_calls.push(ToolCall {
        id: "c3".to_string(),
        name: "read_file".to_string(),
        arguments: r#"{"path":"src/big0.txt","start_line":1,"end_line":200}"#.to_string(),
    });
    batch.tool_calls.push(ToolCall {
        id: "c4".to_string(),
        name: "read_file".to_string(),
        arguments: r#"{"path":"src/big0.txt","start_line":201,"end_line":400}"#.to_string(),
    });
    let client = FakeClient::laned(
        vec![batch, json_response(FINDING_JSON)],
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
    .expect("distinct coverage keys complete");
    let review = result.review.expect("review");
    assert_eq!(review.findings.len(), 1);

    let lane_requests = correctness_lane_requests(&client);
    let findings_round = lane_requests.last().expect("findings round");
    let tool_texts: Vec<&str> = findings_round
        .messages
        .iter()
        .filter(|m| matches!(m.role, caduceus::llm::types::Role::Tool))
        .filter_map(|m| m.content.as_deref())
        .collect();
    assert_eq!(
        tool_texts.len(),
        4,
        "all four batched results stay in history"
    );
    assert!(
        !tool_texts.iter().any(|c| c.contains("bytes omitted")),
        "distinct coverage keys must not diet on arrival"
    );
    let joined = tool_texts.join("\n");
    assert!(
        joined.contains("of big file 0") && joined.contains("of big file 1"),
        "both scoped searches must remain: {joined}"
    );
    assert!(
        joined.contains("line 0 of big file 0") && joined.contains("line 200 of big file 0"),
        "both ranged read windows must remain: {joined}"
    );
}
