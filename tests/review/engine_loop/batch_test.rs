use super::*;

fn synth_empty_finder() -> ChatResponse {
    ChatResponse {
        content: Some("{\"findings\":[]}".to_string()),
        tool_calls: Vec::new(),
        raw_message: None,
        usage: None,
        model: "fake-model".to_string(),
        finish_reason: Some("stop".to_string()),
        http_attempts: 0,
        retry_sleep_ms: 0,
    }
}

/// Test-local canonical args (recursive sorted keys), mirroring
/// the production dedupe key so pins key identically regardless
/// of serde_json map ordering.
fn canonical_for_test(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => serde_json::to_string(text).unwrap_or_default(),
        Value::Array(items) => {
            let inner: Vec<String> = items.iter().map(canonical_for_test).collect();
            format!("[{}]", inner.join(","))
        }
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            let inner: Vec<String> = entries
                .iter()
                .map(|(key, val)| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(key).unwrap_or_default(),
                        canonical_for_test(val)
                    )
                })
                .collect();
            format!("{{{}}}", inner.join(","))
        }
    }
}

fn fake_key(name: &str, args_json: &str) -> (String, String) {
    let value: Value = serde_json::from_str(args_json).expect("script args json");
    (name.to_string(), canonical_for_test(&value))
}

/// Scripted `ToolExecutor`: per-key results, optional delays
/// (wall pins only), optional `Notify` gates (order/bound pins
/// release in chosen order — never wall-clock races), optional
/// panic keys, plus execution/launch/high-water counters.
#[derive(Default)]
struct FakeExecutor {
    results: HashMap<(String, String), Result<ToolResult, String>>,
    delays: HashMap<(String, String), Duration>,
    gates: HashMap<(String, String), Arc<Notify>>,
    panic_keys: Vec<(String, String)>,
    executions: Mutex<HashMap<(String, String), usize>>,
    launch_order: Mutex<Vec<(String, String)>>,
    in_flight: AtomicUsize,
    high_water: AtomicUsize,
}

impl FakeExecutor {
    fn new() -> Self {
        Self::default()
    }

    fn script(&mut self, name: &str, args_json: &str, text: &str) {
        self.results.insert(
            fake_key(name, args_json),
            Ok(ToolResult {
                text: text.to_string(),
                truncated: false,
                withheld: false,
                served_span: None,
                past_eof: false,
            }),
        );
    }

    fn script_err(&mut self, name: &str, args_json: &str, error: &str) {
        self.results
            .insert(fake_key(name, args_json), Err(error.to_string()));
    }

    fn script_delay(&mut self, name: &str, args_json: &str, delay: Duration) {
        self.delays.insert(fake_key(name, args_json), delay);
    }

    fn script_gate(&mut self, name: &str, args_json: &str) -> Arc<Notify> {
        let gate = Arc::new(Notify::new());
        self.gates
            .insert(fake_key(name, args_json), Arc::clone(&gate));
        gate
    }

    fn script_panic(&mut self, name: &str, args_json: &str) {
        self.panic_keys.push(fake_key(name, args_json));
    }

    fn executions_of(&self, name: &str, args_json: &str) -> usize {
        let key = fake_key(name, args_json);
        self.executions
            .lock()
            .expect("executions lock")
            .get(&key)
            .copied()
            .unwrap_or(0)
    }
}

impl ToolExecutor for FakeExecutor {
    fn execute<'a>(
        &'a self,
        call: &'a ToolCall,
        args: &'a Value,
    ) -> Pin<Box<dyn Future<Output = Result<ToolResult, String>> + Send + 'a>> {
        Box::pin(async move {
            let key = (call.name.clone(), canonical_for_test(args));
            {
                let mut executions = self.executions.lock().expect("executions lock");
                *executions.entry(key.clone()).or_insert(0) += 1;
            }
            self.launch_order
                .lock()
                .expect("launch lock")
                .push(key.clone());
            let in_flight = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.high_water.fetch_max(in_flight, Ordering::SeqCst);
            if let Some(gate) = self.gates.get(&key) {
                gate.notified().await;
            }
            if let Some(delay) = self.delays.get(&key) {
                tokio::time::sleep(*delay).await;
            }
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            if self.panic_keys.contains(&key) {
                panic!("scripted executor panic");
            }
            // Mirror production: the real executor rejects
            // unknown tool names itself (serial path reaches
            // it; batched path synthesises the same row
            // inline without launching).
            if !matches!(
                call.name.as_str(),
                "read_file" | "list_files" | "search" | "file_diff"
            ) {
                return Err(format!(
                    "error: invalid arguments for {} (unknown tool {}): arguments rejected",
                    call.name, call.name
                ));
            }
            self.results.get(&key).cloned().unwrap_or_else(|| {
                Ok(ToolResult {
                    text: format!("ran {} {}", key.0, key.1),
                    truncated: false,
                    withheld: false,
                    served_span: None,
                    past_eof: false,
                })
            })
        })
    }
}

async fn wait_launches(fake: &FakeExecutor, count: usize) {
    for _ in 0..4000 {
        if fake.launch_order.lock().expect("launch lock").len() >= count {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("executor never reached {count} launches");
}

fn direct_calls(specs: &[(&str, &str, &str)]) -> (Vec<ToolCall>, Vec<Option<Value>>) {
    let calls: Vec<ToolCall> = specs
        .iter()
        .map(|(id, name, args)| ToolCall {
            id: (*id).to_string(),
            name: (*name).to_string(),
            arguments: (*args).to_string(),
        })
        .collect();
    let parsed: Vec<Option<Value>> = calls
        .iter()
        .map(|call| {
            serde_json::from_str::<Value>(&call.arguments)
                .ok()
                .filter(Value::is_object)
        })
        .collect();
    (calls, parsed)
}

async fn run_direct_batch(
    fake: Arc<FakeExecutor>,
    specs: &[(&str, &str, &str)],
    width: usize,
) -> Vec<CallOutcome> {
    let (calls, parsed) = direct_calls(specs);
    execute_reply_batch(
        fake,
        &calls,
        &parsed,
        Arc::new(Semaphore::new(width)),
        &mut |_| LaunchGate::Proceed,
        &mut || LaunchGate::Proceed,
    )
    .await
    .expect("batch run")
}

/// P1 (wall): delays 30/50/70 ms at width 3 finish well under
/// the 150 ms serial sum; width 1 pays the full sum.
#[tokio::test]
async fn batch_wall_beats_sum_of_delays() {
    let specs = [
        ("c1", "read_file", r#"{"path":"a.txt"}"#),
        ("c2", "read_file", r#"{"path":"b.txt"}"#),
        ("c3", "read_file", r#"{"path":"c.txt"}"#),
    ];
    let make_fake = || {
        let mut fake = FakeExecutor::new();
        fake.script_delay(
            "read_file",
            r#"{"path":"a.txt"}"#,
            Duration::from_millis(30),
        );
        fake.script_delay(
            "read_file",
            r#"{"path":"b.txt"}"#,
            Duration::from_millis(50),
        );
        fake.script_delay(
            "read_file",
            r#"{"path":"c.txt"}"#,
            Duration::from_millis(70),
        );
        Arc::new(fake)
    };
    let wide_start = Instant::now();
    let wide = run_direct_batch(make_fake(), &specs, 3).await;
    let wide_elapsed = wide_start.elapsed();
    assert!(
        wide.iter()
            .all(|o| matches!(o, CallOutcome::Launched(Ok(_), _))),
        "all calls launched with results"
    );
    assert!(
        wide_elapsed < Duration::from_millis(140),
        "width-3 wall {wide_elapsed:?} must beat the 150 ms serial sum"
    );
    let serial_start = Instant::now();
    let _serial = run_direct_batch(make_fake(), &specs, 1).await;
    let serial_elapsed = serial_start.elapsed();
    assert!(
        serial_elapsed >= Duration::from_millis(140),
        "width-1 wall {serial_elapsed:?} must pay (nearly) the full delay sum"
    );
}

/// P6 (dedupe canonicalisation): same args with reordered keys
/// single-flight to one execution; different args execute.
#[tokio::test]
async fn batch_dedupe_canonicalises_argument_key_order() {
    let fake = Arc::new(FakeExecutor::new());
    let specs = [
        ("c1", "read_file", r#"{"path":"a.txt","mark":1}"#),
        ("c2", "read_file", r#"{"mark":1,"path":"a.txt"}"#),
        ("c3", "read_file", r#"{"path":"b.txt","mark":1}"#),
    ];
    let outcomes = run_direct_batch(Arc::clone(&fake), &specs, 3).await;
    assert!(matches!(outcomes[0], CallOutcome::Launched(Ok(_), _)));
    assert!(
        matches!(outcomes[1], CallOutcome::DuplicateOf(0)),
        "reordered-keys duplicate must single-flight to the leader"
    );
    assert!(matches!(outcomes[2], CallOutcome::Launched(Ok(_), _)));
    assert_eq!(
        fake.executions_of("read_file", r#"{"path":"a.txt","mark":1}"#),
        1
    );
    assert_eq!(
        fake.executions_of("read_file", r#"{"path":"b.txt","mark":1}"#),
        1
    );
}

/// P7 (semaphore bound + launch prefix): width 2 over six
/// delayed calls never exceeds two in flight, and launches
/// begin in reply order.
#[tokio::test]
async fn batch_semaphore_bounds_in_flight_in_reply_order() {
    let mut fake = FakeExecutor::new();
    let mut specs: Vec<(String, String, String)> = Vec::new();
    for i in 0..6 {
        let args = format!(r#"{{"path":"p{i}.txt"}}"#);
        fake.script_delay("read_file", &args, Duration::from_millis(40));
        specs.push((format!("c{i}"), "read_file".to_string(), args));
    }
    let spec_refs: Vec<(&str, &str, &str)> = specs
        .iter()
        .map(|(id, name, args)| (id.as_str(), name.as_str(), args.as_str()))
        .collect();
    let fake = Arc::new(fake);
    let outcomes = run_direct_batch(Arc::clone(&fake), &spec_refs, 2).await;
    assert_eq!(outcomes.len(), 6);
    assert!(outcomes
        .iter()
        .all(|o| matches!(o, CallOutcome::Launched(Ok(_), _))));
    let high = fake.high_water.load(Ordering::SeqCst);
    assert!(high <= 2, "in-flight high-water {high} exceeds width 2");
    let launches = fake.launch_order.lock().expect("launch lock").clone();
    assert_eq!(launches.len(), 6);
    assert_eq!(
        launches[..2],
        [
            fake_key("read_file", r#"{"path":"p0.txt"}"#),
            fake_key("read_file", r#"{"path":"p1.txt"}"#),
        ],
        "first launches must be the reply-order prefix"
    );
}

/// P8 (deadline freeze, scheduler side): width 1, leader gated
/// forever, gate freezes at the second call with Deadline —
/// launched-unfinished becomes a deadline slot, the rest
/// never launch. Served slots always equal emitted calls.
#[tokio::test]
async fn batch_deadline_freeze_marks_unfinished_and_unlaunched() {
    let mut fake = FakeExecutor::new();
    let gate = fake.script_gate("read_file", r#"{"path":"a.txt"}"#);
    let fake = Arc::new(fake);
    let specs = [
        ("c1", "read_file", r#"{"path":"a.txt"}"#),
        ("c2", "read_file", r#"{"path":"b.txt"}"#),
    ];
    let (calls, parsed) = direct_calls(&specs);
    let outcomes = execute_reply_batch(
        Arc::clone(&fake),
        &calls,
        &parsed,
        Arc::new(Semaphore::new(1)),
        &mut |idx| {
            if idx == 0 {
                LaunchGate::Proceed
            } else {
                LaunchGate::Freeze(FreezeKind::Deadline)
            }
        },
        &mut || LaunchGate::Proceed,
    )
    .await
    .expect("batch run");
    assert_eq!(outcomes.len(), 2, "served count equals emitted count");
    assert!(
        matches!(outcomes[0], CallOutcome::DeadlineUnfinished),
        "gated leader at deadline freeze must be deadline-unfinished"
    );
    assert!(
        matches!(outcomes[1], CallOutcome::NotLaunched),
        "call past the freeze must be unlaunched"
    );
    gate.notify_one();
}

/// P14 (panic isolation, scheduler side): a panicking leader
/// becomes a per-call error with fixed text (no payload), and
/// siblings still serve.
#[tokio::test]
async fn batch_panic_becomes_per_call_error_without_payload() {
    let mut fake = FakeExecutor::new();
    fake.script("read_file", r#"{"path":"a.txt"}"#, "alpha");
    fake.script_panic("read_file", r#"{"path":"b.txt"}"#);
    fake.script("read_file", r#"{"path":"c.txt"}"#, "charlie");
    let fake = Arc::new(fake);
    let specs = [
        ("c1", "read_file", r#"{"path":"a.txt"}"#),
        ("c2", "read_file", r#"{"path":"b.txt"}"#),
        ("c3", "read_file", r#"{"path":"c.txt"}"#),
    ];
    let outcomes = run_direct_batch(Arc::clone(&fake), &specs, 3).await;
    match &outcomes[0] {
        CallOutcome::Launched(Ok(out), _) => assert_eq!(out.text, "alpha"),
        other => panic!("leader A must serve Ok, got {other:?}"),
    }
    match &outcomes[1] {
        CallOutcome::Launched(Err(error), _) => {
            assert_eq!(error, "batched call failed internally")
        }
        other => panic!("panicking leader must become a per-call error, got {other:?}"),
    }
    match &outcomes[2] {
        CallOutcome::Launched(Ok(out), _) => assert_eq!(out.text, "charlie"),
        other => panic!("leader C must serve Ok, got {other:?}"),
    }
}

/// P13 (mixed eligibility, scheduler side): a non-read-only
/// call between eligible calls resolves inline with the exact
/// serial unknown-tool error, never launches, and does not
/// disturb eligible launch order.
#[tokio::test]
async fn batch_ineligible_call_resolves_inline_in_place() {
    let fake = Arc::new(FakeExecutor::new());
    let specs = [
        ("c1", "read_file", r#"{"path":"a.txt"}"#),
        ("c2", "frobnicate", r#"{"x":1}"#),
        ("c3", "search", r#"{"pattern":"needle"}"#),
    ];
    let outcomes = run_direct_batch(Arc::clone(&fake), &specs, 2).await;
    assert!(matches!(outcomes[0], CallOutcome::Launched(Ok(_), _)));
    match &outcomes[1] {
        CallOutcome::InlineError(error) => {
            assert!(
                error.contains("unknown tool frobnicate"),
                "inline error must match serial text, got {error}"
            );
            assert!(error.contains("arguments rejected"));
        }
        other => panic!("unknown tool must resolve inline, got {other:?}"),
    }
    assert!(matches!(outcomes[2], CallOutcome::Launched(Ok(_), _)));
    assert_eq!(fake.executions_of("frobnicate", r#"{"x":1}"#), 0);
    let launches = fake.launch_order.lock().expect("launch lock").clone();
    assert_eq!(
        launches,
        [
            fake_key("read_file", r#"{"path":"a.txt"}"#),
            fake_key("search", r#"{"pattern":"needle"}"#),
        ],
        "eligible launches stay in reply order around the inline call"
    );
}

/// P18 (run-wide semaphore): two concurrent batches sharing
/// one semaphore never exceed its permits in flight.
#[tokio::test]
async fn batch_shared_semaphore_bounds_concurrent_batches() {
    let mut fake = FakeExecutor::new();
    for path in ["a.txt", "b.txt", "c.txt", "d.txt"] {
        fake.script_delay(
            "read_file",
            &format!(r#"{{"path":"{path}"}}"#),
            Duration::from_millis(40),
        );
    }
    let fake = Arc::new(fake);
    let sema = Arc::new(Semaphore::new(2));
    let specs_one = [
        ("c1", "read_file", r#"{"path":"a.txt"}"#),
        ("c2", "read_file", r#"{"path":"b.txt"}"#),
    ];
    let specs_two = [
        ("c1", "read_file", r#"{"path":"c.txt"}"#),
        ("c2", "read_file", r#"{"path":"d.txt"}"#),
    ];
    let (calls_one, parsed_one) = direct_calls(&specs_one);
    let (calls_two, parsed_two) = direct_calls(&specs_two);
    let mut gate_one = |_| LaunchGate::Proceed;
    let mut launch_one = || LaunchGate::Proceed;
    let run_one = execute_reply_batch(
        Arc::clone(&fake),
        &calls_one,
        &parsed_one,
        Arc::clone(&sema),
        &mut gate_one,
        &mut launch_one,
    );
    let mut gate_two = |_| LaunchGate::Proceed;
    let mut launch_two = || LaunchGate::Proceed;
    let run_two = execute_reply_batch(
        Arc::clone(&fake),
        &calls_two,
        &parsed_two,
        Arc::clone(&sema),
        &mut gate_two,
        &mut launch_two,
    );
    let (out_one, out_two) = tokio::join!(run_one, run_two);
    assert!(out_one
        .expect("batch one")
        .iter()
        .all(|o| matches!(o, CallOutcome::Launched(Ok(_), _))));
    assert!(out_two
        .expect("batch two")
        .iter()
        .all(|o| matches!(o, CallOutcome::Launched(Ok(_), _))));
    let high = fake.high_water.load(Ordering::SeqCst);
    assert!(
        high <= 2,
        "shared-semaphore high-water {high} exceeds 2 permits"
    );
}

/// P15 (registry): the read-only allowlist is exactly the
/// current tool surface.
#[test]
fn batch_read_only_allowlist_matches_tool_defs() {
    let defs = RepoTools::tool_defs();
    let mut names: Vec<String> = defs.iter().map(|d| d.name.clone()).collect();
    for name in &names {
        assert!(is_read_only_tool(name), "{name} must be classified");
    }
    names.sort();
    assert_eq!(
        names,
        ["file_diff", "list_files", "read_file", "search"],
        "v1 tool surface pin"
    );
    assert!(!is_read_only_tool("frobnicate"));
    assert!(!is_read_only_tool(""));
}

fn tool_reply(calls: &[(&str, &str, &str)]) -> ChatResponse {
    ChatResponse {
        content: None,
        tool_calls: calls
            .iter()
            .map(|(id, name, args)| ToolCall {
                id: (*id).to_string(),
                name: (*name).to_string(),
                arguments: (*args).to_string(),
            })
            .collect(),
        raw_message: None,
        usage: None,
        model: "fake-model".to_string(),
        finish_reason: Some("tool_calls".to_string()),
        http_attempts: 0,
        retry_sleep_ms: 0,
    }
}

fn batch_budgets() -> LoopBudgets {
    let mut budgets = LoopBudgets::tiered(1, 10);
    budgets.max_rounds = 4;
    budgets.max_tokens = 0;
    budgets.tool_batching = true;
    budgets
}

fn serial_budgets() -> LoopBudgets {
    let mut budgets = batch_budgets();
    budgets.tool_batching = false;
    budgets
}

async fn run_loop_with<E: ToolExecutor + 'static>(
    h: &Harness,
    executor: &Arc<E>,
    responses: Vec<ChatResponse>,
    budgets: LoopBudgets,
    cancel: Option<CancellationToken>,
    batch_width: usize,
) -> (Result<FinderOutcome, LaneFailure>, Vec<ChatRequest>) {
    let prep = prep_for(h).await;
    let client = FakeClient::laned(responses, Vec::new(), Vec::new(), Vec::new());
    let finder_inputs = FinderInputs {
        voice_cfg: &h.cfg,
        secret: None,
        cancel,
        instruction: None,
        deadline: budgets.deadline,
        leg_weights: LegWeights::FACE,
    };
    let batch = budgets.tool_batching.then(|| BatchContext {
        executor: Arc::clone(executor),
        sema: Arc::new(Semaphore::new(batch_width.max(1))),
    });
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
        None,
        executor.as_ref(),
        batch.as_ref(),
        None,
    )
    .await;
    let requests = client.requests.lock().expect("requests lock").clone();
    (outcome, requests)
}

/// Served tool-result texts of the request at `round` (the
/// second send carries round 1's tool results), in order.
fn served_tool_texts(requests: &[ChatRequest], round: usize) -> Vec<String> {
    requests[round]
        .messages
        .iter()
        .filter(|message| message.tool_call_id.is_some())
        .map(|message| message.content.clone().unwrap_or_default())
        .collect()
}

/// In-test order digest: one line per served
/// call in reply order over the assistant tool-calls zipped
/// with their tool-result messages. In-process hash — only
/// serial-vs-batched equality is pinned here.
fn order_digest(messages: &[ChatMessage]) -> String {
    use std::hash::{Hash, Hasher};
    let mut calls: Vec<(String, String)> = Vec::new();
    let mut results: Vec<String> = Vec::new();
    for message in messages {
        if let Some(tool_calls) = &message.tool_calls {
            for call in tool_calls {
                calls.push((call.name.clone(), call.arguments.clone()));
            }
        }
        if message.tool_call_id.is_some() {
            results.push(message.content.clone().unwrap_or_default());
        }
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for ((name, arguments), text) in calls.iter().zip(results.iter()) {
        let parsed: Value = serde_json::from_str(arguments).unwrap_or(Value::Null);
        let line = format!(
            "{name}|{}|{}|{}|{}",
            canonical_for_test(&parsed),
            if text.starts_with("[tool error]") {
                "err"
            } else {
                "ok"
            },
            text.len(),
            text.contains("[result truncated by the tool]"),
        );
        line.hash(&mut hasher);
    }
    format!("{:016x}", hasher.finish())
}

fn loop_stats(outcome: &FinderOutcome) -> caduceus::review::engine::finder::FinderLoopStats {
    outcome
        .loop_stats
        .clone()
        .expect("loop lane stamps loop stats")
}

/// P2 (order + byte-identity): gated leaders released in
/// reverse completion order still serve byte-identically to
/// the serial control, digest included.
#[tokio::test]
async fn batch_served_order_matches_serial_under_reverse_completion() {
    let root = tempdir("batch-order");
    let h = harness(&root).await;
    let specs = [
        ("c1", "read_file", r#"{"path":"a.txt"}"#),
        ("c2", "read_file", r#"{"path":"b.txt"}"#),
        ("c3", "read_file", r#"{"path":"c.txt"}"#),
    ];
    let responses = || vec![tool_reply(&specs), synth_empty_finder()];

    // Serial control (no gates: executions run one at a time).
    let mut serial_fake = FakeExecutor::new();
    serial_fake.script("read_file", r#"{"path":"a.txt"}"#, "alpha");
    serial_fake.script("read_file", r#"{"path":"b.txt"}"#, "bravo");
    serial_fake.script("read_file", r#"{"path":"c.txt"}"#, "charlie");
    let serial_fake = Arc::new(serial_fake);
    let (serial_outcome, serial_requests) =
        run_loop_with(&h, &serial_fake, responses(), serial_budgets(), None, 3).await;
    let serial_outcome = serial_outcome.expect("serial lane");
    assert_eq!(loop_stats(&serial_outcome).executed_calls, 3);

    // Batched: all three launch, complete in reverse order.
    let mut batched_fake = FakeExecutor::new();
    batched_fake.script("read_file", r#"{"path":"a.txt"}"#, "alpha");
    batched_fake.script("read_file", r#"{"path":"b.txt"}"#, "bravo");
    batched_fake.script("read_file", r#"{"path":"c.txt"}"#, "charlie");
    let gate_a = batched_fake.script_gate("read_file", r#"{"path":"a.txt"}"#);
    let gate_b = batched_fake.script_gate("read_file", r#"{"path":"b.txt"}"#);
    let gate_c = batched_fake.script_gate("read_file", r#"{"path":"c.txt"}"#);
    let batched_fake = Arc::new(batched_fake);
    let prep = prep_for(&h).await;
    let client = Arc::new(FakeClient::laned(
        responses(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
    ));
    let task_fake = Arc::clone(&batched_fake);
    let task_client = Arc::clone(&client);
    let task = tokio::spawn(async move {
        let budgets = batch_budgets();
        let finder_inputs = FinderInputs {
            voice_cfg: &h.cfg,
            secret: None,
            cancel: None,
            instruction: None,
            deadline: budgets.deadline,
            leg_weights: LegWeights::FACE,
        };
        let batch = BatchContext {
            executor: Arc::clone(&task_fake),
            sema: Arc::new(Semaphore::new(3)),
        };
        run_finder_loop_with(
            &*task_client,
            "fake-model",
            &prep,
            &h.tools,
            &finder_inputs,
            budgets,
            false,
            &LANES[0],
            0,
            None,
            task_fake.as_ref(),
            Some(&batch),
            None,
        )
        .await
    });
    wait_launches(&batched_fake, 3).await;
    gate_c.notify_one();
    gate_b.notify_one();
    gate_a.notify_one();
    let batched_outcome = task.await.expect("loop task").expect("batched lane");
    let batched_requests = client.requests.lock().expect("requests lock").clone();

    let serial_round_two = &serial_requests[1];
    let batched_round_two = &batched_requests[1];
    assert_eq!(
        serde_json::to_string(&batched_round_two.messages).expect("serialise batched"),
        serde_json::to_string(&serial_round_two.messages).expect("serialise serial"),
        "round-2 served messages must be byte-identical serial vs batched"
    );
    assert_eq!(
        order_digest(&batched_round_two.messages),
        order_digest(&serial_round_two.messages),
        "order digest must match under reverse completion"
    );
    assert_eq!(loop_stats(&batched_outcome).executed_calls, 3);
}

/// P3 (paths_read equality): mixed read_file/file_diff batch
/// serves the identical paths_read inventory as serial.
#[tokio::test]
async fn batch_paths_read_matches_serial() {
    let root = tempdir("batch-paths");
    let h = harness(&root).await;
    let specs = [
        ("c1", "read_file", r#"{"path":"src/main.rs"}"#),
        ("c2", "file_diff", r#"{"path":"src/main.rs"}"#),
        ("c3", "read_file", r#"{"path":"src/other.rs"}"#),
    ];
    let responses = || vec![tool_reply(&specs), synth_empty_finder()];
    let make_fake = || {
        let mut fake = FakeExecutor::new();
        fake.script("read_file", r#"{"path":"src/main.rs"}"#, "main body");
        fake.script("file_diff", r#"{"path":"src/main.rs"}"#, "main diff");
        fake.script("read_file", r#"{"path":"src/other.rs"}"#, "other body");
        Arc::new(fake)
    };
    let (serial_outcome, _) =
        run_loop_with(&h, &make_fake(), responses(), serial_budgets(), None, 3).await;
    let (batched_outcome, _) =
        run_loop_with(&h, &make_fake(), responses(), batch_budgets(), None, 3).await;
    let serial_paths = loop_stats(&serial_outcome.expect("serial lane")).paths_read;
    let batched_paths = loop_stats(&batched_outcome.expect("batched lane")).paths_read;
    assert_eq!(batched_paths, serial_paths);
    assert_eq!(batched_paths, ["src/main.rs", "src/other.rs"]);
}

/// P4 (error isolation): a scripted middle Err serves the
/// serial error row while siblings serve normally; stats
/// match the serial control.
#[tokio::test]
async fn batch_error_isolation_matches_serial() {
    let root = tempdir("batch-error");
    let h = harness(&root).await;
    let specs = [
        ("c1", "read_file", r#"{"path":"a.txt"}"#),
        ("c2", "read_file", r#"{"path":"b.txt"}"#),
        ("c3", "read_file", r#"{"path":"c.txt"}"#),
    ];
    let responses = || vec![tool_reply(&specs), synth_empty_finder()];
    let make_fake = || {
        let mut fake = FakeExecutor::new();
        fake.script("read_file", r#"{"path":"a.txt"}"#, "alpha");
        fake.script_err("read_file", r#"{"path":"b.txt"}"#, "boom middle");
        fake.script("read_file", r#"{"path":"c.txt"}"#, "charlie");
        Arc::new(fake)
    };
    let (serial_outcome, serial_requests) =
        run_loop_with(&h, &make_fake(), responses(), serial_budgets(), None, 3).await;
    let (batched_outcome, batched_requests) =
        run_loop_with(&h, &make_fake(), responses(), batch_budgets(), None, 3).await;
    let batched_texts = served_tool_texts(&batched_requests, 1);
    assert_eq!(batched_texts.len(), 3);
    assert_eq!(batched_texts[1], "[tool error] boom middle");
    assert!(batched_texts[0].contains("alpha"));
    assert!(batched_texts[2].contains("charlie"));
    assert_eq!(
        serde_json::to_string(&batched_requests[1].messages).expect("serialise"),
        serde_json::to_string(&serial_requests[1].messages).expect("serialise"),
        "error row and siblings must match serial bytes"
    );
    let serial_stats = loop_stats(&serial_outcome.expect("serial lane"));
    let batched_stats = loop_stats(&batched_outcome.expect("batched lane"));
    assert_eq!(batched_stats.executed_calls, 3);
    assert_eq!(
        batched_stats.results_empty_or_error,
        serial_stats.results_empty_or_error
    );
    assert_eq!(batched_stats.results_empty_or_error, 1);
}

/// P5 (dedupe single-flight at the loop): 3 identical + 1
/// distinct execute twice, serve four rows, count two
/// executed calls, and serve duplicate text identical to the
/// leader's (messages byte-equal to serial).
#[tokio::test]
async fn batch_dedupe_single_flight_counts_leaders_only() {
    let root = tempdir("batch-dedupe");
    let h = harness(&root).await;
    let specs = [
        ("c1", "read_file", r#"{"path":"src/main.rs"}"#),
        ("c2", "read_file", r#"{"path":"src/main.rs"}"#),
        ("c3", "read_file", r#"{"path":"src/main.rs"}"#),
        ("c4", "read_file", r#"{"path":"src/other.rs"}"#),
    ];
    let responses = || vec![tool_reply(&specs), synth_empty_finder()];
    let make_fake = || {
        let mut fake = FakeExecutor::new();
        fake.script("read_file", r#"{"path":"src/main.rs"}"#, "main body");
        fake.script("read_file", r#"{"path":"src/other.rs"}"#, "other body");
        Arc::new(fake)
    };
    let batched_fake = make_fake();
    let (batched_outcome, batched_requests) =
        run_loop_with(&h, &batched_fake, responses(), batch_budgets(), None, 4).await;
    let batched_outcome = batched_outcome.expect("batched lane");
    assert_eq!(
        batched_fake.executions_of("read_file", r#"{"path":"src/main.rs"}"#),
        1,
        "identical calls single-flight to one execution"
    );
    assert_eq!(
        batched_fake.executions_of("read_file", r#"{"path":"src/other.rs"}"#),
        1
    );
    let stats = loop_stats(&batched_outcome);
    assert_eq!(stats.executed_calls, 2, "only leaders count as executed");
    assert_eq!(stats.duplicate_reads_stubbed, 2, "two duplicates stubbed");
    let texts = served_tool_texts(&batched_requests, 1);
    assert_eq!(texts.len(), 4, "four served rows for four emitted calls");
    assert!(
        texts[1].contains("[duplicate read:") && texts[1].contains("call c1"),
        "first duplicate stubs back to leader: {}",
        texts[1]
    );
    assert!(
        texts[2].contains("[duplicate read:") && texts[2].contains("call c1"),
        "second duplicate stubs back to leader: {}",
        texts[2]
    );

    let (_serial_outcome, serial_requests) =
        run_loop_with(&h, &make_fake(), responses(), serial_budgets(), None, 4).await;
    assert_eq!(
        serde_json::to_string(&batched_requests[1].messages).expect("serialise"),
        serde_json::to_string(&serial_requests[1].messages).expect("serialise"),
        "deduped serves must match serial served bytes"
    );
}

/// P9 (cancel): a pre-cancelled token aborts at the round
/// head (nothing sent, nothing executed); a mid-batch cancel
/// aborts at the next launch/collect checkpoint with no
/// further model send.
#[tokio::test]
async fn batch_cancelled_token_aborts_before_launch() {
    let root = tempdir("batch-cancel");
    let h = harness(&root).await;
    let specs = [
        ("c1", "read_file", r#"{"path":"a.txt"}"#),
        ("c2", "read_file", r#"{"path":"b.txt"}"#),
    ];
    let fake = Arc::new(FakeExecutor::new());
    let token = CancellationToken::new();
    token.cancel();
    let (outcome, requests) = run_loop_with(
        &h,
        &fake,
        vec![tool_reply(&specs), synth_empty_finder()],
        batch_budgets(),
        Some(token),
        2,
    )
    .await;
    let failure = outcome.expect_err("cancelled lane must fail");
    assert!(
        matches!(failure.error, CaduceusError::Cancelled),
        "cancelled batch must surface LaneFailure::Cancelled shape"
    );
    assert_eq!(fake.executions_of("read_file", r#"{"path":"a.txt"}"#), 0);
    assert!(
        requests.is_empty(),
        "pre-cancelled lane must not send at all"
    );

    // Mid-batch: width 1, leader gated; cancel lands while it
    // is in flight, then the gate releases. Whether abort is
    // observed at the next launch gate or the collect
    // checkpoint, the lane fails cancelled with no further
    // model send (only the round-1 send happened).
    let mut fake = FakeExecutor::new();
    let gate = fake.script_gate("read_file", r#"{"path":"a.txt"}"#);
    let fake = Arc::new(fake);
    let token = CancellationToken::new();
    let prep = prep_for(&h).await;
    let client = Arc::new(FakeClient::laned(
        vec![tool_reply(&specs), synth_empty_finder()],
        Vec::new(),
        Vec::new(),
        Vec::new(),
    ));
    let task_fake = Arc::clone(&fake);
    let task_client = Arc::clone(&client);
    let task_token = token.clone();
    let task = tokio::spawn(async move {
        let budgets = batch_budgets();
        let finder_inputs = FinderInputs {
            voice_cfg: &h.cfg,
            secret: None,
            cancel: Some(task_token),
            instruction: None,
            deadline: budgets.deadline,
            leg_weights: LegWeights::FACE,
        };
        let batch = BatchContext {
            executor: Arc::clone(&task_fake),
            sema: Arc::new(Semaphore::new(1)),
        };
        run_finder_loop_with(
            &*task_client,
            "fake-model",
            &prep,
            &h.tools,
            &finder_inputs,
            budgets,
            false,
            &LANES[0],
            0,
            None,
            task_fake.as_ref(),
            Some(&batch),
            None,
        )
        .await
    });
    wait_launches(&fake, 1).await;
    token.cancel();
    gate.notify_one();
    let failure = task
        .await
        .expect("loop task")
        .expect_err("mid-batch cancel must fail the lane");
    assert!(matches!(failure.error, CaduceusError::Cancelled));
    assert_eq!(fake.executions_of("read_file", r#"{"path":"a.txt"}"#), 1);
    assert_eq!(
        client.requests.lock().expect("requests lock").len(),
        1,
        "no model send after cancel"
    );
}

/// P10 (malformed/unknown inline at the loop): served rows
/// are serial-identical, executed counting preserved, and
/// eligible siblings still batch around them.
#[tokio::test]
async fn batch_malformed_and_unknown_match_serial_rows() {
    let root = tempdir("batch-inline");
    let h = harness(&root).await;
    let specs = [
        ("c1", "read_file", r#"{"path":"a.txt"}"#),
        ("c2", "read_file", "{not json"),
        ("c3", "frobnicate", r#"{"x":1}"#),
        ("c4", "search", r#"{"pattern":"needle"}"#),
    ];
    let responses = || vec![tool_reply(&specs), synth_empty_finder()];
    let make_fake = || {
        let mut fake = FakeExecutor::new();
        fake.script("read_file", r#"{"path":"a.txt"}"#, "alpha");
        fake.script("search", r#"{"pattern":"needle"}"#, "hit");
        Arc::new(fake)
    };
    let batched_fake = make_fake();
    let (batched_outcome, batched_requests) =
        run_loop_with(&h, &batched_fake, responses(), batch_budgets(), None, 4).await;
    let (serial_outcome, serial_requests) =
        run_loop_with(&h, &make_fake(), responses(), serial_budgets(), None, 4).await;
    assert_eq!(
        serde_json::to_string(&batched_requests[1].messages).expect("serialise"),
        serde_json::to_string(&serial_requests[1].messages).expect("serialise"),
        "inline rows must be serial-identical"
    );
    let texts = served_tool_texts(&batched_requests, 1);
    assert_eq!(texts.len(), 4);
    assert!(
        texts[1].contains("arguments are not a JSON object"),
        "malformed row: {}",
        texts[1]
    );
    assert!(
        texts[2].contains("unknown tool frobnicate"),
        "unknown row: {}",
        texts[2]
    );
    let batched_stats = loop_stats(&batched_outcome.expect("batched lane"));
    let serial_stats = loop_stats(&serial_outcome.expect("serial lane"));
    assert_eq!(batched_stats.executed_calls, 4);
    assert_eq!(batched_stats.executed_calls, serial_stats.executed_calls);
    assert_eq!(
        batched_fake.executions_of("read_file", r#"{"path":"a.txt"}"#),
        1
    );
    assert_eq!(
        batched_fake.executions_of("search", r#"{"pattern":"needle"}"#),
        1
    );
}

/// P11a (call budget): remaining budget 2 against a batch of
/// 4 launches two and stubs two with the serial stub text.
#[tokio::test]
async fn batch_call_budget_stubs_unlaunched_tail() {
    let root = tempdir("batch-callbudget");
    let h = harness(&root).await;
    let specs = [
        ("c1", "read_file", r#"{"path":"a.txt"}"#),
        ("c2", "read_file", r#"{"path":"b.txt"}"#),
        ("c3", "read_file", r#"{"path":"c.txt"}"#),
        ("c4", "read_file", r#"{"path":"d.txt"}"#),
    ];
    let mut budgets = batch_budgets();
    budgets.max_calls = 2;
    let fake = Arc::new(FakeExecutor::new());
    let (outcome, requests) = run_loop_with(
        &h,
        &fake,
        vec![tool_reply(&specs), synth_empty_finder()],
        budgets,
        None,
        4,
    )
    .await;
    let stats = loop_stats(&outcome.expect("batched lane"));
    assert_eq!(stats.executed_calls, 2);
    assert_eq!(stats.stubbed_calls, 2);
    let texts = served_tool_texts(&requests, 1);
    assert_eq!(texts.len(), 4);
    assert_eq!(texts[2], "[tool error] budget exhausted; call not executed");
    assert_eq!(texts[3], "[tool error] budget exhausted; call not executed");
    assert_eq!(fake.executions_of("read_file", r#"{"path":"c.txt"}"#), 0);
    assert_eq!(fake.executions_of("read_file", r#"{"path":"d.txt"}"#), 0);
}

/// P11b (tool bytes): a large first serve breaks at the same
/// index as serial; remainder stubs and stats match serial.
#[tokio::test]
async fn batch_tool_bytes_break_matches_serial() {
    let root = tempdir("batch-toolbytes");
    let h = harness(&root).await;
    let specs = [
        ("c1", "read_file", r#"{"path":"a.txt"}"#),
        ("c2", "read_file", r#"{"path":"b.txt"}"#),
        ("c3", "read_file", r#"{"path":"c.txt"}"#),
    ];
    let responses = || vec![tool_reply(&specs), synth_empty_finder()];
    let make_fake = || {
        let mut fake = FakeExecutor::new();
        fake.script("read_file", r#"{"path":"a.txt"}"#, &"x".repeat(500));
        fake.script("read_file", r#"{"path":"b.txt"}"#, "bravo");
        fake.script("read_file", r#"{"path":"c.txt"}"#, "charlie");
        Arc::new(fake)
    };
    // Measure the first served text length under a huge cap.
    let (_control_outcome, control_requests) =
        run_loop_with(&h, &make_fake(), responses(), serial_budgets(), None, 3).await;
    let first_len = served_tool_texts(&control_requests, 1)[0].len();
    let mut capped = batch_budgets();
    capped.max_tool_bytes = first_len;
    let (batched_outcome, batched_requests) =
        run_loop_with(&h, &make_fake(), responses(), capped, None, 3).await;
    let mut capped_serial = serial_budgets();
    capped_serial.max_tool_bytes = first_len;
    let (serial_outcome, serial_requests) =
        run_loop_with(&h, &make_fake(), responses(), capped_serial, None, 3).await;
    assert_eq!(
        serde_json::to_string(&batched_requests[1].messages).expect("serialise"),
        serde_json::to_string(&serial_requests[1].messages).expect("serialise"),
        "tool-bytes break point and stubs must match serial"
    );
    let batched_stats = loop_stats(&batched_outcome.expect("batched lane"));
    let serial_stats = loop_stats(&serial_outcome.expect("serial lane"));
    assert_eq!(batched_stats.executed_calls, 1);
    assert_eq!(batched_stats.executed_calls, serial_stats.executed_calls);
    assert_eq!(batched_stats.stubbed_calls, serial_stats.stubbed_calls);
    assert_eq!(batched_stats.paths_read, serial_stats.paths_read);
}

/// P17 (ECHO fold, batched): unique leader spans fold
/// Σ−max into batch_saving_ms; duplicates push no span;
/// tool_rounds counts the round once.
#[tokio::test]
async fn batch_echo_fold_counts_unique_leader_spans() {
    let root = tempdir("batch-echo");
    let h = harness(&root).await;
    let specs = [
        ("c1", "read_file", r#"{"path":"a.txt"}"#),
        ("c2", "read_file", r#"{"path":"b.txt"}"#),
        ("c3", "read_file", r#"{"path":"c.txt"}"#),
        ("c4", "read_file", r#"{"path":"a.txt"}"#),
    ];
    let mut fake = FakeExecutor::new();
    fake.script_delay(
        "read_file",
        r#"{"path":"a.txt"}"#,
        Duration::from_millis(60),
    );
    fake.script_delay(
        "read_file",
        r#"{"path":"b.txt"}"#,
        Duration::from_millis(100),
    );
    fake.script_delay(
        "read_file",
        r#"{"path":"c.txt"}"#,
        Duration::from_millis(140),
    );
    let fake = Arc::new(fake);
    let (outcome, _requests) = run_loop_with(
        &h,
        &fake,
        vec![tool_reply(&specs), synth_empty_finder()],
        batch_budgets(),
        None,
        3,
    )
    .await;
    let stats = loop_stats(&outcome.expect("batched lane"));
    assert_eq!(stats.tool_rounds, 1, "one tool round folds once");
    assert_eq!(stats.executed_calls, 3, "duplicate does not execute");
    // Unique spans 60/100/140: Σ−max = 160 (+ overshoot).
    // A duplicate span would push it to 190+ε; bound below
    // that with overshoot headroom.
    let saving = stats.batch_saving_ms.expect("echo saving stamped");
    assert!(
        (150..=185).contains(&saving),
        "batch_saving_ms {saving} must be Σ−max over unique spans (~160)"
    );
    let exec_ms = stats.tool_exec_ms.expect("echo tool wall stamped");
    assert!(
        exec_ms >= 280,
        "tool_exec_ms {exec_ms} must sum leader spans"
    );
}

/// P14 (panic isolation at the loop): the panicking slot
/// serves the fixed internal-error row; siblings serve.
#[tokio::test]
async fn batch_panic_serves_fixed_error_row() {
    let root = tempdir("batch-panic");
    let h = harness(&root).await;
    let specs = [
        ("c1", "read_file", r#"{"path":"a.txt"}"#),
        ("c2", "read_file", r#"{"path":"b.txt"}"#),
        ("c3", "read_file", r#"{"path":"c.txt"}"#),
    ];
    let mut fake = FakeExecutor::new();
    fake.script("read_file", r#"{"path":"a.txt"}"#, "alpha");
    fake.script_panic("read_file", r#"{"path":"b.txt"}"#);
    fake.script("read_file", r#"{"path":"c.txt"}"#, "charlie");
    let fake = Arc::new(fake);
    let (outcome, requests) = run_loop_with(
        &h,
        &fake,
        vec![tool_reply(&specs), synth_empty_finder()],
        batch_budgets(),
        None,
        3,
    )
    .await;
    let stats = loop_stats(&outcome.expect("batched lane"));
    assert_eq!(stats.executed_calls, 3);
    let texts = served_tool_texts(&requests, 1);
    assert_eq!(texts.len(), 3);
    assert_eq!(texts[1], "[tool error] batched call failed internally");
    assert!(texts[0].contains("alpha"));
    assert!(texts[2].contains("charlie"));
}

/// P12 (flag-off identity, real tools): with batching off the
/// serial loop over the real mirror serves the tool round
/// exactly as before (the wider pre-existing suite pins the
/// full baseline).
#[tokio::test]
async fn serial_real_tools_round_serves_file_content() {
    let root = tempdir("batch-serial-real");
    let h = harness(&root).await;
    let executor = Arc::new(RepoToolExecutor {
        tools: h.tools.clone(),
    });
    let specs = [("c1", "read_file", r#"{"path":"src/main.rs"}"#)];
    let (outcome, requests) = run_loop_with(
        &h,
        &executor,
        vec![tool_reply(&specs), synth_empty_finder()],
        serial_budgets(),
        None,
        1,
    )
    .await;
    let stats = loop_stats(&outcome.expect("serial real lane"));
    assert_eq!(stats.executed_calls, 1);
    let texts = served_tool_texts(&requests, 1);
    assert_eq!(texts.len(), 1);
    assert!(
        texts[0].contains("fn main"),
        "real read_file serve must carry file content: {}",
        texts[0]
    );
}

#[tokio::test]
async fn batch_duplicate_calls_respect_max_calls_parity_with_serial() {
    // Intra-round parity: max_calls = 2 on [a, a, b] must freeze
    // and stub `b` in both batched and serial modes (duplicates
    // cannot bypass max_calls).
    let root = tempdir("batch-dup-maxcalls-intra");
    let h = harness(&root).await;
    let specs = [
        ("c1", "read_file", r#"{"path":"a.txt"}"#),
        ("c2", "read_file", r#"{"path":"a.txt"}"#),
        ("c3", "read_file", r#"{"path":"b.txt"}"#),
    ];
    let make_fake = || {
        let mut fake = FakeExecutor::new();
        fake.script("read_file", r#"{"path":"a.txt"}"#, "alpha");
        fake.script("read_file", r#"{"path":"b.txt"}"#, "bravo");
        Arc::new(fake)
    };
    let mut b_budgets = batch_budgets();
    b_budgets.max_calls = 2;
    let mut s_budgets = serial_budgets();
    s_budgets.max_calls = 2;

    let batched_fake = make_fake();
    let (batched_out, batched_reqs) = run_loop_with(
        &h,
        &batched_fake,
        vec![tool_reply(&specs), synth_empty_finder()],
        b_budgets,
        None,
        4,
    )
    .await;
    let serial_fake = make_fake();
    let (serial_out, serial_reqs) = run_loop_with(
        &h,
        &serial_fake,
        vec![tool_reply(&specs), synth_empty_finder()],
        s_budgets,
        None,
        4,
    )
    .await;

    let batched_stats = loop_stats(&batched_out.expect("batched lane"));
    let serial_stats = loop_stats(&serial_out.expect("serial lane"));
    assert_eq!(
        batched_stats.stubbed_calls, 1,
        "b.txt stubbed at max_calls=2"
    );
    assert_eq!(batched_stats.stubbed_calls, serial_stats.stubbed_calls);
    assert_eq!(
        batched_fake.executions_of("read_file", r#"{"path":"a.txt"}"#),
        1,
        "a.txt still single-flights to one execution"
    );
    assert_eq!(
        batched_fake.executions_of("read_file", r#"{"path":"b.txt"}"#),
        0,
        "b.txt never executed past max_calls"
    );
    assert_eq!(
        serde_json::to_string(&batched_reqs[1].messages).expect("serialise"),
        serde_json::to_string(&serial_reqs[1].messages).expect("serialise"),
        "batched and serial served messages match byte-for-byte"
    );

    // Cross-round parity: round 1 runs [a, a] (consuming both
    // calls of max_calls = 2); round 2's [b] must freeze and stub.
    let round1 = [
        ("c1", "read_file", r#"{"path":"a.txt"}"#),
        ("c2", "read_file", r#"{"path":"a.txt"}"#),
    ];
    let round2 = [("c3", "read_file", r#"{"path":"b.txt"}"#)];
    let cross_fake = make_fake();
    let (cross_out, cross_reqs) = run_loop_with(
        &h,
        &cross_fake,
        vec![
            tool_reply(&round1),
            tool_reply(&round2),
            synth_empty_finder(),
        ],
        b_budgets,
        None,
        4,
    )
    .await;
    let cross_stats = loop_stats(&cross_out.expect("cross-round batched lane"));
    assert_eq!(
        cross_stats.stubbed_calls, 1,
        "round 2 call stubbed because round 1 duplicates spent max_calls"
    );
    assert_eq!(
        cross_fake.executions_of("read_file", r#"{"path":"b.txt"}"#),
        0
    );
    let r2_texts = served_tool_texts(&cross_reqs, 2);
    assert_eq!(
        r2_texts.len(),
        3,
        "two round-1 serves plus one round-2 stub"
    );
    assert_eq!(
        r2_texts[2],
        "[tool error] budget exhausted; call not executed"
    );
}

fn tool_round_request(requests: &[ChatRequest]) -> &ChatRequest {
    requests
        .iter()
        .find(|request| !request.tools.is_empty())
        .expect("finder tool round")
}

#[tokio::test]
async fn tool_batching_true_sends_parallel_and_runs_batch() {
    let root = tempdir("batch-parallel-on");
    let h = harness(&root).await;
    assert!(
        !caduceus::infra::config::tool_batching(&h.cfg),
        "harness uses test_defaults; flag must ride budgets"
    );
    let specs = [
        ("c1", "read_file", r#"{"path":"a.txt"}"#),
        ("c2", "read_file", r#"{"path":"b.txt"}"#),
        ("c3", "read_file", r#"{"path":"c.txt"}"#),
    ];
    let mut fake = FakeExecutor::new();
    for (_, _, args) in &specs {
        fake.script("read_file", args, "ok");
        fake.script_delay("read_file", args, Duration::from_millis(40));
    }
    let fake = Arc::new(fake);
    let (outcome, requests) = run_loop_with(
        &h,
        &fake,
        vec![tool_reply(&specs), synth_empty_finder()],
        batch_budgets(),
        None,
        3,
    )
    .await;
    let outcome = outcome.expect("batched lane");
    assert_eq!(
        tool_round_request(&requests).parallel_tool_calls,
        Some(true)
    );
    let high = fake.high_water.load(Ordering::SeqCst);
    assert!(
        high > 1,
        "execute_reply_batch must launch concurrently, high-water {high}"
    );
    assert_eq!(loop_stats(&outcome).max_batch_width, 3);
}

#[tokio::test]
async fn tool_batching_false_sends_false_and_runs_serial() {
    let root = tempdir("batch-parallel-off");
    let h = harness(&root).await;
    let specs = [
        ("c1", "read_file", r#"{"path":"a.txt"}"#),
        ("c2", "read_file", r#"{"path":"b.txt"}"#),
        ("c3", "read_file", r#"{"path":"c.txt"}"#),
    ];
    let mut fake = FakeExecutor::new();
    for (_, _, args) in &specs {
        fake.script("read_file", args, "ok");
        fake.script_delay("read_file", args, Duration::from_millis(40));
    }
    let fake = Arc::new(fake);
    let (outcome, requests) = run_loop_with(
        &h,
        &fake,
        vec![tool_reply(&specs), synth_empty_finder()],
        serial_budgets(),
        None,
        3,
    )
    .await;
    let outcome = outcome.expect("serial lane");
    assert_eq!(
        tool_round_request(&requests).parallel_tool_calls,
        Some(false)
    );
    assert_eq!(
        fake.high_water.load(Ordering::SeqCst),
        1,
        "serial dispatch must never overlap executions"
    );
    assert_eq!(loop_stats(&outcome).max_batch_width, 3);
}
