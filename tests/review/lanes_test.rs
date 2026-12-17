//! Phase 2.2 step-1 lane pins: recording fake with per-lane
//! queues and in-flight tracking, over a real mirror. Pins
//! the exhaustive category partition, off-lane drop accounting
//! and its precedence over the stage-2 tests cap, the per-lane
//! keep cap on both finder paths, the non-binding 3-of-3
//! semaphore peak (and the pool-reuse deadlock structural
//! twin), the step-1 expired-deadline degrade, and the
//! lane-focus prompt order. Every assert message is static
//! text by repo rule.

use caduceus::infra::config::Config;
use caduceus::infra::error::{CaduceusError, CaduceusResult};
use caduceus::llm::client::ChatClient;
use caduceus::llm::types::{ChatRequest, ChatResponse, Role, ToolCall};
use caduceus::repo::mirror::BareMirror;
use caduceus::review::engine::lanes::{lane_for, MAX_FINDINGS_PER_LANE};
use caduceus::review::engine::prep::{build_prep, PrepInputs};
use caduceus::review::engine::tools::RepoTools;
use caduceus::review::engine::{run_engine, EngineInputs};
use caduceus::review::{
    validate_review_result_v3, Category, RepositoryId, ReviewTarget, Severity, TokenUsage,
};
use caduceus::worktree::GitRunner;
#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::tempdir;
use fixtures::{FakeClient, FakeStep};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

fn run_command(cmd: &mut Command) {
    cmd.env_remove("GIT_CONFIG_GLOBAL")
        .env_remove("GIT_CONFIG_SYSTEM")
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_KEY_0")
        .env_remove("GIT_CONFIG_VALUE_0");
    let output = cmd.output().expect("spawn command");
    if !output.status.success() {
        panic!(
            "command {:?} failed: status={:?}\nstdout={}\nstderr={}",
            cmd,
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

fn commit_all(dir: &Path, message: &str) -> String {
    run_command(Command::new("git").current_dir(dir).args(["add", "-A"]));
    run_command(Command::new("git").current_dir(dir).args([
        "-c",
        "user.name=Test",
        "-c",
        "user.email=t@t",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-q",
        "-m",
        message,
    ]));
    let output = Command::new("git")
        .current_dir(dir)
        .args(["rev-parse", "HEAD"])
        .output()
        .expect("rev-parse");
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// Order-4 scripting port (rebase onto the #566 shared
/// fake): insert a transport-failure step into a lane
/// queue at a call index — that call errors instead of
/// consuming a scripted reply, and later calls pop the
/// replies the failed call spared, exactly as the
/// pre-migration recording fake behaved.
fn script_error(client: &FakeClient, lane: usize, at: usize, error: CaduceusError) {
    let queue = match lane {
        0 => &client.correctness,
        1 => &client.security,
        _ => &client.performance,
    };
    queue
        .lock()
        .expect("lock")
        .insert(at, FakeStep::Fail(error));
}

/// Lane index from the routed system prompt (the shared
/// fake's lane-focus routing, mirrored for the wrapper).
fn lane_index_of(request: &ChatRequest) -> usize {
    let system = request
        .messages
        .first()
        .and_then(|m| m.content.as_deref())
        .unwrap_or("");
    let focus = system
        .split("## Lane focus")
        .nth(1)
        .and_then(|rest| rest.split("\n\n## ").next())
        .unwrap_or("");
    if focus.contains("wrong behaviour, crashes") {
        0
    } else if focus.contains("injection, auth bypass") {
        1
    } else if focus.contains("unbounded work, resource leaks") {
        2
    } else {
        3
    }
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
        if lane_index_of(&request) == self.panic_lane {
            self.inner.requests.lock().expect("lock").push(request);
            return Box::pin(async move {
                panic!("scripted lane panic marker");
            });
        }
        self.inner.complete(request, cancel)
    }
}

/// Per-lane delay port (rebase onto the #566 shared fake):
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
        let delay = match lane_index_of(&request) {
            lane @ 0..=2 => self.delays[lane],
            _ => Duration::ZERO,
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
    }
}

fn verifier_confirmed() -> ChatResponse {
    json_response(
        r#"{"verdict":"confirmed","confidence":95,"rationale":"Confirmed by reread.","category_agrees":true}"#,
    )
}

fn usage_response(body: &str, total_tokens: u64) -> ChatResponse {
    let mut response = json_response(body);
    response.usage = Some(TokenUsage {
        prompt_tokens: Some(total_tokens),
        completion_tokens: Some(0),
        total_tokens: Some(total_tokens),
    });
    response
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
        }),
        model: "fake-model".to_string(),
        finish_reason: Some("tool_calls".to_string()),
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
    let work = root.join("work");
    std::fs::create_dir_all(work.join("src")).expect("mkdir src");
    run_command(
        Command::new("git")
            .current_dir(&work)
            .args(["init", "-q", "-b", "main"]),
    );
    std::fs::write(work.join("src/main.rs"), "fn main() {}\n").expect("write base");
    let base = commit_all(&work, "base");
    let mut head_content = String::from("fn main() {\n");
    for n in 2..=(head_lines + 1) {
        head_content.push_str(&format!("    println!(\"line-{n}\");\n"));
    }
    head_content.push_str("}\n");
    std::fs::write(work.join("src/main.rs"), head_content).expect("write head");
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
        started_at: None,
        finished_at: None,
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
    validate_review_result_v3(&result).expect("valid v3");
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
        review.summary.contains("- off_lane_category: 1"),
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
    validate_review_result_v3(&result).expect("valid v3");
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
        validate_review_result_v3(&result).expect("valid v3");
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
    validate_review_result_v3(&result).expect("valid v3");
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
async fn peak_scenario() -> (caduceus::review::ReviewResultV3, usize) {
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

/// Step-1 deadline pin (test-spec P7 scoped to this slice):
/// a deadline already expired at entry launches no lane —
/// zero finder sends — and the run degrades with the shipped
/// incomplete-review note instead of hanging or publishing a
/// fresh-budget pass. The WA-3 no-publish Err for the
/// all-skipped shape is a later slice (test-spec P13).
#[tokio::test]
async fn expired_deadline_at_entry_degrades_without_sends() {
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
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inp)
        .await
        .expect("expired deadline degrades instead of hanging");
    validate_review_result_v3(&result).expect("valid v3");
    let review = result.review.expect("review present");
    assert!(
        review.findings.is_empty(),
        "no lane launched past the shared deadline"
    );
    assert!(
        client.requests.lock().expect("lock").is_empty(),
        "zero finder sends past the shared deadline"
    );
    assert!(
        review.summary.contains("Incomplete review"),
        "expired-entry run carries the incomplete line"
    );
    assert!(
        result
            .meta
            .degraded_reason
            .as_deref()
            .is_some_and(|note| note.contains("wall-clock deadline reached")),
        "degraded note carries the shipped deadline wording"
    );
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
    inp.instruction = Some("OPERATOR_MARKER".to_string());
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
    assert_eq!(lane_requests.len(), 3, "one finder request per lane");
    for request in &lane_requests {
        let system = request
            .messages
            .first()
            .and_then(|m| m.content.as_deref())
            .expect("system message");
        let focus_pos = system.find("## Lane focus").expect("lane focus section");
        let operator_pos = system
            .find("OPERATOR_MARKER")
            .expect("operator instruction");
        let schema_pos = system
            .find("## Output schema (trusted)")
            .expect("schema section");
        assert!(
            focus_pos < operator_pos && operator_pos < schema_pos,
            "trusted order is pack, lane focus, operator, schema"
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
/// failed lane noted (interim note; wire `lane_failures`
/// population is a later slice and stays stub-empty here).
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
    validate_review_result_v3(&result).expect("valid v3");
    let rendered = format!("{result:?}");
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
    assert!(
        !rendered.contains("transport boom"),
        "failed lane error text absent from the document rendering"
    );
    assert!(
        result.meta.lane_failures.is_empty(),
        "wire lane_failures population is a later slice"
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
    validate_review_result_v3(&result).expect("valid v3");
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
        result.meta.usage_calls_total, 5,
        "three finder responses received plus two verifier responses"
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
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "panic isolation completes well under any deadline wait"
    );
    validate_review_result_v3(&result).expect("valid v3");
    assert!(
        result
            .meta
            .degraded_reason
            .as_deref()
            .is_some_and(|note| note.contains("core/security failed")),
        "panicking lane noted once as failed"
    );
    assert!(
        result.meta.lane_failures.is_empty(),
        "wire lane_failures population is a later slice"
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
    validate_review_result_v3(&result).expect("valid v3");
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

/// Order-4 second-pair zero-Ok boundary: every lane fails,
/// later lanes finishing first; the run errors with the
/// first lane's error verbatim and publishes nothing.
#[tokio::test]
async fn zero_ok_lanes_return_first_lane_error() {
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
    let err = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg))
        .await
        .expect_err("zero Ok lanes refuse publication");
    assert_eq!(
        err.to_string(),
        "zero-ok correctness down",
        "first lane error propagates verbatim"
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
    validate_review_result_v3(&result).expect("valid v3");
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
