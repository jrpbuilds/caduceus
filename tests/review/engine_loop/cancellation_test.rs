use super::*;

/// Order-5 flip (twin of the lanes expired-entry pin,
/// recorded in the PR body), flipped again by L4 S5: a
/// deadline already past at entry launches no lane and,
/// with static empty, the run publishes the honest partial
/// instead of refusing — still without hanging or calling.
#[tokio::test]
async fn past_deadline_publishes_partial_without_calling() {
    let root = tempdir("loop-deadline");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(vec![json_response(FINDING_JSON)], vec![], vec![], vec![]);
    let budgets = LoopBudgets {
        deadline: Some(Instant::now() - Duration::from_secs(1)),
        ..LoopBudgets::default()
    };

    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("past-deadline entry publishes the honest partial");
    let review = result.review.expect("review present");
    assert!(
        review.findings.is_empty(),
        "no lane ran: nothing published but the partial"
    );
    assert!(
        review.summary.starts_with("**Incomplete review:**"),
        "the partial never reads clean"
    );
    assert_eq!(
        result.meta.degraded_reason.as_deref(),
        Some(
            "lane core/correctness skipped (skipped_deadline); \
             lane core/security skipped (skipped_deadline); \
             lane core/performance skipped (skipped_deadline); findings from 0 of 3 lanes."
        ),
        "degraded aggregate names every lane's skip reason"
    );
    assert_eq!(
        client.requests.lock().expect("lock").len(),
        0,
        "no model call past the deadline"
    );
}

#[tokio::test]
async fn pre_cancelled_token_aborts() {
    let root = tempdir("loop-cancel");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned(vec![json_response(FINDING_JSON)], vec![], vec![], vec![]);
    let token = CancellationToken::new();
    token.cancel();
    let mut inp = inputs(&h.cfg, LoopBudgets::default());
    inp.cancel = Some(token);

    let err = run_engine(&client, &prep, &h.tools, &inp)
        .await
        .expect_err("cancelled run errors");
    assert!(matches!(err, CaduceusError::Cancelled), "err: {err:?}");
}

struct CancellingClient {
    token: CancellationToken,
    response: ChatResponse,
    calls: Mutex<u32>,
}

impl ChatClient for CancellingClient {
    fn complete(
        &self,
        _request: ChatRequest,
        _cancel: Option<CancellationToken>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = CaduceusResult<ChatResponse>> + Send + '_>,
    > {
        *self.calls.lock().expect("lock") += 1;
        self.token.cancel();
        let response = self.response.clone();
        Box::pin(async move { Ok(response) })
    }
}

#[tokio::test]
async fn mid_loop_cancel_aborts_between_calls() {
    let root = tempdir("loop-mid-cancel");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let token = CancellationToken::new();
    let client = CancellingClient {
        token: token.clone(),
        response: tool_response("c1", "read_file", r#"{"path":"src/main.rs"}"#),
        calls: Mutex::new(0),
    };
    let mut inp = inputs(&h.cfg, LoopBudgets::default());
    inp.cancel = Some(token);
    let err = run_engine(&client, &prep, &h.tools, &inp)
        .await
        .expect_err("mid-loop cancel aborts");
    assert!(matches!(err, CaduceusError::Cancelled), "err: {err:?}");
    assert_eq!(*client.calls.lock().expect("lock"), 1);
}

#[tokio::test]
async fn slow_client_exhausts_by_wall_clock_deadline() {
    // I1: a client slower than the wall-clock deadline
    // exhausts the lane by Deadline at the deadline — in-flight
    // sends race the deadline (dropped at 300ms) instead of
    // each running to the 5s stub delay per round. Without
    // propagation the first round alone blocks 5s and the 2s
    // test timeout fires.
    let root = tempdir("loop-deadline-propagation");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned_with_delay(
        vec![tool_response(
            "c1",
            "read_file",
            r#"{"path":"src/main.rs"}"#,
        )],
        vec![],
        vec![],
        vec![verifier_confirmed()],
        Duration::from_secs(5),
    );
    let budgets = LoopBudgets {
        deadline: Some(Instant::now() + Duration::from_millis(300)),
        ..LoopBudgets::default()
    };
    let (result, capture) = tokio::time::timeout(
        Duration::from_secs(2),
        run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets)),
    )
    .await
    .expect("lane must exhaust by wall clock, not per-request latency")
    .expect("engine run");
    let review = result.review.expect("review");
    assert!(
        review.findings.is_empty(),
        "deadline exhaustion publishes no findings: {:?}",
        review.findings
    );
    let stats = correctness_stats(&capture);
    assert_eq!(stats.break_reason, CaptureLoopBreakReason::Deadline);
}
