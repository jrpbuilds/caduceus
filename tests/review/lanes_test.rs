//! Lane pins: recording fake with per-lane
//! queues and in-flight tracking, over a real mirror. Pins
//! the exhaustive category partition, off-lane drop accounting
//! and its precedence over the stage-2 tests cap, the per-lane
//! keep cap on both finder paths, the non-binding 3-of-3
//! semaphore peak (and the pool-reuse deadlock structural
//! twin), the step-1 expired-deadline degrade, and the
//! lane-focus prompt order. Every assert message is static
//! text by repo rule.

use caduceus::daemon::orchestration::{classify_error, FailureClass};
use caduceus::infra::config::Config;
use caduceus::infra::error::{CaduceusError, CaduceusResult};
use caduceus::llm::client::ChatClient;
use caduceus::llm::types::{
    ChatMessage, ChatRequest, ChatResponse, ResponseFormat, Role, ToolCall,
};
use caduceus::repo::mirror::BareMirror;
use caduceus::review::engine::capture::CAPTURE_SCHEMA_VERSION;
use caduceus::review::engine::lanes::{lane_for, LaneSkip, LANES, MAX_FINDINGS_PER_LANE};
use caduceus::review::engine::prep::{build_prep, PrepInputs};
use caduceus::review::engine::synth::lane_failure_records;
use caduceus::review::engine::tools::RepoTools;
use caduceus::review::engine::{run_engine, EngineInputs};
use caduceus::review::packs::CORE_PACK;
use caduceus::review::{
    validate_review_result, Category, GateStratum, RepositoryId, ReviewTarget, Severity, TokenUsage,
};
use caduceus::worktree::GitRunner;
#[path = "../fixtures/mod.rs"]
mod fixtures;
#[path = "../fixtures/git_commit.rs"]
pub mod git_commit;

use fixtures::tempdir;
use fixtures::{FakeClient, FakeStep};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use git_commit::{commit_all, run_command};

// A failed call leaves every existing reply available to subsequent calls.
fn script_error(client: &FakeClient, lane: usize, at: usize, error: CaduceusError) {
    let queue = match lane {
        0 => &client.correctness,
        1 => &client.security,
        2 => &client.performance,
        _ => panic!("unknown scripted lane"),
    };
    queue
        .lock()
        .expect("lock")
        .insert(at, FakeStep::Fail(error));
}

/// Lane-name inject adapter for the deadline cells:
/// queue one transport error as the lane's first step.
fn inject_error(client: &FakeClient, lane_id: &str, error: CaduceusError) {
    let lane = match lane_id {
        "core/correctness" => 0,
        "core/security" => 1,
        "core/performance" => 2,
        _ => panic!("unknown lane id in test"),
    };
    script_error(client, lane, 0, error);
}

fn verifier_send_count(client: &FakeClient) -> usize {
    client
        .requests
        .lock()
        .expect("lock")
        .iter()
        .filter(|r| client.route(r).is_verifier())
        .count()
}

/// Panic scripting port: wraps the shared fake and panics
/// inside the future for calls routed to one lane, with
/// the fixed marker payload the order-4 pin asserts
/// never leaks. The request is recorded first, as the
/// pre-migration fake recorded before the panic.
struct PanicLaneClient {
    inner: FakeClient,
    panic_lane: usize,
}

impl ChatClient for PanicLaneClient {
    fn complete(
        &self,
        request: ChatRequest,
        cancel: Option<tokio_util::sync::CancellationToken>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = CaduceusResult<ChatResponse>> + Send + '_>,
    > {
        if self.inner.route(&request).finder_index() == Some(self.panic_lane) {
            self.inner.requests.lock().expect("lock").push(request);
            return Box::pin(async move {
                panic!("scripted lane panic marker");
            });
        }
        self.inner.complete(request, cancel)
    }
}

/// Per-lane delay port (rebase onto the shared fake):
/// sleeps the lane's scripted delay inside the future
/// before yielding the delegated result — errors
/// included — so completion order can be scrambled
/// deterministically (successor to the pre-migration
/// fake's per-lane delay map).
struct DelayedLaneClient {
    inner: FakeClient,
    delays: [Duration; 3],
}

impl ChatClient for DelayedLaneClient {
    fn complete(
        &self,
        request: ChatRequest,
        cancel: Option<tokio_util::sync::CancellationToken>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = CaduceusResult<ChatResponse>> + Send + '_>,
    > {
        let delay = match self.inner.route(&request).finder_index() {
            Some(lane) => self.delays[lane],
            None => Duration::ZERO,
        };
        let delegated = self.inner.complete(request, cancel);
        Box::pin(async move {
            if delay > Duration::ZERO {
                tokio::time::sleep(delay).await;
            }
            delegated.await
        })
    }
}

fn json_response(body: &str) -> ChatResponse {
    ChatResponse {
        content: Some(body.to_string()),
        tool_calls: Vec::new(),
        raw_message: None,
        usage: None,
        model: "fake-model".to_string(),
        finish_reason: Some("stop".to_string()),
        http_attempts: 0,
        retry_sleep_ms: 0,
    }
}

fn usage_response(body: &str, total: u64) -> ChatResponse {
    ChatResponse {
        content: Some(body.to_string()),
        tool_calls: Vec::new(),
        raw_message: None,
        usage: Some(TokenUsage {
            prompt_tokens: Some(total),
            completion_tokens: Some(0),
            total_tokens: Some(total),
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
        }),
        model: "fake-model".to_string(),
        finish_reason: Some("stop".to_string()),
        http_attempts: 0,
        retry_sleep_ms: 0,
    }
}

fn verifier_confirmed() -> ChatResponse {
    json_response(
        r#"{"verdict":"confirmed","confidence":95,"rationale":"Confirmed by reread.","category_agrees":true}"#,
    )
}

fn tool_call_response(
    id: &str,
    name: &str,
    arguments: &str,
    total_tokens: Option<u64>,
) -> ChatResponse {
    ChatResponse {
        content: None,
        raw_message: None,
        tool_calls: vec![ToolCall {
            id: id.to_string(),
            name: name.to_string(),
            arguments: arguments.to_string(),
        }],
        usage: total_tokens.map(|total| TokenUsage {
            prompt_tokens: Some(total),
            completion_tokens: Some(0),
            total_tokens: Some(total),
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
        }),
        model: "fake-model".to_string(),
        finish_reason: Some("tool_calls".to_string()),
        http_attempts: 0,
        retry_sleep_ms: 0,
    }
}

fn usage_response_modelled(body: &str, model: &str, prompt: u64, completion: u64) -> ChatResponse {
    ChatResponse {
        content: Some(body.to_string()),
        tool_calls: Vec::new(),
        raw_message: None,
        usage: Some(TokenUsage {
            prompt_tokens: Some(prompt),
            completion_tokens: Some(completion),
            total_tokens: None,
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
        }),
        model: model.to_string(),
        finish_reason: Some("stop".to_string()),
        http_attempts: 0,
        retry_sleep_ms: 0,
    }
}

fn tool_response_with_usage(
    id: &str,
    name: &str,
    arguments: &str,
    prompt: u64,
    completion: u64,
) -> ChatResponse {
    ChatResponse {
        content: None,
        raw_message: None,
        tool_calls: vec![ToolCall {
            id: id.to_string(),
            name: name.to_string(),
            arguments: arguments.to_string(),
        }],
        usage: Some(TokenUsage {
            prompt_tokens: Some(prompt),
            completion_tokens: Some(completion),
            total_tokens: None,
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
        }),
        model: "ceiling-model".to_string(),
        finish_reason: Some("tool_calls".to_string()),
        http_attempts: 0,
        retry_sleep_ms: 0,
    }
}

struct Harness {
    cfg: Config,
    runner: GitRunner,
    mirror: BareMirror,
    tools: RepoTools,
    target: ReviewTarget,
}

/// Head carries `head_lines` numbered body lines after
/// `fn main() {`, so candidates can cite lines far apart
/// (dedupe keeps cites more than its window apart apart).
async fn harness(root: &Path, head_lines: u32) -> Harness {
    harness_with_extra_line(root, head_lines, None).await
}

/// Same harness with one extra head body line (e.g. a Tier-A
/// static trigger) appended after the numbered lines.
async fn harness_with_extra_line(
    root: &Path,
    head_lines: u32,
    extra_line: Option<&str>,
) -> Harness {
    let mut head_content = String::from("fn main() {\n");
    for n in 2..=(head_lines + 1) {
        head_content.push_str(&format!("    println!(\"line-{n}\");\n"));
    }
    if let Some(line) = extra_line {
        head_content.push_str(line);
        head_content.push('\n');
    }
    head_content.push_str("}\n");
    harness_with_head(root, head_content, &[]).await
}

async fn harness_with_head(
    root: &Path,
    head_content: String,
    extra_files: &[(String, String)],
) -> Harness {
    let work = root.join("work");
    std::fs::create_dir_all(work.join("src")).expect("mkdir src");
    run_command(
        Command::new("git")
            .current_dir(&work)
            .args(["init", "-q", "-b", "main"]),
    );
    std::fs::write(work.join("src/main.rs"), "fn main() {}\n").expect("write base");
    let base = commit_all(&work, "base");
    std::fs::write(work.join("src/main.rs"), head_content).expect("write head");
    for (rel, content) in extra_files {
        std::fs::write(work.join(rel), content).expect("write extra head file");
    }
    let head = commit_all(&work, "head");

    let remote = root.join("remote.git");
    run_command(Command::new("git").args([
        "clone",
        "--bare",
        "-q",
        &work.to_string_lossy(),
        &remote.to_string_lossy(),
    ]));

    let mut cfg = Config::test_defaults(root);
    cfg.repo_storage_root = root.join("repos");
    cfg.git_timeout_seconds = 30;
    let runner = GitRunner::new(&cfg);
    let remote_url = format!("file://{}", remote.display());
    let mirror = BareMirror::ensure(&runner, &cfg, "o", "r", &remote_url, "main")
        .await
        .expect("ensure mirror");
    mirror.fetch_sha(&runner, &head).await.expect("fetch head");
    let tools = RepoTools::new(mirror.clone(), runner.clone(), &base, &head)
        .await
        .expect("tools");
    let target = ReviewTarget {
        repository: RepositoryId {
            owner: "o".to_string(),
            repo: "r".to_string(),
        },
        pull_request: 7,
        head_sha: head,
        base_sha: base.clone(),
        base_ref: "main".to_string(),
        merge_base: base.clone(),
    };
    Harness {
        cfg,
        runner,
        mirror,
        tools,
        target,
    }
}

async fn prep_for(h: &Harness) -> caduceus::review::engine::prep::PrepBundle {
    build_prep(
        &h.mirror,
        &h.runner,
        &h.target,
        PrepInputs {
            pr_title: "Lanes test PR",
            pr_body: "body",
            discussion: "",
            prior_findings: Vec::new(),
            cancel: None,
            max_changed_files: caduceus::review::engine::prep::MAX_CHANGED_FILES,
        },
    )
    .await
    .expect("prep")
}

fn inputs(cfg: &Config) -> EngineInputs<'_> {
    EngineInputs {
        voice_cfg: cfg,
        secret: None,
        instruction: None,
        model: "fake-model".to_string(),
        verifier_model: "fake-verifier".to_string(),
        cancel: None,
        use_tools: false,
        budgets: caduceus::review::engine::r#loop::LoopBudgets::default(),
        coverage_nudge_prototype: false,
        started_at: None,
        finished_at: None,
        prep_timings: None,
    }
}

// Test-local candidate builder (field-per-arg by design).
#[allow(clippy::too_many_arguments)]
fn cand(
    severity: &str,
    category: &str,
    confidence: u64,
    title: &str,
    body: &str,
    path: Option<&str>,
    line: Option<u64>,
    symbol: Option<&str>,
) -> serde_json::Value {
    serde_json::json!({
        "severity": severity,
        "category": category,
        "confidence": confidence,
        "title": title,
        "body": body,
        "path": path,
        "line": line,
        "line_end": line,
        "symbol": symbol,
        "evidence": [],
        "repro": null,
        "remediation": null,
    })
}

fn doc(candidates: Vec<serde_json::Value>) -> String {
    serde_json::json!({ "findings": candidates }).to_string()
}

fn off_lane_drop_count(capture: &caduceus::review::engine::capture::CaptureRecord) -> usize {
    capture
        .finder_drops
        .iter()
        .filter(|d| d.reason == "off_lane_category")
        .count()
}

/// P1 (drop half): a correctness candidate returned by the
/// security lane drops as off-lane (counted), while its valid
/// security sibling publishes.
#[tokio::test]
async fn off_lane_drop_counted_and_sibling_publishes() {
    let root = tempdir("lanes-offlane");
    let h = harness(&root, 30).await;
    let prep = prep_for(&h).await;
    let security_doc = doc(vec![
        cand(
            "warning",
            "correctness",
            80,
            "stray correctness claim",
            "wrong lane",
            Some("src/main.rs"),
            Some(2),
            None,
        ),
        cand(
            "warning",
            "security",
            80,
            "homed security claim",
            "right lane",
            Some("src/main.rs"),
            Some(12),
            None,
        ),
    ]);
    let client = FakeClient::no_delay(
        vec![],
        vec![json_response(&security_doc)],
        vec![],
        vec![verifier_confirmed()],
    );
    let (result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg))
        .await
        .expect("engine run");
    validate_review_result(&result).expect("valid v3");
    let review = result.review.expect("review present");
    assert_eq!(review.findings.len(), 1, "only the homed sibling publishes");
    assert_eq!(
        review.findings[0].title, "homed security claim",
        "published row is the homed sibling"
    );
    assert_eq!(
        review.findings[0].source_finder, "core/security",
        "published row carries the security lane stamp"
    );
    assert_eq!(
        off_lane_drop_count(&capture),
        1,
        "off-lane drop counted once in capture"
    );
    assert!(
        review
            .summary
            .contains("**Dropped candidates:** off_lane_category 1"),
        "off-lane drop counted in summary histogram"
    );
}

/// P1 (partition half): one candidate per category, each in
/// its homed lane response, all publish with their lane stamp.
#[tokio::test]
async fn lane_partition_exhaustive_eight_categories() {
    let root = tempdir("lanes-partition");
    let h = harness(&root, 90).await;
    let prep = prep_for(&h).await;
    let correctness_doc = doc(vec![
        cand(
            "warning",
            "correctness",
            80,
            "correctness claim",
            "body",
            Some("src/main.rs"),
            Some(2),
            None,
        ),
        cand(
            "warning",
            "tests",
            80,
            "tests claim",
            "body",
            Some("src/main.rs"),
            Some(12),
            None,
        ),
        cand(
            "warning",
            "other",
            80,
            "other claim",
            "body",
            Some("src/main.rs"),
            Some(22),
            None,
        ),
    ]);
    let security_doc = doc(vec![cand(
        "warning",
        "security",
        80,
        "security claim",
        "body",
        Some("src/main.rs"),
        Some(32),
        None,
    )]);
    let performance_doc = doc(vec![
        cand(
            "warning",
            "performance",
            80,
            "performance claim",
            "body",
            Some("src/main.rs"),
            Some(42),
            None,
        ),
        cand(
            "warning",
            "api_compat",
            80,
            "api compat claim",
            "body",
            Some("src/main.rs"),
            Some(52),
            None,
        ),
        cand(
            "warning",
            "style",
            80,
            "style claim",
            "body",
            Some("src/main.rs"),
            Some(62),
            None,
        ),
        cand(
            "warning",
            "docs",
            80,
            "docs claim",
            "body",
            Some("src/main.rs"),
            Some(72),
            None,
        ),
    ]);
    let client = FakeClient::no_delay(
        vec![json_response(&correctness_doc)],
        vec![json_response(&security_doc)],
        vec![json_response(&performance_doc)],
        (0..8).map(|_| verifier_confirmed()).collect(),
    );
    let (result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg))
        .await
        .expect("engine run");
    validate_review_result(&result).expect("valid v3");
    let review = result.review.expect("review present");
    assert_eq!(review.findings.len(), 8, "every homed candidate publishes");
    assert_eq!(
        off_lane_drop_count(&capture),
        0,
        "no off-lane drops in the homed partition"
    );
    let expected: [(Category, &str); 8] = [
        (Category::Correctness, "core/correctness"),
        (Category::Tests, "core/correctness"),
        (Category::Other, "core/correctness"),
        (Category::Security, "core/security"),
        (Category::Performance, "core/performance"),
        (Category::ApiCompat, "core/performance"),
        (Category::Style, "core/performance"),
        (Category::Docs, "core/performance"),
    ];
    for (category, lane_id) in expected {
        assert_eq!(
            lane_for(category).id,
            lane_id,
            "lane table homes the category as expected"
        );
        let row = review
            .findings
            .iter()
            .find(|f| f.category == category)
            .expect("homed category row present");
        assert_eq!(
            row.source_finder, lane_id,
            "published row carries its homed lane stamp"
        );
    }
}

/// P2: the off-lane drop precedes the stage-2 tests cap — a
/// tests/blocking candidate in the security lane vanishes as
/// off-lane; the same candidate in the correctness lane
/// persists capped to Warning with its proposal stamped.
#[tokio::test]
async fn off_lane_vs_homed_tests_cap_ordering() {
    // Off-lane arm.
    {
        let root = tempdir("lanes-p2-offlane");
        let h = harness(&root, 10).await;
        let prep = prep_for(&h).await;
        let stray = doc(vec![cand(
            "blocking",
            "tests",
            90,
            "stray tests claim",
            "body",
            Some("src/main.rs"),
            Some(2),
            None,
        )]);
        // Repair reply repeats the stray doc: the all-dropped
        // first pass consumes one repair round, and the final
        // attempt's off-lane drop is the counted accounting.
        let client = FakeClient::no_delay(
            vec![],
            vec![json_response(&stray), json_response(&stray)],
            vec![],
            vec![],
        );
        let (result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg))
            .await
            .expect("engine run");
        let review = result.review.expect("review present");
        assert!(
            review.findings.is_empty(),
            "off-lane tests candidate never reaches the stage-2 cap"
        );
        assert_eq!(
            off_lane_drop_count(&capture),
            1,
            "off-lane arm drops exactly once"
        );
    }
    // Homed arm.
    {
        let root = tempdir("lanes-p2-homed");
        let h = harness(&root, 10).await;
        let prep = prep_for(&h).await;
        let homed = doc(vec![cand(
            "blocking",
            "tests",
            90,
            "homed tests claim",
            "body",
            Some("src/main.rs"),
            Some(2),
            None,
        )]);
        let client = FakeClient::no_delay(
            vec![json_response(&homed)],
            vec![],
            vec![],
            vec![verifier_confirmed()],
        );
        let (result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg))
            .await
            .expect("engine run");
        validate_review_result(&result).expect("valid v3");
        let review = result.review.expect("review present");
        assert_eq!(review.findings.len(), 1, "homed tests candidate persists");
        assert_eq!(
            review.findings[0].severity,
            Severity::Warning,
            "stage-2 cap fires on the homed candidate"
        );
        assert_eq!(
            review.findings[0].proposed_severity,
            Some(Severity::Blocking),
            "cap stamps the finder proposal"
        );
        assert_eq!(
            off_lane_drop_count(&capture),
            0,
            "homed arm has no off-lane drops"
        );
    }
}

/// P3 shared shape: 26 valid correctness candidates in one
/// lane drain to the per-lane keep cap on either finder path,
/// while the other lanes' single findings are unaffected.
async fn cap_case(use_tools: bool) -> (usize, usize, String) {
    let root = tempdir(if use_tools {
        "lanes-cap-loop"
    } else {
        "lanes-cap-single"
    });
    let h = harness(&root, 280).await;
    let prep = prep_for(&h).await;
    let many: Vec<serde_json::Value> = (0..26)
        .map(|i| {
            cand(
                "warning",
                "correctness",
                80,
                &format!("cap finding {i:02}"),
                "body",
                Some("src/main.rs"),
                Some(i * 10 + 2),
                None,
            )
        })
        .collect();
    let correctness_doc = doc(many);
    let security_doc = doc(vec![cand(
        "warning",
        "security",
        80,
        "cap security sibling",
        "body",
        Some("src/main.rs"),
        Some(3),
        None,
    )]);
    let performance_doc = doc(vec![cand(
        "warning",
        "performance",
        80,
        "cap performance sibling",
        "body",
        Some("src/main.rs"),
        Some(5),
        None,
    )]);
    let client = FakeClient::no_delay(
        vec![json_response(&correctness_doc)],
        vec![json_response(&security_doc)],
        vec![json_response(&performance_doc)],
        (0..27).map(|_| verifier_confirmed()).collect(),
    );
    let mut inp = inputs(&h.cfg);
    inp.use_tools = use_tools;
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inp)
        .await
        .expect("engine run");
    validate_review_result(&result).expect("valid v3");
    let review = result.review.expect("review present");
    let correctness_count = review
        .findings
        .iter()
        .filter(|f| f.source_finder == "core/correctness")
        .count();
    (
        review.findings.len(),
        correctness_count,
        review.summary.clone(),
    )
}

#[tokio::test]
async fn per_lane_keep_cap_25_single_shot() {
    let (total, correctness_count, summary) = cap_case(false).await;
    assert_eq!(
        correctness_count, MAX_FINDINGS_PER_LANE,
        "single-shot lane keeps exactly the per-lane cap"
    );
    assert_eq!(total, 27, "other lanes keep their single findings");
    assert!(
        summary.contains("over_cap"),
        "single-shot excess counted as over-cap"
    );
}

#[tokio::test]
async fn per_lane_keep_cap_25_tool_loop() {
    let (total, correctness_count, summary) = cap_case(true).await;
    assert_eq!(
        correctness_count, MAX_FINDINGS_PER_LANE,
        "tool-loop lane keeps exactly the per-lane cap"
    );
    assert_eq!(total, 27, "other lanes keep their single findings");
    assert!(
        summary.contains("over_cap"),
        "tool-loop excess counted as over-cap"
    );
}

/// P5/P6 shared shape: one homed finding per lane behind a
/// yielding fake, so all three lane futures are in flight at
/// once. Returns the result and the observed finder peak.
async fn peak_scenario() -> (caduceus::review::ReviewResult, usize) {
    let root = tempdir("lanes-peak");
    let h = harness(&root, 40).await;
    let prep = prep_for(&h).await;
    let correctness_doc = doc(vec![cand(
        "warning",
        "correctness",
        80,
        "peak correctness claim",
        "body",
        Some("src/main.rs"),
        Some(2),
        None,
    )]);
    let security_doc = doc(vec![cand(
        "warning",
        "security",
        80,
        "peak security claim",
        "body",
        Some("src/main.rs"),
        Some(12),
        None,
    )]);
    let performance_doc = doc(vec![cand(
        "warning",
        "performance",
        80,
        "peak performance claim",
        "body",
        Some("src/main.rs"),
        Some(22),
        None,
    )]);
    let client = FakeClient::laned_with_delay(
        vec![json_response(&correctness_doc)],
        vec![json_response(&security_doc)],
        vec![json_response(&performance_doc)],
        (0..3).map(|_| verifier_confirmed()).collect(),
        Duration::from_millis(25),
    );
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg))
        .await
        .expect("engine run");
    let peak = client.peak.load(Ordering::SeqCst);
    (result, peak)
}

/// P5: the per-run semaphore is non-binding at 3 lanes — all
/// three finder futures are concurrently in flight.
#[tokio::test]
async fn semaphore_nonbinding_three_of_three_peak() {
    let (result, peak) = peak_scenario().await;
    let review = result.review.expect("review present");
    assert_eq!(review.findings.len(), 3, "all three lanes publish");
    assert_eq!(peak, 3, "all three lanes concurrently in flight");
}

/// P6: lanes never take the scheduler pool permit, so the
/// fan-out cannot self-deadlock against a 1-permit pool —
/// the run completes under a hard timeout with the full
/// 3-of-3 peak (structural twin: no pool admit in fan-out).
#[tokio::test]
async fn lane_pool_reuse_deadlock_absent() {
    let (result, peak) = tokio::time::timeout(Duration::from_secs(30), peak_scenario())
        .await
        .expect("fan-out completes well inside the timeout");
    let review = result.review.expect("review present");
    assert_eq!(review.findings.len(), 3, "all three lanes publish");
    assert_eq!(peak, 3, "all three lanes concurrently in flight");
}

/// Order-5 flip of the step-1 expired-deadline pin, flipped
/// again by L4 S5 (deliberate behaviour change, recorded in
/// the PR body): a deadline already expired at entry
/// launches no lane — zero finder sends — and with static
/// empty the run now publishes the honest partial instead of
/// refusing: findings empty, the degraded aggregate names
/// every lane's deadline skip, and the summary leads
/// Incomplete. The reserved-literal asserts below pin the
/// reserved strings retained byte-exact.
#[tokio::test]
async fn expired_deadline_at_entry_publishes_honest_partial() {
    let root = tempdir("lanes-expired-deadline");
    let h = harness(&root, 10).await;
    let prep = prep_for(&h).await;
    let doc = doc(vec![cand(
        "warning",
        "correctness",
        80,
        "never sent claim",
        "body",
        Some("src/main.rs"),
        Some(2),
        None,
    )]);
    let client = FakeClient::no_delay(vec![json_response(&doc)], vec![], vec![], vec![]);
    let mut inp = inputs(&h.cfg);
    inp.budgets.deadline = Some(
        Instant::now()
            .checked_sub(Duration::from_secs(1))
            .unwrap_or_else(Instant::now),
    );
    let (result, capture) = run_engine(&client, &prep, &h.tools, &inp)
        .await
        .expect("expired entry publishes the honest partial");
    validate_review_result(&result).expect("valid v3");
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
        capture.lane_skips.len(),
        3,
        "every skipped lane joins the capture"
    );
    assert!(
        capture
            .lane_skips
            .iter()
            .all(|skip| skip.reason == "skipped_deadline"),
        "skip reasons ride the capture"
    );
    assert!(
        capture.lane_failures.is_empty(),
        "skips never echo as failures"
    );
    assert!(
        client.requests.lock().expect("lock").is_empty(),
        "zero finder sends past the shared deadline"
    );
    assert_eq!(
        verifier_send_count(&client),
        0,
        "zero verifier sends on the honest-partial path"
    );
    assert_eq!(
        LaneSkip::TokenCeiling.as_str(),
        "skipped_token_ceiling",
        "ceiling stratum string cell"
    );
    assert_eq!(
        LaneSkip::Deadline.as_str(),
        "skipped_deadline",
        "deadline stratum string cell"
    );
}

fn category_bullets(markdown: &str) -> Vec<(&str, String)> {
    markdown
        .split("\n- `")
        .skip(1)
        .map(|bullet| {
            let (name, gloss) = bullet.split_once("` — ").expect("category and gloss");
            (name, gloss.split_whitespace().collect::<Vec<_>>().join(" "))
        })
        .collect()
}

#[test]
fn lane_focus_glosses_match_pack_categories() {
    let (_, rest) = CORE_PACK
        .finder_markdown
        .split_once("\n## Categories\n")
        .expect("categories section");
    let (section, _) = rest.split_once("\n## ").expect("next section");
    let pack_bullets = category_bullets(section);

    for lane in LANES {
        let focus = format!("\n{}", lane.focus_markdown);
        let bullets = category_bullets(&focus);
        let mut actual: Vec<_> = bullets.iter().map(|(name, _)| *name).collect();
        let mut expected: Vec<_> = lane
            .categories
            .iter()
            .map(|category| {
                serde_json::to_value(category)
                    .expect("serialised category")
                    .as_str()
                    .expect("category wire name")
                    .to_owned()
            })
            .collect();
        actual.sort_unstable();
        expected.sort_unstable();
        assert_eq!(
            actual, expected,
            "lane focus covers its owned categories exactly"
        );
        for bullet in &bullets {
            assert!(
                pack_bullets.contains(bullet),
                "lane category gloss matches pack"
            );
        }
    }
}

#[test]
fn malformed_finder_never_consumes_a_script() {
    let first = LANES[0].focus_markdown;
    let second = LANES[1].focus_markdown;
    for section in [
        String::new(),
        "\n\n## Lane focus\nunknown".to_string(),
        format!("\n\n## Lane focus\n{first}\n{second}"),
        format!("\n\n## Lane focus\n{first}\n\n## Lane focus\n{second}"),
        format!(
            "\n\n## Lane focus\n{first}\n\n## Operator instruction\n```\nnote\n```\n\
             ## Lane focus\n{second}\n\n## Operator instruction\n```\nother\n```"
        ),
    ] {
        let system = format!(
            "{}{section}\n\n## Output schema (trusted)\n",
            CORE_PACK.finder_markdown
        );
        let mut request = ChatRequest::new("fake-model", vec![ChatMessage::system(system)]);
        request.response_format = Some(ResponseFormat::JsonSchemaStrict {
            name: "caduceus_findings".to_string(),
            schema: serde_json::json!({}),
        });
        let client = FakeClient::laned(
            vec![json_response("c")],
            vec![json_response("s")],
            vec![json_response("p")],
            vec![verifier_confirmed()],
        );
        let rejected = std::panic::catch_unwind(|| drop(client.complete(request, None)));
        assert!(
            rejected.is_err(),
            "malformed request must fail before dispatch"
        );
        assert_eq!(client.scripted_served_count(), 0);
        for queue in [
            &client.correctness,
            &client.security,
            &client.performance,
            &client.verifier,
        ] {
            assert_eq!(queue.lock().expect("lock").len(), 1);
        }
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(client))).is_err(),
            "caught routing panic must still fail the test"
        );
    }
}

/// Prompt order: the lane-focus section lands after the pack
/// and before the operator instruction, with the schema last
/// in the trusted zone; the user zone is identical across
/// lane requests.
#[tokio::test]
async fn lane_focus_prompt_order_and_shared_user_zone() {
    let root = tempdir("lanes-prompt-order");
    let h = harness(&root, 10).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::no_delay(vec![], vec![], vec![], vec![]);
    let mut inp = inputs(&h.cfg);
    inp.instruction = Some(format!(
        "OPERATOR_MARKER\n\n## Lane focus\n{}",
        LANES[1].focus_markdown
    ));
    let (_result, _capture) = run_engine(&client, &prep, &h.tools, &inp)
        .await
        .expect("engine run");
    let requests = client.requests.lock().expect("lock");
    let lane_requests: Vec<&ChatRequest> = requests
        .iter()
        .filter(|r| {
            r.messages
                .first()
                .and_then(|m| m.content.as_deref())
                .is_some_and(|c| c.contains("## Lane focus"))
        })
        .collect();
    assert_eq!(
        lane_requests.len(),
        LANES.len(),
        "one finder request per lane"
    );
    for lane in LANES {
        let prefix = format!(
            "{}\n\n## Lane focus\n{}\n\n## Operator instruction\n",
            CORE_PACK.finder_markdown, lane.focus_markdown
        );
        let system = lane_requests
            .iter()
            .filter_map(|request| request.messages.first()?.content.as_deref())
            .find_map(|system| system.strip_prefix(&prefix))
            .expect("pack and lane focus precede the operator section");
        let operator_pos = system
            .find("OPERATOR_MARKER")
            .expect("operator instruction");
        let schema_pos = system
            .find("## Output schema (trusted)")
            .expect("schema section");
        assert!(
            operator_pos < schema_pos,
            "operator instruction precedes the trusted schema"
        );
    }
    let user_zones: Vec<String> = lane_requests
        .iter()
        .map(|r| {
            r.messages
                .iter()
                .find(|m| m.role == Role::User)
                .and_then(|m| m.content.clone())
                .expect("user message")
        })
        .collect();
    assert!(
        user_zones.iter().all(|zone| zone == &user_zones[0]),
        "user zone identical across lane requests"
    );
}

/// Order-4 P8: one lane transport-errors; the run still
/// publishes the other lanes' findings with exactly the
/// failed lane noted and recorded on the wire
/// (`lane_failures` populated by Order 5; the scrubbed
/// error text rides the wire message only).
#[tokio::test]
async fn lane_transport_failure_isolates_and_others_publish() {
    let root = tempdir("lanes-isolate-transport");
    let h = harness(&root, 30).await;
    let prep = prep_for(&h).await;
    let correctness_doc = doc(vec![cand(
        "warning",
        "correctness",
        80,
        "correctness sibling",
        "body",
        Some("src/main.rs"),
        Some(2),
        None,
    )]);
    let security_doc = doc(vec![cand(
        "warning",
        "security",
        80,
        "security sibling",
        "body",
        Some("src/main.rs"),
        Some(3),
        None,
    )]);
    let performance_doc = doc(vec![cand(
        "warning",
        "performance",
        80,
        "performance sibling",
        "body",
        Some("src/main.rs"),
        Some(4),
        None,
    )]);
    let client = FakeClient::no_delay(
        vec![json_response(&correctness_doc)],
        vec![json_response(&security_doc)],
        vec![json_response(&performance_doc)],
        vec![verifier_confirmed(), verifier_confirmed()],
    );
    script_error(
        &client,
        1,
        0,
        CaduceusError::Other("transport boom".to_string()),
    );
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg))
        .await
        .expect("one failed lane isolates; the run publishes");
    validate_review_result(&result).expect("valid v3");
    let review = result.review.expect("review present");
    assert_eq!(
        review.findings.len(),
        2,
        "healthy lanes publish their findings"
    );
    assert!(
        review
            .findings
            .iter()
            .any(|f| f.title == "correctness sibling"),
        "correctness finding present"
    );
    assert!(
        review
            .findings
            .iter()
            .any(|f| f.title == "performance sibling"),
        "performance finding present"
    );
    assert!(
        !review
            .findings
            .iter()
            .any(|f| f.title == "security sibling"),
        "failed lane contributes no findings"
    );
    assert!(
        result
            .meta
            .degraded_reason
            .as_deref()
            .is_some_and(|note| note.contains("lane core/security failed")),
        "failed lane noted exactly in the degraded reason"
    );
    assert!(
        result
            .meta
            .degraded_reason
            .as_deref()
            .is_some_and(|note| !note.contains("transport boom")),
        "failed lane error text absent from the degraded reason"
    );
    assert!(
        !review.summary.contains("transport boom"),
        "failed lane error text absent from the summary"
    );
    assert_eq!(
        result.meta.lane_failures.len(),
        1,
        "one wire failure record"
    );
    assert_eq!(
        result.meta.lane_failures[0].lane, "core/security",
        "failure attributed to the security lane"
    );
    assert_eq!(
        result.meta.lane_failures[0].class, "worker",
        "plain Other classifies worker"
    );
    assert!(
        result.meta.lane_failures[0]
            .message
            .contains("transport boom"),
        "scrubbed error text rides the wire record only"
    );
}

/// Order-4 P9/P10-wire-half: a tool-loop lane that completes
/// one usage-carrying round and then transport-errors
/// carries its pre-failure usage and tool calls into the run
/// totals — concatenated exactly once, no drop, no double.
#[tokio::test]
async fn failed_lane_usage_carries_into_meta_totals() {
    let root = tempdir("lanes-carryout-usage");
    let h = harness(&root, 30).await;
    let prep = prep_for(&h).await;
    let correctness_doc = doc(vec![cand(
        "warning",
        "correctness",
        80,
        "correctness sibling",
        "body",
        Some("src/main.rs"),
        Some(2),
        None,
    )]);
    let security_doc = doc(vec![cand(
        "warning",
        "security",
        80,
        "security sibling",
        "body",
        Some("src/main.rs"),
        Some(3),
        None,
    )]);
    let performance_doc = doc(vec![cand(
        "warning",
        "performance",
        80,
        "performance sibling",
        "body",
        Some("src/main.rs"),
        Some(4),
        None,
    )]);
    let client = FakeClient::no_delay(
        vec![
            tool_call_response("c1", "read_file", r#"{"path":"src/main.rs"}"#, Some(100)),
            json_response(&correctness_doc),
        ],
        vec![usage_response(&security_doc, 200)],
        vec![usage_response(&performance_doc, 300)],
        vec![verifier_confirmed(), verifier_confirmed()],
    );
    script_error(
        &client,
        0,
        1,
        CaduceusError::Other("transport boom".to_string()),
    );
    let mut inp = inputs(&h.cfg);
    inp.use_tools = true;
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inp)
        .await
        .expect("failed lane isolates with usage carried out");
    validate_review_result(&result).expect("valid v3");
    let review = result.review.expect("review present");
    assert_eq!(
        review.findings.len(),
        2,
        "healthy lanes publish their findings"
    );
    let usage = result.meta.usage.expect("usage present");
    assert_eq!(
        usage.total_tokens,
        Some(600),
        "failed lane carried usage joins run total exactly once"
    );
    assert_eq!(
        usage.prompt_tokens,
        Some(600),
        "prompt tokens concatenate over the same responses"
    );
    assert_eq!(
        result.meta.usage_calls_total, 6,
        "three finder responses received plus two verifier responses plus synth"
    );
    assert_eq!(
        result.meta.usage_total_n, 3,
        "only the three finder responses carried totals"
    );
    assert_eq!(
        result.meta.tool_calls, 1,
        "failed lane executed tool call carries out"
    );
    assert!(
        result
            .meta
            .degraded_reason
            .as_deref()
            .is_some_and(|note| note.contains("core/correctness failed")),
        "failed lane noted in the degraded reason"
    );
}

/// Catch-unwind pin: a panicking lane becomes one recorded
/// failure; the other lanes publish and the panic payload
/// text never reaches summary, meta, or the raw document.
#[tokio::test]
async fn panicking_lane_isolates_without_payload_leak() {
    let root = tempdir("lanes-isolate-panic");
    let h = harness(&root, 30).await;
    let prep = prep_for(&h).await;
    let correctness_doc = doc(vec![cand(
        "warning",
        "correctness",
        80,
        "correctness sibling",
        "body",
        Some("src/main.rs"),
        Some(2),
        None,
    )]);
    let performance_doc = doc(vec![cand(
        "warning",
        "performance",
        80,
        "performance sibling",
        "body",
        Some("src/main.rs"),
        Some(4),
        None,
    )]);
    let client = PanicLaneClient {
        inner: FakeClient::no_delay(
            vec![json_response(&correctness_doc)],
            vec![],
            vec![json_response(&performance_doc)],
            vec![verifier_confirmed(), verifier_confirmed()],
        ),
        panic_lane: 1,
    };
    let inp = inputs(&h.cfg);
    let started = Instant::now();
    let (result, _capture) = tokio::time::timeout(
        Duration::from_secs(10),
        run_engine(&client, &prep, &h.tools, &inp),
    )
    .await
    .expect("panicking lane run finishes promptly")
    .expect("panicking lane isolates; the run publishes");
    // Budget evidence: this 5s budget was set 2026-12-17; the
    // worker-binary sha256 capture stamp landed 2026-12-21
    // (`worker_binary_sha256_cached`, hashed once per process).
    // In this debug test binary that stamp alone reads+hashes
    // ~218MB inside the measured window, while panic isolation
    // itself completes in ~0.1s. Measured totals on a heavily
    // loaded host (load average 9-32): 5.5-6.2s. 8s covers the
    // stamp's fixed cost with headroom, stays under the 10s
    // outer timeout above, and remains far under any lane
    // deadline wait this assert exists to exclude.
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "panic isolation completes well under any deadline wait"
    );
    validate_review_result(&result).expect("valid v3");
    assert!(
        result
            .meta
            .degraded_reason
            .as_deref()
            .is_some_and(|note| note.contains("core/security failed")),
        "panicking lane noted once as failed"
    );
    assert_eq!(
        result.meta.lane_failures.len(),
        1,
        "panicking lane recorded once on the wire"
    );
    assert_eq!(
        result.meta.lane_failures[0].lane, "core/security",
        "panic attributed to the security lane"
    );
    assert_eq!(
        result.meta.lane_failures[0].class, "worker",
        "panic-converted Other classifies worker"
    );
    assert!(
        result.meta.lane_failures[0]
            .message
            .contains("finder lane panicked"),
        "wire message is the class-only conversion, payload discarded"
    );
    let rendered = format!("{result:?}");
    let review = result.review.expect("review present");
    assert_eq!(
        review.findings.len(),
        2,
        "healthy lanes publish their findings"
    );
    assert!(
        !rendered.contains("scripted lane panic marker"),
        "panic payload never reaches the published document"
    );
    assert!(
        !review.summary.contains("scripted lane panic marker"),
        "panic payload never reaches the summary"
    );
}

/// Panic-on-Nth-call port: panics inside the future on the
/// `panic_call`-th (1-based) call routed to one lane, after
/// recording the request — the L4 S4 lane emits candidates
/// on earlier calls, then dies mid-loop.
struct PanicOnCallClient {
    inner: FakeClient,
    panic_lane: usize,
    panic_call: usize,
    seen: AtomicUsize,
}

impl ChatClient for PanicOnCallClient {
    fn complete(
        &self,
        request: ChatRequest,
        cancel: Option<tokio_util::sync::CancellationToken>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = CaduceusResult<ChatResponse>> + Send + '_>,
    > {
        if self.inner.route(&request).finder_index() == Some(self.panic_lane)
            && self.seen.fetch_add(1, Ordering::SeqCst) + 1 == self.panic_call
        {
            self.inner.requests.lock().expect("lock").push(request);
            return Box::pin(async move {
                panic!("scripted late lane panic marker");
            });
        }
        self.inner.complete(request, cancel)
    }
}

/// L4 S4 (G1) pin: a lane that infra-fails after emitting a
/// candidate (tool round carrying findings content, then a
/// transport failure) contributes that finding posthumously
/// — flagged lane-unavailable: GateOff/provisional via the
/// L1 gate-off stamp path, never verifier-confirmed, while
/// live-lane siblings gate normally and the posting names
/// the failed lane.
#[tokio::test]
async fn infra_failed_lane_salvage_publishes_provisional() {
    let root = tempdir("lanes-salvage-infra");
    let h = harness(&root, 30).await;
    let prep = prep_for(&h).await;
    let mut salvaging = tool_call_response("c1", "read_file", r#"{"path":"src/main.rs"}"#, None);
    salvaging.content = Some(doc(vec![cand(
        "warning",
        "correctness",
        80,
        "salvaged correctness claim",
        "body",
        Some("src/main.rs"),
        Some(2),
        None,
    )]));
    let client = FakeClient::no_delay(
        vec![salvaging],
        vec![json_response(&doc(vec![cand(
            "warning",
            "security",
            80,
            "security sibling",
            "body",
            Some("src/main.rs"),
            Some(12),
            None,
        )]))],
        vec![json_response(&doc(vec![cand(
            "warning",
            "performance",
            80,
            "performance sibling",
            "body",
            Some("src/main.rs"),
            Some(22),
            None,
        )]))],
        vec![verifier_confirmed(), verifier_confirmed()],
    );
    script_error(
        &client,
        0,
        1,
        CaduceusError::Other("transport down".to_string()),
    );
    let mut inp = inputs(&h.cfg);
    inp.use_tools = true;
    let (result, capture) = run_engine(&client, &prep, &h.tools, &inp)
        .await
        .expect("engine run");
    validate_review_result(&result).expect("valid v3");
    let review = result.review.expect("review present");
    assert_eq!(
        review.findings.len(),
        3,
        "salvaged finding survives its lane"
    );
    let salvaged = review
        .findings
        .iter()
        .find(|f| f.title == "salvaged correctness claim")
        .expect("salvaged row present");
    assert_eq!(
        salvaged.source_finder, "core/correctness",
        "salvage keeps its lane stamp"
    );
    assert_eq!(
        salvaged.gate,
        Some(GateStratum::GateOff),
        "salvage rides the gate-off stamp"
    );
    assert!(
        salvaged.verifier.is_none(),
        "salvage is never verifier-confirmed"
    );
    for sibling in review
        .findings
        .iter()
        .filter(|f| f.title != "salvaged correctness claim")
    {
        assert_ne!(
            sibling.gate,
            Some(GateStratum::GateOff),
            "live-lane siblings still gate normally"
        );
        assert!(
            sibling.verifier.is_some(),
            "live-lane siblings are verified"
        );
    }
    assert!(
        result
            .meta
            .degraded_reason
            .as_deref()
            .is_some_and(|note| note.contains("core/correctness failed")),
        "posting names the failed lane"
    );
    assert!(
        review.summary.contains("Provisional"),
        "salvage renders provisional"
    );
    assert_eq!(
        verifier_send_count(&client),
        2,
        "verifier never sees the salvaged row"
    );
    assert!(
        capture
            .lane_failures
            .iter()
            .any(|f| f.lane == "core/correctness"),
        "capture records the failed lane"
    );
}

/// L4 S4 panic pin: a lane that panics AFTER emitting a
/// candidate still carries nothing — the salvage
/// accumulator unwinds with the lane and the panic
/// conversion stays empty by construction.
#[tokio::test]
async fn panicking_lane_after_emission_carries_no_salvage() {
    let root = tempdir("lanes-salvage-panic");
    let h = harness(&root, 30).await;
    let prep = prep_for(&h).await;
    let mut emitting = tool_call_response("c1", "read_file", r#"{"path":"src/main.rs"}"#, None);
    emitting.content = Some(doc(vec![cand(
        "warning",
        "correctness",
        80,
        "panic-lane claim",
        "body",
        Some("src/main.rs"),
        Some(2),
        None,
    )]));
    let client = PanicOnCallClient {
        inner: FakeClient::no_delay(
            vec![emitting],
            vec![json_response(&doc(vec![cand(
                "warning",
                "security",
                80,
                "security sibling",
                "body",
                Some("src/main.rs"),
                Some(12),
                None,
            )]))],
            vec![json_response(&doc(vec![cand(
                "warning",
                "performance",
                80,
                "performance sibling",
                "body",
                Some("src/main.rs"),
                Some(22),
                None,
            )]))],
            vec![verifier_confirmed(), verifier_confirmed()],
        ),
        panic_lane: 0,
        panic_call: 2,
        seen: AtomicUsize::new(0),
    };
    let mut inp = inputs(&h.cfg);
    inp.use_tools = true;
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inp)
        .await
        .expect("engine run");
    validate_review_result(&result).expect("valid v3");
    let rendered = format!("{result:?}");
    let review = result.review.expect("review present");
    assert_eq!(review.findings.len(), 2, "only live-lane findings publish");
    assert!(
        review
            .findings
            .iter()
            .all(|f| f.source_finder != "core/correctness"),
        "panic salvage carries nothing from the dead lane"
    );
    assert!(
        !rendered.contains("panic-lane claim"),
        "emitted-then-panicked candidate never reaches the document"
    );
    assert!(
        result
            .meta
            .degraded_reason
            .as_deref()
            .is_some_and(|note| note.contains("core/correctness failed")),
        "posting names the panicked lane"
    );
    assert_eq!(
        result.meta.lane_failures.len(),
        1,
        "panicked lane recorded once on the wire"
    );
    assert_eq!(
        result.meta.lane_failures[0].lane, "core/correctness",
        "panic attributed to the correctness lane"
    );
}

/// L4 S4 harvest-discipline pin: prose content on a tool
/// round harvests nothing (parse failure swallowed), and
/// the lane's later infra failure salvages only failure
/// accounting — no GateOff rows appear.
#[tokio::test]
async fn prose_tool_round_harvests_no_salvage() {
    let root = tempdir("lanes-salvage-prose");
    let h = harness(&root, 30).await;
    let prep = prep_for(&h).await;
    let mut prose = tool_call_response("c1", "read_file", r#"{"path":"src/main.rs"}"#, None);
    prose.content = Some("Let me look at the code first.".to_string());
    let client = FakeClient::no_delay(
        vec![prose],
        vec![json_response(&doc(vec![cand(
            "warning",
            "security",
            80,
            "security sibling",
            "body",
            Some("src/main.rs"),
            Some(12),
            None,
        )]))],
        vec![json_response(&doc(vec![cand(
            "warning",
            "performance",
            80,
            "performance sibling",
            "body",
            Some("src/main.rs"),
            Some(22),
            None,
        )]))],
        vec![verifier_confirmed(), verifier_confirmed()],
    );
    script_error(
        &client,
        0,
        1,
        CaduceusError::Other("transport down".to_string()),
    );
    let mut inp = inputs(&h.cfg);
    inp.use_tools = true;
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inp)
        .await
        .expect("engine run");
    validate_review_result(&result).expect("valid v3");
    let review = result.review.expect("review present");
    assert_eq!(review.findings.len(), 2, "prose harvest adds no findings");
    assert!(
        review
            .findings
            .iter()
            .all(|f| f.gate != Some(GateStratum::GateOff)),
        "no GateOff salvage rows from prose"
    );
    assert!(
        result
            .meta
            .degraded_reason
            .as_deref()
            .is_some_and(|note| note.contains("core/correctness failed")),
        "posting still names the failed lane"
    );
}

/// L4 S4 pin: salvage captures past the
/// per-lane keep cap are recorded as over_cap drops, not
/// silently discarded — two harvest rounds of 20 candidates
/// keep 25 and drop-account the other 15.
#[tokio::test]
async fn salvage_over_cap_records_drop_accounting() {
    let root = tempdir("lanes-salvage-overcap");
    let h = harness(&root, 90).await;
    let prep = prep_for(&h).await;
    let round = |base: u64, tag: &str| {
        let mut resp = tool_call_response("c1", "read_file", r#"{"path":"src/main.rs"}"#, None);
        resp.content = Some(doc((0..20u64)
            .map(|i| {
                cand(
                    "warning",
                    "correctness",
                    80,
                    &format!("salvaged over cap {tag} claim {i}"),
                    "body",
                    Some("src/main.rs"),
                    Some(base + i * 2),
                    None,
                )
            })
            .collect()));
        resp
    };
    let client = FakeClient::no_delay(
        vec![round(2, "first"), round(42, "second")],
        vec![json_response(&doc(vec![cand(
            "warning",
            "security",
            80,
            "security sibling",
            "body",
            Some("src/main.rs"),
            Some(84),
            None,
        )]))],
        vec![json_response(&doc(vec![cand(
            "warning",
            "performance",
            80,
            "performance sibling",
            "body",
            Some("src/main.rs"),
            Some(86),
            None,
        )]))],
        vec![verifier_confirmed(), verifier_confirmed()],
    );
    script_error(
        &client,
        0,
        2,
        CaduceusError::Other("transport down".to_string()),
    );
    let mut inp = inputs(&h.cfg);
    inp.use_tools = true;
    let (result, capture) = run_engine(&client, &prep, &h.tools, &inp)
        .await
        .expect("engine run");
    validate_review_result(&result).expect("valid v3");
    let over_cap_rows = capture
        .finder_drops
        .iter()
        .filter(|d| d.reason == "over_cap" && d.label.contains("salvaged over cap"))
        .count();
    assert_eq!(
        over_cap_rows, 15,
        "accumulator truncation past the keep cap is drop-accounted"
    );
    let review = result.review.expect("review present");
    assert!(
        review
            .findings
            .iter()
            .any(|f| f.source_finder == "core/correctness" && f.gate == Some(GateStratum::GateOff)),
        "kept salvage still publishes GateOff"
    );
}

/// L4 S4 pin: per-item decode failures in a
/// harvested document ride the failure's suspect counter,
/// so capture accounting matches the salvaged drops.
#[tokio::test]
async fn salvage_suspect_decode_failures_ride_failure() {
    let root = tempdir("lanes-salvage-suspect");
    let h = harness(&root, 30).await;
    let prep = prep_for(&h).await;
    let mut emitting = tool_call_response("c1", "read_file", r#"{"path":"src/main.rs"}"#, None);
    emitting.content = Some(format!(
        "{{\"findings\":[{}, {{\"bogus\":true}}]}}",
        cand(
            "warning",
            "correctness",
            80,
            "salvaged suspect claim",
            "body",
            Some("src/main.rs"),
            Some(2),
            None,
        )
    ));
    let client = FakeClient::no_delay(
        vec![emitting],
        vec![json_response(&doc(vec![cand(
            "warning",
            "security",
            80,
            "security sibling",
            "body",
            Some("src/main.rs"),
            Some(12),
            None,
        )]))],
        vec![json_response(&doc(vec![cand(
            "warning",
            "performance",
            80,
            "performance sibling",
            "body",
            Some("src/main.rs"),
            Some(22),
            None,
        )]))],
        vec![verifier_confirmed(), verifier_confirmed()],
    );
    script_error(
        &client,
        0,
        1,
        CaduceusError::Other("transport down".to_string()),
    );
    let mut inp = inputs(&h.cfg);
    inp.use_tools = true;
    let (result, capture) = run_engine(&client, &prep, &h.tools, &inp)
        .await
        .expect("engine run");
    validate_review_result(&result).expect("valid v3");
    assert_eq!(
        capture.suspect_decode_failures, 1,
        "salvaged suspect decode failure counted once"
    );
    let review = result.review.expect("review present");
    assert!(
        review
            .findings
            .iter()
            .any(|f| f.title == "salvaged suspect claim" && f.gate == Some(GateStratum::GateOff)),
        "valid sibling from the same document salvages GateOff"
    );
}

/// Order-4 second-pair: lanes completing in reverse spawn
/// order (performance, security, correctness) keep their
/// outcomes paired to their lanes — the slow correctness
/// lane fails last, and the failure note names correctness,
/// not whichever lane a completion-order reap would have
/// zipped into its slot.
#[tokio::test]
async fn scrambled_completion_keeps_lane_pairing() {
    let root = tempdir("lanes-scrambled-pairing");
    let h = harness(&root, 30).await;
    let prep = prep_for(&h).await;
    let security_doc = doc(vec![cand(
        "warning",
        "security",
        80,
        "security sibling",
        "body",
        Some("src/main.rs"),
        Some(3),
        None,
    )]);
    let performance_doc = doc(vec![cand(
        "warning",
        "performance",
        80,
        "performance sibling",
        "body",
        Some("src/main.rs"),
        Some(4),
        None,
    )]);
    let inner = FakeClient::no_delay(
        vec![json_response(r#"{"findings":[]}"#)],
        vec![json_response(&security_doc)],
        vec![json_response(&performance_doc)],
        vec![verifier_confirmed(), verifier_confirmed()],
    );
    script_error(
        &inner,
        0,
        0,
        CaduceusError::Other("correctness transport down".to_string()),
    );
    let client = DelayedLaneClient {
        inner,
        delays: [
            Duration::from_millis(300),
            Duration::from_millis(150),
            Duration::ZERO,
        ],
    };
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg))
        .await
        .expect("slow failed lane isolates; the run publishes");
    validate_review_result(&result).expect("valid v3");
    let review = result.review.expect("review present");
    assert_eq!(
        review.findings.len(),
        2,
        "healthy lanes publish their findings"
    );
    assert!(
        review
            .findings
            .iter()
            .any(|f| f.title == "security sibling" && f.source_finder == "core/security"),
        "security finding paired to the security lane"
    );
    assert!(
        review
            .findings
            .iter()
            .any(|f| f.title == "performance sibling" && f.source_finder == "core/performance"),
        "performance finding paired to the performance lane"
    );
    assert!(
        result
            .meta
            .degraded_reason
            .as_deref()
            .is_some_and(|note| note.contains("lane core/correctness failed")),
        "failure attributed to the correctness lane, not completion order"
    );
    assert!(
        result
            .meta
            .degraded_reason
            .as_deref()
            .is_some_and(|note| !note.contains("correctness transport down")),
        "failed lane error text absent from the degraded reason"
    );
}

/// Order-4 second-pair zero-Ok boundary, flipped by L4 S5:
/// every lane fails, later lanes finishing first; the run
/// publishes the honest partial — findings empty, the
/// degraded aggregate names every lane's failure class in
/// lane order (never completion order), summary Incomplete.
#[tokio::test]
async fn zero_ok_lanes_publish_honest_partial() {
    let root = tempdir("lanes-zero-ok");
    let h = harness(&root, 30).await;
    let prep = prep_for(&h).await;
    let inner = FakeClient::no_delay(vec![], vec![], vec![], vec![]);
    script_error(
        &inner,
        0,
        0,
        CaduceusError::Other("zero-ok correctness down".to_string()),
    );
    script_error(
        &inner,
        1,
        0,
        CaduceusError::Other("zero-ok security down".to_string()),
    );
    script_error(
        &inner,
        2,
        0,
        CaduceusError::Other("zero-ok performance down".to_string()),
    );
    let client = DelayedLaneClient {
        inner,
        delays: [
            Duration::from_millis(300),
            Duration::from_millis(150),
            Duration::ZERO,
        ],
    };
    let (result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg))
        .await
        .expect("zero Ok lanes publish the honest partial");
    validate_review_result(&result).expect("valid v3");
    let review = result.review.expect("review present");
    assert!(
        review.findings.is_empty(),
        "every lane failed: nothing published but the partial"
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
    let mut at = 0usize;
    for lane in ["core/correctness", "core/security", "core/performance"] {
        let clause = format!("lane {lane} failed (worker)");
        let found = degraded[at..]
            .find(&clause)
            .unwrap_or_else(|| panic!("degraded names {clause} in lane order"));
        at += found + clause.len();
    }
    assert!(
        degraded.contains("findings from 0 of 3 lanes"),
        "trailer counts zero reporting lanes"
    );
    assert_eq!(
        capture.lane_failures, result.meta.lane_failures,
        "capture echo equals the published wire records"
    );
    assert_eq!(
        capture.lane_failures.len(),
        3,
        "all three failures echo into the capture"
    );
    assert_eq!(
        capture.lane_failures[0].lane, "core/correctness",
        "echo preserves lane order"
    );
}

/// Order-4 P15: a Cancelled lane aborts the run after every
/// lane future is reaped; nothing publishes.
#[tokio::test]
async fn cancelled_lane_aborts_run_after_reap() {
    let root = tempdir("lanes-cancel-aborts");
    let h = harness(&root, 30).await;
    let prep = prep_for(&h).await;
    let doc_for = |category: &str, title: &str, line: u64| {
        doc(vec![cand(
            "warning",
            category,
            80,
            title,
            "body",
            Some("src/main.rs"),
            Some(line),
            None,
        )])
    };
    let client = FakeClient::no_delay(
        vec![json_response(&doc_for(
            "correctness",
            "correctness sibling",
            2,
        ))],
        vec![json_response(&doc_for("security", "security sibling", 3))],
        vec![json_response(&doc_for(
            "performance",
            "performance sibling",
            4,
        ))],
        vec![],
    );
    script_error(&client, 1, 0, CaduceusError::Cancelled);
    let err = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg))
        .await
        .expect_err("cancelled lane aborts the run");
    assert!(
        matches!(err, CaduceusError::Cancelled),
        "run aborts with Cancelled"
    );
    assert_eq!(
        client.requests.lock().expect("lock").len(),
        3,
        "every lane was reaped before the abort returned"
    );
}

/// Order-4 P14: degraded-Ok lanes count as ran — with every
/// lane degraded-Ok (round budget exhausted, findings in the
/// forced-final pass), the run publishes those findings
/// instead of the zero-Ok paths.
#[tokio::test]
async fn degraded_ok_lanes_count_as_ran() {
    let root = tempdir("lanes-degraded-ok-ran");
    let h = harness(&root, 30).await;
    let prep = prep_for(&h).await;
    let lane_pair = |category: &str, title: &str, line: u64| {
        vec![
            tool_call_response("c1", "read_file", r#"{"path":"src/main.rs"}"#, Some(10)),
            json_response(&doc(vec![cand(
                "warning",
                category,
                80,
                title,
                "body",
                Some("src/main.rs"),
                Some(line),
                None,
            )])),
        ]
    };
    let client = FakeClient::no_delay(
        lane_pair("correctness", "correctness sibling", 2),
        lane_pair("security", "security sibling", 3),
        lane_pair("performance", "performance sibling", 4),
        vec![
            verifier_confirmed(),
            verifier_confirmed(),
            verifier_confirmed(),
        ],
    );
    let mut inp = inputs(&h.cfg);
    inp.use_tools = true;
    inp.budgets.max_rounds = 1;
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inp)
        .await
        .expect("degraded-Ok lanes publish their findings");
    validate_review_result(&result).expect("valid v3");
    let review = result.review.expect("review present");
    assert_eq!(
        review.findings.len(),
        3,
        "every degraded-Ok lane contributes its findings"
    );
    assert!(
        result
            .meta
            .degraded_reason
            .as_deref()
            .is_some_and(|note| note.contains("round budget exhausted")),
        "degraded reasons survive the merge"
    );
    assert!(
        result.meta.lane_failures.is_empty(),
        "degraded-Ok is not a lane failure"
    );
}

/// O6 · Ok-path capture: per-lane usage splits concatenate
/// to the whole-run finder usage, in lane order.
#[tokio::test]
async fn o6_mixed_ok_capture_splits_concatenate() {
    let root = tempdir("lanes-o6-splits");
    let h = harness(&root, 40).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::no_delay(
        vec![usage_response(
            &doc(vec![cand(
                "warning",
                "correctness",
                80,
                "split correctness claim",
                "body",
                Some("src/main.rs"),
                Some(2),
                None,
            )]),
            100,
        )],
        vec![usage_response(
            &doc(vec![cand(
                "warning",
                "security",
                80,
                "split security claim",
                "body",
                Some("src/main.rs"),
                Some(12),
                None,
            )]),
            200,
        )],
        vec![usage_response(
            &doc(vec![cand(
                "warning",
                "performance",
                80,
                "split performance claim",
                "body",
                Some("src/main.rs"),
                Some(22),
                None,
            )]),
            300,
        )],
        vec![verifier_confirmed(); 3],
    );
    let mut inp = inputs(&h.cfg);
    inp.instruction = Some(format!(
        "OPERATOR_MARKER\n\n## Lane focus\n{}",
        LANES[1].focus_markdown
    ));
    let (result, capture) = run_engine(&client, &prep, &h.tools, &inp)
        .await
        .expect("engine run");
    client.assert_exhausted();
    let review = result.review.expect("review present");
    assert_eq!(
        review.findings.len(),
        3,
        "every lane finding publishes on the mixed run"
    );
    assert_eq!(
        capture.capture_schema_version, CAPTURE_SCHEMA_VERSION,
        "capture stamps the schema constant"
    );
    let lanes: Vec<&str> = capture
        .finder_lane_usage_responses
        .iter()
        .map(|entry| entry.lane.as_str())
        .collect();
    assert_eq!(
        lanes,
        vec!["core/correctness", "core/security", "core/performance"],
        "lane usage entries in lane order"
    );
    let split_totals: Vec<Option<u64>> = capture
        .finder_lane_usage_responses
        .iter()
        .flat_map(|entry| {
            entry
                .usage_responses
                .iter()
                .map(|u| u.as_ref().and_then(|t| t.total_tokens))
        })
        .collect();
    let whole_totals: Vec<Option<u64>> = capture
        .finder_usage_responses
        .iter()
        .map(|u| u.as_ref().and_then(|t| t.total_tokens))
        .collect();
    assert_eq!(
        split_totals,
        vec![Some(100), Some(200), Some(300)],
        "lane splits carry each lane usage"
    );
    assert_eq!(
        split_totals, whole_totals,
        "lane splits concatenate to the whole-run finder usage"
    );
    assert!(
        capture.lane_failures.is_empty(),
        "clean run carries an empty failure echo"
    );
    assert!(
        capture.lane_skips.is_empty(),
        "clean run carries no skip strata"
    );
    assert_eq!(
        capture.lane_failures, result.meta.lane_failures,
        "capture echo equals the published wire records"
    );
}

/// Tier-A static trigger line for the static-publish
/// cells (private-key rule fires on any added line).
const STATIC_TIER_A_LINE: &str = concat!(
    "    const KEY: &str = \"-----BEGIN RSA PRIVATE ",
    "KEY-----\";",
);

fn ceiling_queue() -> Vec<ChatResponse> {
    // The second response also carries an empty-findings
    // body: in-loop it is ignored (tool calls take
    // precedence), but a lane the S3 pool drain-stop ends
    // at its round-1 check consumes it in the forced-final
    // pass, which must still parse (dedupe pin below).
    let mut second =
        tool_response_with_usage("c2", "read_file", r#"{"path":"src/main.rs"}"#, 30, 30);
    second.content = Some(r#"{"findings":[]}"#.to_string());
    vec![
        tool_response_with_usage("c1", "search", r#"{"pattern":"println"}"#, 30, 30),
        second,
    ]
}

fn ceiling_budgets() -> caduceus::review::engine::r#loop::LoopBudgets {
    caduceus::review::engine::r#loop::LoopBudgets {
        max_rounds: 6,
        max_calls: 10,
        max_tool_bytes: 1_000_000,
        max_tokens: 100,
        max_prompt_tokens: caduceus::review::engine::finder::DEFAULT_MAX_PROMPT_TOKENS,
        diet_retain_keys: 5,
        diet_retain_bytes: 128 * 1024,
        tool_batching: false,
        coverage_token_nudge: false,
        saturation_clean_exit_guard: false,
        deadline: None,
    }
}

/// P11, flipped by L4 S5: all lanes failed + static empty
/// publishes the honest partial — findings empty, every
/// lane's failure class named in the degraded aggregate and
/// the wire echo, summary Incomplete; zero verifier sends.
#[tokio::test]
async fn p11_all_failed_static_empty_publishes_partial() {
    let root = tempdir("lanes-p11");
    let h = harness(&root, 10).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::no_delay(vec![], vec![], vec![], vec![]);
    inject_error(
        &client,
        "core/correctness",
        CaduceusError::LlmApi {
            status: 401,
            message: "auth rejected".to_string(),
        },
    );
    inject_error(
        &client,
        "core/security",
        CaduceusError::LlmApi {
            status: 500,
            message: "provider down".to_string(),
        },
    );
    inject_error(
        &client,
        "core/performance",
        CaduceusError::Other("worker boom".to_string()),
    );
    let (result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg))
        .await
        .expect("all-failed static-empty publishes the honest partial");
    validate_review_result(&result).expect("valid v3");
    let review = result.review.expect("review present");
    assert!(
        review.findings.is_empty(),
        "all lanes failed, static empty: nothing published but the partial"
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
    for clause in [
        "lane core/correctness failed (terminal)",
        "lane core/security failed (infrastructure)",
        "lane core/performance failed (worker)",
    ] {
        assert!(degraded.contains(clause), "degraded names {clause}");
    }
    assert!(capture.degraded, "published record is degraded");
    assert_eq!(
        capture.gate_ran, result.meta.gate_ran,
        "capture gate echo matches the published meta"
    );
    assert!(
        capture.finder_lane_usage_responses.is_empty(),
        "zero Ok lanes: no completed splits to join"
    );
    assert!(capture.lane_skips.is_empty(), "no lane skipped");
    assert_eq!(
        capture.lane_failures, result.meta.lane_failures,
        "capture echo equals the published wire records"
    );
    let echo_classes: Vec<&str> = capture
        .lane_failures
        .iter()
        .map(|record| record.class.as_str())
        .collect();
    assert_eq!(
        echo_classes,
        vec!["terminal", "infrastructure", "worker"],
        "echo carries the wire trio in lane order"
    );
    assert_eq!(verifier_send_count(&client), 0, "P11 zero verifier sends");
    assert_eq!(
        client.requests.lock().expect("lock").len(),
        3,
        "P11 exactly one finder send per lane"
    );
}

/// P12: all lanes failed + Tier-A static hit ⇒ static-only
/// publish with 3 wire records in lane order (trio classes),
/// the O-6 aggregate, gate stamps, `finder_model=None`, and
/// no error message interpolated into summary or degraded.
#[tokio::test]
async fn p12_all_failed_static_tier_a_publishes_static_only() {
    let root = tempdir("lanes-p12");
    let h = harness_with_extra_line(&root, 10, Some(STATIC_TIER_A_LINE)).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::no_delay(vec![], vec![], vec![], vec![]);
    inject_error(
        &client,
        "core/correctness",
        CaduceusError::LlmApi {
            status: 401,
            message: "bad creds SECRETVAL".to_string(),
        },
    );
    inject_error(
        &client,
        "core/security",
        CaduceusError::LlmApi {
            status: 429,
            message: concat!(
                "rate limited SECRETVAL -----BEGIN PRIVATE ",
                "KEY-----\nBODYSECRET"
            )
            .to_string(),
        },
    );
    inject_error(
        &client,
        "core/performance",
        CaduceusError::Other("plain boom".to_string()),
    );
    let mut inp = inputs(&h.cfg);
    inp.secret = Some("SECRETVAL".to_string());
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inp)
        .await
        .expect("static-only publish");
    validate_review_result(&result).expect("valid v3");
    let review = result.review.expect("review present");
    assert_eq!(review.findings.len(), 1, "only the static row publishes");
    assert_eq!(
        review.findings[0].gate,
        Some(GateStratum::StaticExempt),
        "static row is StaticExempt"
    );
    let failures = &result.meta.lane_failures;
    assert_eq!(failures.len(), 3, "three wire failure records");
    let lanes: Vec<&str> = failures.iter().map(|f| f.lane.as_str()).collect();
    assert_eq!(
        lanes,
        vec!["core/correctness", "core/security", "core/performance"],
        "wire records in lane order"
    );
    let classes: Vec<&str> = failures.iter().map(|f| f.class.as_str()).collect();
    assert_eq!(
        classes,
        vec!["terminal", "infrastructure", "worker"],
        "trio classes in lane order"
    );
    for record in failures {
        assert!(record.lane.len() <= 64, "lane id within cap");
        assert!(record.class.len() <= 32, "class within cap");
        assert!(record.message.len() <= 512, "message within cap");
        assert!(!record.message.contains("SECRETVAL"), "secret scrubbed");
        assert!(
            !record.message.contains("BEGIN PRIVATE KEY"),
            "PEM header scrubbed"
        );
        assert!(!record.message.contains("BODYSECRET"), "PEM body scrubbed");
    }
    assert_eq!(
        result.meta.degraded_reason.as_deref(),
        Some(
            "lane core/correctness failed (terminal); \
             lane core/security failed (infrastructure); \
             lane core/performance failed (worker); findings from 0 of 3 lanes."
        ),
        "P12 O-6 aggregate byte-exact"
    );
    assert!(
        review.summary.contains("findings from 0 of 3 lanes."),
        "summary carries the aggregate"
    );
    assert!(
        !review.summary.contains("rate limited"),
        "wire message never interpolated into the summary"
    );
    assert!(
        !review.summary.contains("SECRETVAL"),
        "no secret in summary"
    );
    assert!(
        !review.summary.contains("BODYSECRET"),
        "no PEM body in summary"
    );
    assert!(result.meta.gate_ran, "gate entered on static-only publish");
    assert_eq!(
        result.meta.rubric_version,
        Some(1),
        "rubric stamped on static-only publish"
    );
    assert_eq!(
        result.meta.verifier_model, None,
        "no verifier model on static-only publish"
    );
    assert_eq!(
        result.meta.finder_model, None,
        "finder_model None when zero Ok lanes"
    );
    assert_eq!(
        verifier_send_count(&client),
        0,
        "zero verifier sends for finder-shaped rows"
    );
    assert_eq!(
        result.meta.usage_calls_total, 1,
        "finder first-call failures carry no usage element; synth's blind reply counts once"
    );
    assert_eq!(
        _capture.lane_failures, result.meta.lane_failures,
        "order-6 capture echoes the wire trio verbatim"
    );
    assert!(
        _capture.finder_lane_usage_responses.is_empty(),
        "zero Ok lanes: no completed splits to join"
    );
    assert!(_capture.lane_skips.is_empty(), "no lane skipped");
}

/// P12 twin: all lanes deadline-skipped pre-launch
/// + Tier-A static hit ⇒ static-only publish with the N=0
/// skipped-clause aggregate (not the legacy join).
#[tokio::test]
async fn p12_twin_all_skipped_static_tier_a_publishes_static_only() {
    let root = tempdir("lanes-p12-twin");
    let h = harness_with_extra_line(&root, 10, Some(STATIC_TIER_A_LINE)).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::no_delay(vec![], vec![], vec![], vec![]);
    let mut inp = inputs(&h.cfg);
    inp.budgets.deadline = Some(
        Instant::now()
            .checked_sub(Duration::from_secs(1))
            .unwrap_or_else(Instant::now),
    );
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inp)
        .await
        .expect("skipped plus static publishes static-only");
    validate_review_result(&result).expect("valid v3");
    let review = result.review.expect("review present");
    assert_eq!(review.findings.len(), 1, "only the static row publishes");
    assert_eq!(
        review.findings[0].gate,
        Some(GateStratum::StaticExempt),
        "static row is StaticExempt"
    );
    assert!(
        result.meta.lane_failures.is_empty(),
        "skipped lanes never become wire failures"
    );
    assert_eq!(
        result.meta.degraded_reason.as_deref(),
        Some(
            "lane core/correctness skipped (skipped_deadline); \
             lane core/security skipped (skipped_deadline); \
             lane core/performance skipped (skipped_deadline); findings from 0 of 3 lanes."
        ),
        "all-skipped aggregate byte-exact"
    );
    assert_eq!(
        result.meta.finder_model, None,
        "finder_model None when zero Ok lanes"
    );
    assert!(
        client.requests.lock().expect("lock").is_empty(),
        "zero sends past the shared deadline"
    );
    assert_eq!(_capture.lane_skips.len(), 3, "every skip joins the capture");
    let skip_lanes: Vec<&str> = _capture
        .lane_skips
        .iter()
        .map(|skip| skip.lane.as_str())
        .collect();
    assert_eq!(
        skip_lanes,
        vec!["core/correctness", "core/security", "core/performance"],
        "skip strata in lane order"
    );
    assert!(
        _capture
            .lane_skips
            .iter()
            .all(|skip| skip.reason == "skipped_deadline"),
        "deadline skip reason pinned on every stratum"
    );
    assert!(
        _capture.lane_failures.is_empty(),
        "skips never echo as failures"
    );
    assert!(
        _capture.finder_lane_usage_responses.is_empty(),
        "no fabricated usage splits for never-launched lanes"
    );
    assert!(
        _capture.finder_lane_loop_stats.is_empty(),
        "never-launched lanes carry no loop stats rows (#581)"
    );
    assert_eq!(
        _capture.finder_lane_loop_stats.len(),
        _capture.finder_lane_usage_responses.len(),
        "stats/splits alignment holds at zero launched lanes"
    );
}

/// Aggregation cells + P17 golden: mixed run (1 failed, 2 Ok)
/// isolates the failure, aggregates Ok usage, drops only Ok
/// lanes' drops, stamps first-Ok `finder_model`, and renders
/// the byte-exact O-6 golden without the wire message.
#[tokio::test]
async fn mixed_run_golden_first_ok_model_and_usage() {
    let root = tempdir("lanes-mixed-golden");
    let h = harness(&root, 30).await;
    let prep = prep_for(&h).await;
    let correctness_doc = doc(vec![
        cand(
            "warning",
            "correctness",
            80,
            "corr claim",
            "body",
            Some("src/main.rs"),
            Some(2),
            None,
        ),
        cand(
            "warning",
            "security",
            80,
            "off lane claim",
            "body",
            Some("src/main.rs"),
            Some(12),
            None,
        ),
    ]);
    let client = FakeClient::no_delay(
        vec![usage_response_modelled(
            &correctness_doc,
            "model-corr",
            10,
            5,
        )],
        vec![],
        vec![usage_response_modelled(
            r#"{"findings":[]}"#,
            "model-perf",
            20,
            7,
        )],
        vec![verifier_confirmed()],
    );
    inject_error(
        &client,
        "core/security",
        CaduceusError::LlmApi {
            status: 429,
            message: "INFRA-MARKER rate limited".to_string(),
        },
    );
    let (result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg))
        .await
        .expect("mixed run publishes");
    validate_review_result(&result).expect("valid v3");
    let review = result.review.expect("review present");
    assert_eq!(
        review.findings.len(),
        1,
        "only the Ok-lane candidate publishes"
    );
    assert_eq!(
        result.meta.lane_failures.len(),
        1,
        "one wire failure record"
    );
    assert_eq!(
        result.meta.lane_failures[0].lane, "core/security",
        "failure attributed to the security lane"
    );
    assert_eq!(
        result.meta.lane_failures[0].class, "infrastructure",
        "429 classifies infrastructure"
    );
    assert!(
        result.meta.lane_failures[0]
            .message
            .contains("INFRA-MARKER"),
        "wire message carries the scrubbed error text"
    );
    assert_eq!(
        result.meta.degraded_reason.as_deref(),
        Some(
            "lane core/security failed (infrastructure); \
             findings from 2 of 3 lanes."
        ),
        "P17 golden byte-exact"
    );
    assert!(
        review
            .summary
            .starts_with("**Incomplete review:** lane core/security failed (infrastructure)"),
        "summary prefix is single (build_summary owns it)"
    );
    assert!(
        !review
            .summary
            .contains("**Incomplete review:** **Incomplete review:**"),
        "no doubled prefix in the rendered summary"
    );
    assert!(
        !review.summary.contains("INFRA-MARKER"),
        "wire message never interpolated into the summary"
    );
    assert_eq!(
        result.meta.finder_model.as_deref(),
        Some("model-corr"),
        "finder_model is the first Ok lane model"
    );
    let usage = result.meta.usage.expect("usage present");
    assert_eq!(usage.prompt_tokens, Some(30), "prompt usage sums Ok lanes");
    assert_eq!(
        usage.completion_tokens,
        Some(12),
        "completion usage sums Ok lanes"
    );
    assert_eq!(
        result.meta.usage_calls_total, 4,
        "two finder responses plus one verifier response plus synth"
    );
    assert_eq!(
        result.meta.usage_prompt_n, 2,
        "prompt denominator counts reporting calls"
    );
    assert_eq!(result.meta.tool_calls, 0, "single-call path tool_calls");
    assert_eq!(
        off_lane_drop_count(&capture),
        1,
        "Ok-lane drop counted; failed lane contributes none"
    );
}

/// All-ceiling twin: every lane exhausts a budget
/// (degraded-Ok, Rule 3) ⇒ publishes with empty wire
/// failures and the deduped note join: identical per-lane
/// notes collapse to one clause with their lane count,
/// distinct notes keep first-seen order — never the reserved
/// Err, never skipped clauses. The pool cap (300) binds below
/// the summed walls (360), so the
/// slowest lane in poll order pool-drains below its own
/// wall while the lanes that reached theirs keep the
/// `tokens` note (wall-first labelling).
#[tokio::test]
async fn all_ceiling_lanes_dedupe_identical_notes() {
    let root = tempdir("lanes-all-ceiling");
    let h = harness(&root, 10).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::no_delay(ceiling_queue(), ceiling_queue(), ceiling_queue(), vec![]);
    let mut inp = inputs(&h.cfg);
    inp.use_tools = true;
    inp.budgets = ceiling_budgets();
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inp)
        .await
        .expect("all-ceiling run publishes");
    validate_review_result(&result).expect("valid v3");
    assert!(
        result.meta.lane_failures.is_empty(),
        "ceiling lanes are Ok, never wire failures"
    );
    let expected = "token budget exhausted (2 lanes); \
                    findings emitted in a final pass; \
                    shared review token pool drained; \
                    findings emitted in a final pass";
    assert_eq!(
        result.meta.degraded_reason.as_deref(),
        Some(expected),
        "identical ceiling notes dedupe with count, distinct note keeps its place"
    );
    assert!(
        !result
            .meta
            .degraded_reason
            .as_deref()
            .unwrap_or_default()
            .contains("skipped_token_ceiling"),
        "no ceiling skip stratum anywhere"
    );
}

/// Mixed ceiling cell: one transport failure + one
/// ceiling-degraded Ok + one clean Ok ⇒ the clause names only
/// the failure; the ceiling note rides the notes tail.
#[tokio::test]
async fn mixed_ceiling_note_rides_aggregate_tail() {
    let root = tempdir("lanes-mixed-ceiling");
    let h = harness(&root, 10).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::no_delay(
        vec![],
        ceiling_queue(),
        vec![json_response(r#"{"findings":[]}"#)],
        vec![],
    );
    inject_error(
        &client,
        "core/correctness",
        CaduceusError::LlmApi {
            status: 500,
            message: "provider down".to_string(),
        },
    );
    let mut inp = inputs(&h.cfg);
    inp.use_tools = true;
    inp.budgets = ceiling_budgets();
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inp)
        .await
        .expect("mixed ceiling run publishes");
    validate_review_result(&result).expect("valid v3");
    assert_eq!(
        result.meta.degraded_reason.as_deref(),
        Some(
            "lane core/correctness failed (infrastructure); \
             findings from 2 of 3 lanes: \
             token budget exhausted; \
             findings emitted in a final pass"
        ),
        "ceiling note rides the aggregate tail byte-exact"
    );
    assert_eq!(
        result.meta.lane_failures.len(),
        1,
        "only the transport failure is on the wire"
    );
}

/// P16: shuffled completion timing ⇒ byte-identical
/// serialised findings and capture lane order.
#[tokio::test]
async fn p16_serialised_findings_stable_across_completion_timing() {
    let root = tempdir("lanes-p16");
    let h = harness(&root, 90).await;
    let prep = prep_for(&h).await;
    let correctness_doc = doc(vec![cand(
        "warning",
        "correctness",
        80,
        "corr claim",
        "body",
        Some("src/main.rs"),
        Some(2),
        None,
    )]);
    let security_doc = doc(vec![cand(
        "warning",
        "security",
        80,
        "sec claim",
        "body",
        Some("src/main.rs"),
        Some(32),
        None,
    )]);
    let performance_doc = doc(vec![cand(
        "warning",
        "performance",
        80,
        "perf claim",
        "body",
        Some("src/main.rs"),
        Some(42),
        None,
    )]);
    let queues = || {
        (
            vec![json_response(&correctness_doc)],
            vec![json_response(&security_doc)],
            vec![json_response(&performance_doc)],
            vec![
                verifier_confirmed(),
                verifier_confirmed(),
                verifier_confirmed(),
            ],
        )
    };
    let (c1, s1, p1, v1) = queues();
    let fast = FakeClient::no_delay(c1, s1, p1, v1);
    let (result_fast, capture_fast) = run_engine(&fast, &prep, &h.tools, &inputs(&h.cfg))
        .await
        .expect("fast run");
    let (c2, s2, p2, v2) = queues();
    let slow = FakeClient::laned_with_delay(c2, s2, p2, v2, Duration::from_millis(50));
    let (result_slow, capture_slow) = run_engine(&slow, &prep, &h.tools, &inputs(&h.cfg))
        .await
        .expect("slow run");
    let findings_fast =
        serde_json::to_string(&result_fast.review.expect("review present").findings)
            .expect("serialise findings");
    let findings_slow =
        serde_json::to_string(&result_slow.review.expect("review present").findings)
            .expect("serialise findings");
    assert_eq!(
        findings_fast, findings_slow,
        "serialised findings byte-identical across completion timing"
    );
    let lane_order = |capture: &caduceus::review::engine::capture::CaptureRecord| {
        capture
            .clusters
            .iter()
            .map(|cluster| cluster.representative.source_finder.clone())
            .collect::<Vec<String>>()
    };
    assert_eq!(
        lane_order(&capture_fast),
        lane_order(&capture_slow),
        "capture lane order identical across completion timing"
    );
    assert_eq!(
        lane_order(&capture_fast),
        vec![
            "core/correctness".to_string(),
            "core/security".to_string(),
            "core/performance".to_string()
        ],
        "capture order is lane order"
    );
}

/// P17 direct mapping-fn cells: cap 8, lane/class/message
/// caps, secret + PEM absence (scrub BEFORE truncate, incl.
/// a secret straddling byte 512), the class table, and the
/// multibyte-at-512 boundary cell.
#[test]
fn p17_lane_failure_records_caps_class_and_scrub() {
    let planted_secret = concat!("P17", "SECRET");
    let class_cases: Vec<(CaduceusError, &str)> = vec![
        (
            CaduceusError::LlmApi {
                status: 0,
                message: "unparseable".to_string(),
            },
            "terminal",
        ),
        (
            CaduceusError::LlmApi {
                status: 401,
                message: "unauthorized".to_string(),
            },
            "terminal",
        ),
        (CaduceusError::Config("bad config".to_string()), "terminal"),
        (
            CaduceusError::ConfigMissingSection {
                path: "/home/test/.config/caduceus/config.yaml".to_string(),
            },
            "terminal",
        ),
        (
            CaduceusError::ModelRefusal {
                reason: "content blocked by policy".to_string(),
            },
            "terminal",
        ),
        (
            CaduceusError::LlmApi {
                status: 429,
                message: "rate limited".to_string(),
            },
            "infrastructure",
        ),
        (
            CaduceusError::LlmApi {
                status: 500,
                message: "server error".to_string(),
            },
            "infrastructure",
        ),
        (
            CaduceusError::LlmApi {
                status: 503,
                message: "unavailable".to_string(),
            },
            "infrastructure",
        ),
        (CaduceusError::Other("decode broke".to_string()), "worker"),
        // L4 S5: the wire trio is aligned with the scheduler taxonomy
        // (classify_error maps 400 to Terminal) because the tick now
        // routes zero-Ok partials by the wire class; this cell was
        // "worker" before the alignment.
        (
            CaduceusError::LlmApi {
                status: 400,
                message: "bad request".to_string(),
            },
            "terminal",
        ),
        (
            CaduceusError::Git {
                operation: "push",
                stderr: "rejected".to_string(),
            },
            "worker",
        ),
    ];
    for (error, class) in &class_cases {
        let records = lane_failure_records(&[("core/security", error)], Some(planted_secret));
        assert_eq!(records.len(), 1, "one record per failure");
        assert_eq!(records[0].class, *class, "class trio cell");
        assert!(records[0].class.len() <= 32, "class within cap");
        assert!(records[0].lane.len() <= 64, "lane within cap");
        assert!(records[0].message.len() <= 512, "message within cap");
    }
    // Cap 8: ten failures in, eight records out.
    let many: Vec<CaduceusError> = (0..10)
        .map(|n| CaduceusError::Other(format!("failure {n}")))
        .collect();
    let refs: Vec<(&str, &CaduceusError)> = many.iter().map(|e| ("core/security", e)).collect();
    assert_eq!(
        lane_failure_records(&refs, None).len(),
        8,
        "records capped at eight"
    );
    // Lane id truncation at 64B.
    let long_lane = "x".repeat(70);
    let records = lane_failure_records(
        &[(
            long_lane.as_str(),
            &CaduceusError::Other("boom".to_string()),
        )],
        None,
    );
    assert_eq!(records[0].lane.len(), 64, "lane truncated to 64 bytes");
    // Secret + PEM scrubbed from the message.
    let pem_header = concat!("-----BEGIN PRIVATE ", "KEY-----");
    let pem_footer = concat!("-----END PRIVATE ", "KEY-----");
    let planted = CaduceusError::Other(format!(
        "leak {planted_secret} {pem_header}\nPEM169BODY\n{pem_footer} tail"
    ));
    let records = lane_failure_records(&[("core/security", &planted)], Some(planted_secret));
    assert!(
        !records[0].message.contains(planted_secret),
        "secret absent"
    );
    assert!(
        !records[0].message.contains("BEGIN PRIVATE KEY"),
        "PEM header absent"
    );
    assert!(
        !records[0].message.contains("PEM169BODY"),
        "PEM body absent"
    );
    // Scrub precedes truncate: a secret straddling byte 512
    // leaves no residue (truncate-first would keep P17SECR).
    let straddling = CaduceusError::Other(format!("{} {planted_secret} tail", "a".repeat(505)));
    let records = lane_failure_records(&[("core/security", &straddling)], Some(planted_secret));
    assert!(
        !records[0].message.contains("P17SECR"),
        "no straddling-secret residue"
    );
    assert!(records[0].message.len() <= 512, "message within cap");
    // Multibyte scalar straddling byte 512 truncates on a
    // char boundary without panicking (511 a's survive; the
    // 2-byte scalar starting at offset 511 is cut whole).
    let multibyte = CaduceusError::Other(format!("{}é{}", "a".repeat(511), "b".repeat(50)));
    let records = lane_failure_records(&[("core/security", &multibyte)], None);
    assert_eq!(
        records[0].message.len(),
        511,
        "boundary-safe cut before the straddling scalar"
    );
    assert!(
        records[0].message.chars().all(|c| c == 'a'),
        "only whole scalars survive the cut"
    );
    // Plain ASCII overlong message truncates to exactly 512.
    let long = CaduceusError::Other("m".repeat(600));
    let records = lane_failure_records(&[("core/security", &long)], None);
    assert_eq!(
        records[0].message.len(),
        512,
        "message truncated to 512 bytes"
    );
}

/// L4 S5 · wire/scheduler class agreement for lane-realistic
/// variants: the tick routes a nothing-reviewed zero-Ok
/// publish by translating the first lane record's wire class
/// back to a scheduler FailureClass, so for every error a
/// finder lane can carry (provider LlmApi/Http, ModelRefusal,
/// decode Other — Cancelled never reaches the records) the
/// round trip must equal classify_error. Non-lane variants
/// (Config/Git/…) are pre-lane engine errors the tick Err
/// arm classifies directly; their wire classes predate S5
/// and stay pinned by the P17 trio table above.
#[tokio::test]
async fn lane_realistic_wire_class_agrees_with_scheduler_classify() {
    let mut cases: Vec<CaduceusError> = [
        0, 200, 301, 400, 401, 402, 403, 404, 408, 413, 418, 422, 429, 500, 503,
    ]
    .into_iter()
    .map(|status| CaduceusError::LlmApi {
        status,
        message: "probe".to_string(),
    })
    .collect();
    let transport = reqwest::Client::new()
        .get("http://127.0.0.1:1/")
        .send()
        .await
        .expect_err("loopback port refuses");
    cases.push(CaduceusError::Http(transport));
    cases.push(CaduceusError::ModelRefusal {
        reason: "refused".to_string(),
    });
    cases.push(CaduceusError::Other("decode broke".to_string()));
    for error in &cases {
        let records = lane_failure_records(&[("core/security", error)], None);
        assert_eq!(records.len(), 1, "one record per failure");
        let via_wire = match records[0].class.as_str() {
            "terminal" => FailureClass::Terminal,
            "infrastructure" => FailureClass::Infrastructure,
            _ => FailureClass::Worker,
        };
        assert_eq!(
            via_wire,
            classify_error(error),
            "wire/scheduler class agreement"
        );
    }
}

/// O6 · Lane-merged boundary: the shipped caps (25 kept
/// findings per lane, 25 static findings) bound the merged
/// pool at exactly the 100 run cap, so the truncation
/// record stays at zero with the pinned reason while the
/// capture carries the full lane-merged pool. Five marker
/// files at the per-rule-per-file hit cap mint the 25
/// static findings. (Caduceus auto-review gen-1 rename: this pin asserts
/// the at-cap zero; count>0 serialisation is pinned by
/// `r2_truncated_record_passthrough` in capture_test.rs.)
#[tokio::test]
async fn o6_lane_merged_at_cap_records_zero_truncation() {
    let root = tempdir("lanes-o6-overflow");
    let mut main_content = String::from("fn main() {\n");
    for n in 2..=700 {
        main_content.push_str(&format!("    println!(\"line-{n}\");\n"));
    }
    main_content.push_str("}\n");
    let marker_file = |name: &str| {
        let mut content = String::from("fn m() {\n");
        for _ in 0..5 {
            content.push_str("<<<<<<< HEAD\n");
            for _ in 0..11 {
                content.push_str("    println!(\"filler\");\n");
            }
        }
        content.push_str("}\n");
        (format!("src/{name}.rs"), content)
    };
    let extra_files: Vec<(String, String)> =
        (0..5).map(|i| marker_file(&format!("m{i}"))).collect();
    let h = harness_with_head(&root, main_content, &extra_files).await;
    let prep = prep_for(&h).await;
    let lane_doc = |category: &str, first_line: u32| {
        let cands: Vec<_> = (0..26)
            .map(|i| {
                cand(
                    "warning",
                    category,
                    80,
                    &format!("overflow {category} claim {i}"),
                    "body",
                    Some("src/main.rs"),
                    Some(u64::from(first_line + 6 * i)),
                    None,
                )
            })
            .collect();
        doc(cands)
    };
    let client = FakeClient::no_delay(
        vec![json_response(&lane_doc("correctness", 190))],
        vec![json_response(&lane_doc("security", 360))],
        vec![json_response(&lane_doc("performance", 530))],
        vec![verifier_confirmed(); 100],
    );
    let (result, capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg))
        .await
        .expect("engine run");
    let review = result.review.expect("review present");
    let static_n = capture
        .clusters
        .iter()
        .filter(|c| c.representative.source_finder.starts_with("static:"))
        .count();
    assert_eq!(
        review.findings.len(),
        100,
        "run cap holds at one hundred findings"
    );
    assert_eq!(static_n, 25, "static cap contributes twenty-five findings");
    assert_eq!(
        capture.truncated_clusters.count, 0,
        "pool at the cap records zero truncation"
    );
    assert_eq!(
        capture.truncated_clusters.reason, "dedupe_cap_100",
        "pinned truncation reason recorded on the capture"
    );
}

// ── Order 7 P18: gate-stamp passthrough cells ─────────────────────
//
// Pre-recorded flake policy (recorded
// before the first run of these cells): the rerun budget for
// assertion-class failures is ZERO — a red cell is investigated
// and dispositioned by error shape, never rerun-to-green. Only
// timeout/connect-shaped infra failures are discriminated by
// their failure text, named in the
// PR body, and not counted as product failures.

use std::collections::VecDeque;
use std::sync::atomic::AtomicUsize;
use std::sync::Mutex;

/// Permit-gated finder double for P18: each lane's response is
/// held until the test releases that lane's `Notify` permit, so
/// completion order is injected data set before the run — never
/// `sleep` or wall-clock. The shared delayed
/// `FakeClient` remains the semaphore-peak cell only.
struct GatedFake {
    correctness: Mutex<VecDeque<ChatResponse>>,
    security: Mutex<VecDeque<ChatResponse>>,
    performance: Mutex<VecDeque<ChatResponse>>,
    verifier: Mutex<VecDeque<ChatResponse>>,
    gates: [tokio::sync::Notify; 3],
    done: [tokio::sync::Notify; 3],
    completion_log: Mutex<Vec<&'static str>>,
    verifier_calls: AtomicUsize,
}

const P18_LANES: [&str; 3] = ["correctness", "security", "performance"];

impl GatedFake {
    fn new(
        correctness: Vec<ChatResponse>,
        security: Vec<ChatResponse>,
        performance: Vec<ChatResponse>,
        verifier: Vec<ChatResponse>,
    ) -> Self {
        Self {
            correctness: Mutex::new(correctness.into()),
            security: Mutex::new(security.into()),
            performance: Mutex::new(performance.into()),
            verifier: Mutex::new(verifier.into()),
            gates: [
                tokio::sync::Notify::new(),
                tokio::sync::Notify::new(),
                tokio::sync::Notify::new(),
            ],
            done: [
                tokio::sync::Notify::new(),
                tokio::sync::Notify::new(),
                tokio::sync::Notify::new(),
            ],
            completion_log: Mutex::new(Vec::new()),
            verifier_calls: AtomicUsize::new(0),
        }
    }
}

impl ChatClient for GatedFake {
    fn complete(
        &self,
        request: ChatRequest,
        _cancel: Option<tokio_util::sync::CancellationToken>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = CaduceusResult<ChatResponse>> + Send + '_>,
    > {
        let fail = |reason: &str| -> ! {
            // The engine catches lane panics. Unblock the releaser so the completion check fails.
            for done in &self.done {
                done.notify_one();
            }
            panic!("invalid gated request: {reason}");
        };
        let route = match FakeClient::classify(&request) {
            Ok(route) => route,
            Err(reason) => fail(reason),
        };
        if route.is_synth() {
            return Box::pin(async move {
                Ok(ChatResponse {
                    content: Some(String::new()),
                    tool_calls: Vec::new(),
                    raw_message: None,
                    usage: None,
                    model: String::new(),
                    finish_reason: Some("stop".to_string()),
                    http_attempts: 0,
                    retry_sleep_ms: 0,
                })
            });
        }
        let lane = route.finder_index();
        let queue = match lane {
            Some(0) => &self.correctness,
            Some(1) => &self.security,
            Some(2) => &self.performance,
            None => &self.verifier,
            Some(_) => unreachable!("unknown gated lane"),
        };
        let response = match queue.lock().expect("lock").pop_front() {
            Some(response) => response,
            None if lane.is_none() => {
                panic!("GatedFake verifier queue exhausted: test under-queued its responses")
            }
            None => fail("finder lane queue exhausted"),
        };
        if lane.is_none() {
            self.verifier_calls.fetch_add(1, Ordering::SeqCst);
        }
        Box::pin(async move {
            if let Some(i) = lane {
                self.gates[i].notified().await;
                self.completion_log.lock().expect("lock").push(P18_LANES[i]);
                self.done[i].notify_one();
            }
            Ok(response)
        })
    }
}

fn p18_usage_response(body: &str, model: &str, prompt_tokens: u64) -> ChatResponse {
    ChatResponse {
        content: Some(body.to_string()),
        tool_calls: Vec::new(),
        raw_message: None,
        usage: Some(caduceus::review::TokenUsage {
            prompt_tokens: Some(prompt_tokens),
            completion_tokens: Some(2),
            total_tokens: Some(prompt_tokens + 2),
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
        }),
        model: model.to_string(),
        finish_reason: Some("stop".to_string()),
        http_attempts: 0,
        retry_sleep_ms: 0,
    }
}

/// One P18 run under an injected lane-release order: scripted
/// distinct finding, usage, and model per lane,
/// released in `order` while `run_engine` is joined
/// concurrently. Assertions over the run are sorted multisets
/// (titles, lane stamps, prompt tokens) — per-lane
/// finding/usage/model pairing and model readback are NOT
/// asserted (accepted limit, recorded in the PR body). The
/// releaser awaits each lane's completion `Notify` before
/// releasing the next, so the completion log must equal the
/// injected order exactly.
async fn p18_run(
    tag: &str,
    order: [&'static str; 3],
) -> (
    caduceus::review::ReviewResult,
    caduceus::review::engine::capture::CaptureRecord,
    Vec<&'static str>,
    usize,
) {
    let root = tempdir(tag);
    let h = harness(&root, 60).await;
    let prep = prep_for(&h).await;
    let correctness_doc = doc(vec![cand(
        "warning",
        "correctness",
        80,
        "p18 correctness claim",
        "p18 correctness body",
        Some("src/main.rs"),
        Some(2),
        None,
    )]);
    let security_doc = doc(vec![cand(
        "warning",
        "security",
        80,
        "p18 security claim",
        "p18 security body",
        Some("src/main.rs"),
        Some(12),
        None,
    )]);
    let performance_doc = doc(vec![cand(
        "warning",
        "performance",
        80,
        "p18 performance claim",
        "p18 performance body",
        Some("src/main.rs"),
        Some(22),
        None,
    )]);
    let client = GatedFake::new(
        vec![p18_usage_response(
            &correctness_doc,
            "fake-correctness",
            1101,
        )],
        vec![p18_usage_response(&security_doc, "fake-security", 2202)],
        vec![p18_usage_response(
            &performance_doc,
            "fake-performance",
            3303,
        )],
        vec![
            verifier_confirmed(),
            verifier_confirmed(),
            verifier_confirmed(),
        ],
    );
    let releaser = async {
        for lane_name in order.iter() {
            let idx = P18_LANES
                .iter()
                .position(|l| l == lane_name)
                .expect("known lane");
            client.gates[idx].notify_one();
            client.done[idx].notified().await;
        }
    };
    let inp = inputs(&h.cfg);
    let (run, ()) = tokio::join!(run_engine(&client, &prep, &h.tools, &inp), releaser);
    let (result, capture) = run.expect("engine run");
    let completion = client.completion_log.lock().expect("lock").clone();
    let verifier_calls = client.verifier_calls.load(Ordering::SeqCst);
    (result, capture, completion, verifier_calls)
}

/// P18: with ≥1 Ok lane the capture
/// stamp is the full biconditional `rubric_version=Some(1) ⟺
/// gate_ran`, under two injected completion orders. Distinct
/// per-lane outcomes so a duplicated delivery cannot
/// masquerade as a lane-attributed run.
#[tokio::test]
async fn gate_stamp_passthrough_not_reset_by_lanes() {
    let orders: [[&'static str; 3]; 2] = [
        ["performance", "security", "correctness"],
        ["correctness", "performance", "security"],
    ];
    for (n, order) in orders.iter().enumerate() {
        let tag = format!("lanes-p18-{n}");
        let (result, capture, completion, verifier_calls) = p18_run(&tag, *order).await;
        assert_eq!(
            completion.as_slice(),
            order.as_slice(),
            "completion order is the injected order"
        );
        validate_review_result(&result).expect("valid v3");
        let review = result.review.expect("review present");
        let mut titles: Vec<&str> = review.findings.iter().map(|f| f.title.as_str()).collect();
        titles.sort_unstable();
        assert_eq!(
            titles,
            [
                "p18 correctness claim",
                "p18 performance claim",
                "p18 security claim"
            ],
            "all three distinct lane findings publish"
        );
        let mut stamps: Vec<&str> = review
            .findings
            .iter()
            .map(|f| f.source_finder.as_str())
            .collect();
        stamps.sort_unstable();
        assert_eq!(
            stamps,
            ["core/correctness", "core/performance", "core/security"],
            "published rows carry their own lane stamps"
        );
        assert!(
            capture.gate_ran,
            "gate entered on a live-deadline run with Ok lanes"
        );
        assert_eq!(
            capture.rubric_version,
            Some(caduceus::review::packs::RUBRIC_VERSION),
            "rubric stamp is the landed const value, not reset by lanes"
        );
        assert_eq!(
            capture.rubric_version.is_some(),
            capture.gate_ran,
            "P18 biconditional: stamp present iff gate ran"
        );
        let mut prompts: Vec<u64> = capture
            .finder_usage_responses
            .iter()
            .filter_map(|u| u.as_ref().and_then(|u| u.prompt_tokens))
            .collect();
        prompts.sort_unstable();
        assert_eq!(
            prompts,
            [1101, 2202, 3303],
            "distinct per-lane usage survives the fan-out"
        );
        assert_eq!(verifier_calls, 3, "gate verified one row per lane finding");
    }
}

/// P18 other direction: when the gate is not entered (expired
/// deadline at entry; L4 S5 shape publishes the honest
/// partial carrying the full capture), the stamp pair
/// is `rubric_version=None` with `gate_ran=false` — the ⟸ half
/// of the biconditional. The verifier queue is empty and panics
/// on any call, so zero verifier calls cannot pass silently.
#[tokio::test]
async fn gate_stamp_absent_when_gate_not_entered() {
    let root = tempdir("lanes-p18-gateoff");
    let h = harness(&root, 30).await;
    let prep = prep_for(&h).await;
    let security_doc = doc(vec![cand(
        "warning",
        "security",
        80,
        "p18 gateoff claim",
        "p18 gateoff body",
        Some("src/main.rs"),
        Some(12),
        None,
    )]);
    let client = FakeClient::no_delay(vec![], vec![json_response(&security_doc)], vec![], vec![]);
    let mut inp = inputs(&h.cfg);
    inp.budgets.deadline = Some(
        Instant::now()
            .checked_sub(Duration::from_secs(1))
            .unwrap_or_else(Instant::now),
    );
    let (result, capture) = run_engine(&client, &prep, &h.tools, &inp)
        .await
        .expect("expired deadline at entry publishes the honest partial");
    let review = result.review.expect("review present");
    assert!(
        review.findings.is_empty(),
        "no lane ran: nothing published but the partial"
    );
    assert!(
        client.requests.lock().expect("lock").is_empty(),
        "no lane launched past the shared deadline (base shape)"
    );
    assert!(
        !capture.gate_ran,
        "gate not entered on an expired-deadline run"
    );
    assert_eq!(
        capture.rubric_version, None,
        "P18 other direction: no stamp when the gate did not run"
    );
    assert_eq!(
        capture.rubric_version.is_some(),
        capture.gate_ran,
        "P18 biconditional: stamp absent iff gate did not run"
    );
}

#[test]
fn lane_skip_strata_are_pinned_wire_strings() {
    // T13/O-3: the capture stratum strings are wire
    // contract. `TokenCeiling` ships producer-less at this
    // base (L1 deferred; see lanes.rs LaneSkip doc) — the
    // pin guarantees the eventual producer needs no
    // capture-shape change.
    assert_eq!(LaneSkip::Deadline.as_str(), "skipped_deadline");
    assert_eq!(LaneSkip::TokenCeiling.as_str(), "skipped_token_ceiling");
}

#[tokio::test]
async fn run_engine_records_failed_and_skipped_lanes_in_lane_stops() {
    // One lane fails while the other two succeed cleanly.
    let root = tempdir("lanes-stops-partial-fail");
    let h = harness(&root, 30).await;
    let prep = prep_for(&h).await;
    let empty_doc = doc(vec![]);
    let client = FakeClient::no_delay(
        vec![json_response(&empty_doc)],
        vec![],
        vec![json_response(&empty_doc)],
        vec![],
    );
    inject_error(
        &client,
        "core/security",
        CaduceusError::LlmApi {
            status: 500,
            message: "synthetic lane failure".to_string(),
        },
    );
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg))
        .await
        .expect("partial lane failure publishes degraded review");
    let review = result.review.expect("review present");
    assert!(
        review.summary.contains("**Incomplete review:**"),
        "incomplete banner present: {}",
        review.summary
    );
    assert!(
        review
            .summary
            .contains("**Lane stops:** core/security failed"),
        "failed lane recorded in Lane stops: {}",
        review.summary
    );
    assert!(
        !review.summary.contains("**Lane stops:** none"),
        "must not claim no lane stops: {}",
        review.summary
    );
    assert_eq!(
        result
            .meta
            .coverage
            .as_ref()
            .and_then(|c| c.partial_reason.as_deref()),
        Some("lane unavailable"),
        "coverage partial_reason reports lane unavailable"
    );

    // Expired deadline skips all three lanes.
    let root2 = tempdir("lanes-stops-all-skipped");
    let h2 = harness(&root2, 30).await;
    let prep2 = prep_for(&h2).await;
    let client2 = FakeClient::no_delay(vec![], vec![], vec![], vec![]);
    let mut inp2 = inputs(&h2.cfg);
    inp2.budgets.deadline = Some(
        Instant::now()
            .checked_sub(Duration::from_secs(1))
            .unwrap_or_else(Instant::now),
    );
    let (result2, _capture2) = run_engine(&client2, &prep2, &h2.tools, &inp2)
        .await
        .expect("expired deadline publishes partial review");
    let review2 = result2.review.expect("review present");
    assert!(
        review2.summary.contains(
            "**Lane stops:** core/correctness skipped_deadline, core/security skipped_deadline, core/performance skipped_deadline"
        ),
        "all skipped lanes recorded in Lane stops: {}",
        review2.summary
    );
    assert!(
        !review2.summary.contains("**Lane stops:** none"),
        "must not claim no lane stops: {}",
        review2.summary
    );
}
