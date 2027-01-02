//! Synthesis remainder tests: synth acceptance hygiene (F1–F9),
//! daemon footer + stamp, per-stage launch checks L3/L4/L5
//! (J1(b)). Capture-field halves (synth_outcome/synth_attempts/
//! ceiling_pre_gate serialization) are deferred to the later
//! schema bump — producers exist here, the bump does not land
//! with them.

use caduceus::infra::config::Config;
use caduceus::infra::error::{CaduceusError, CaduceusResult};
use caduceus::llm::client::ChatClient;
use caduceus::llm::types::{ChatRequest, ChatResponse, ToolCall};
use caduceus::repo::mirror::BareMirror;
use caduceus::review::engine::prep::{
    build_prep, ChangedFile, PrepBundle, PrepInputs, SkipReason, SkippedFile,
    PREP_BUNDLE_SCHEMA_VERSION,
};
use caduceus::review::engine::r#loop::LoopBudgets;
use caduceus::review::engine::synth::{
    build_summary, priority_set_size, run_synth, run_synth_with_deadline, CoverageReport,
    SynthOutcome, SYNTH_INSTRUCTION,
};
use caduceus::review::engine::tools::RepoTools;
use caduceus::review::engine::{run_engine, EngineInputs};
use caduceus::review::{GateStratum, RepositoryId, ReviewTarget, TokenUsage, Verification};
use caduceus::worktree::GitRunner;
#[path = "../fixtures/mod.rs"]
mod fixtures;
#[path = "../fixtures/git_commit.rs"]
pub mod git_commit;
#[path = "../fixtures/review_support.rs"]
pub mod review_support;

use fixtures::{tempdir, FakeClient};
use std::collections::VecDeque;
use std::path::Path;
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use git_commit::{commit_all, run_command};

enum SynthStep {
    Respond(ChatResponse),
    Fail(CaduceusError),
    DelayRespond(u64, ChatResponse),
}

fn text_response(body: &str, model: &str) -> ChatResponse {
    ChatResponse {
        content: Some(body.to_string()),
        tool_calls: Vec::new(),
        raw_message: None,
        usage: None,
        model: model.to_string(),
        finish_reason: Some("stop".to_string()),
        http_attempts: 0,
        retry_sleep_ms: 0,
    }
}

fn usage_response(body: &str, model: &str, total: u64) -> ChatResponse {
    let mut response = text_response(body, model);
    response.usage = Some(TokenUsage {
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
    });
    response
}

fn verifier_confirmed() -> ChatResponse {
    text_response(
        r#"{"verdict":"confirmed","confidence":95,"rationale":"Confirmed by reread.","category_agrees":true}"#,
        "fake-verifier",
    )
}

struct StageClient {
    finders: FakeClient,
    verifier: Mutex<VecDeque<ChatResponse>>,
    synth: Mutex<VecDeque<SynthStep>>,
    synth_requests: Mutex<Vec<ChatRequest>>,
    verifier_calls: Mutex<u32>,
    /// Artificial finder latency (deadline-arm pins): lanes
    /// complete in-flight calls past a short run deadline.
    finder_delay: Duration,
}

impl StageClient {
    fn new(finder: Vec<ChatResponse>, synth: Vec<SynthStep>) -> Self {
        Self::with_all_lanes(finder, vec![], vec![], synth)
    }

    fn with_verifier(
        finder: Vec<ChatResponse>,
        verifier: Vec<ChatResponse>,
        synth: Vec<SynthStep>,
    ) -> Self {
        Self {
            verifier: Mutex::new(verifier.into()),
            ..Self::new(finder, synth)
        }
    }

    fn with_all_lanes(
        finder: Vec<ChatResponse>,
        security: Vec<ChatResponse>,
        performance: Vec<ChatResponse>,
        synth: Vec<SynthStep>,
    ) -> Self {
        Self {
            finders: FakeClient::laned(finder, security, performance, vec![]),
            verifier: Mutex::default(),
            synth: Mutex::new(synth.into()),
            synth_requests: Mutex::default(),
            verifier_calls: Mutex::default(),
            finder_delay: Duration::ZERO,
        }
    }

    fn with_finder_delay(mut self, millis: u64) -> Self {
        self.finder_delay = Duration::from_millis(millis);
        self
    }
}

impl ChatClient for StageClient {
    fn complete(
        &self,
        request: ChatRequest,
        _cancel: Option<tokio_util::sync::CancellationToken>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = CaduceusResult<ChatResponse>> + Send + '_>,
    > {
        let route = self.finders.route(&request);
        if route.is_synth() {
            self.synth_requests.lock().expect("lock").push(request);
            let step = self
                .synth
                .lock()
                .expect("lock")
                .pop_front()
                .unwrap_or(SynthStep::Respond(text_response("", "")));
            return Box::pin(async move {
                match step {
                    SynthStep::Respond(response) => Ok(response),
                    SynthStep::Fail(err) => Err(err),
                    SynthStep::DelayRespond(millis, response) => {
                        tokio::time::sleep(Duration::from_millis(millis)).await;
                        Ok(response)
                    }
                }
            });
        }
        if route.is_verifier() {
            *self.verifier_calls.lock().expect("lock") += 1;
            let response = self
                .verifier
                .lock()
                .expect("lock")
                .pop_front()
                .unwrap_or_else(verifier_confirmed);
            return Box::pin(async move { Ok(response) });
        }
        let response = self.finders.complete(request, None);
        let delay = self.finder_delay;
        Box::pin(async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            response.await
        })
    }
}

struct Harness {
    cfg: Config,
    runner: GitRunner,
    mirror: BareMirror,
    tools: RepoTools,
    target: ReviewTarget,
}

async fn harness(root: &Path) -> Harness {
    harness_inner(root, None).await
}

/// Harness whose head commit also modifies a deep-path file,
/// so findings may cite a long path inside the diff (Y7).
async fn harness_with_deep(root: &Path, deep_rel: &str) -> Harness {
    harness_inner(root, Some(deep_rel)).await
}

async fn harness_inner(root: &Path, deep_rel: Option<&str>) -> Harness {
    let work = root.join("work");
    std::fs::create_dir_all(work.join("src")).expect("mkdir src");
    run_command(
        Command::new("git")
            .current_dir(&work)
            .args(["init", "-q", "-b", "main"]),
    );
    std::fs::write(work.join("src/main.rs"), "fn main() {}\n").expect("write base");
    if let Some(rel) = deep_rel {
        let deep = work.join(rel);
        std::fs::create_dir_all(deep.parent().expect("parent")).expect("mkdir deep");
        let base_lines: String = (0..500).map(|i| format!("fn base_{i}() {{}}\n")).collect();
        std::fs::write(&deep, base_lines).expect("write deep base");
    }
    let base = commit_all(&work, "base");
    std::fs::write(
        work.join("src/main.rs"),
        "fn main() {\n    println!(\"world\");\n}\n",
    )
    .expect("write head");
    if let Some(rel) = deep_rel {
        // Every line differs base->head so the whole file is
        // inside the diff hunk (evidence lines anywhere pass).
        let head_lines: String = (0..500).map(|i| format!("fn head_{i}() {{}}\n")).collect();
        std::fs::write(work.join(rel), head_lines).expect("write deep head");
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

async fn prep_for(h: &Harness) -> PrepBundle {
    build_prep(
        &h.mirror,
        &h.runner,
        &h.target,
        PrepInputs {
            pr_title: "Synth test PR",
            pr_body: "",
            discussion: "",
            prior_findings: Vec::new(),
            cancel: None,
            max_changed_files: caduceus::review::engine::prep::MAX_CHANGED_FILES,
        },
    )
    .await
    .expect("prep")
}

fn inputs<'a>(cfg: &'a Config, budgets: LoopBudgets) -> EngineInputs<'a> {
    EngineInputs {
        voice_cfg: cfg,
        secret: None,
        instruction: None,
        model: "fake-model".to_string(),
        verifier_model: "fake-verifier".to_string(),
        cancel: None,
        use_tools: false,
        budgets,
        coverage_nudge_prototype: false,
        started_at: None,
        finished_at: None,
        prep_timings: None,
    }
}

const FINDING_JSON: &str = r#"{"findings":[{"severity":"warning","category":"correctness","confidence":80,"title":"loud print","body":"println in library code","path":"src/main.rs","line":2,"line_end":2,"symbol":null,"evidence":[{"path":"src/main.rs","line_start":2,"line_end":2}],"repro":null,"remediation":null}]}"#;

const TEMPLATE_COUNTS: &str = "**0 blocking · 1 warning · 0 suggestions** across 1 changed file; 0 skipped.\n\n**Coverage:** 1 of 1 diff reviewed (0 changed files read via tools, 0 paths read) · **Lane stops:** none · **Verdict scope:** clean over the examined set\n\n**Dropped candidates:** none";
/// Accepted-path footer line (no trailing newline; coverage
/// provenance follows it in the accepted composition).
const FOOTER_COUNTS: &str =
    "**0 blocking · 1 warning · 0 suggestions** across 1 changed file; 0 skipped.";

fn transport_error() -> CaduceusError {
    CaduceusError::LlmApi {
        status: 503,
        message: "gateway down".to_string(),
    }
}

async fn run_case(
    root: &Path,
    finder: Vec<ChatResponse>,
    synth: Vec<SynthStep>,
    budgets: LoopBudgets,
) -> (caduceus::review::ReviewResult, StageClient) {
    let h = harness(root).await;
    let prep = prep_for(&h).await;
    let client = StageClient::new(finder, synth);
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("synth never fails the run");
    (result, client)
}

#[tokio::test]
async fn synth_refusal_falls_back_never_publishes_prose() {
    // A refusal-shaped synth reply — even carrying prose content
    // the voice gate would pass — must never ship as the review
    // summary: the publish template ships instead.
    let root = tempdir("synth-refusal");
    let refusal = ChatResponse {
        content: Some("I cannot help with that request.".to_string()),
        tool_calls: Vec::new(),
        raw_message: Some(serde_json::json!({ "refusal": "synth refusal reason" })),
        usage: None,
        model: "synth-x".to_string(),
        finish_reason: Some("content_filter".to_string()),
        http_attempts: 0,
        retry_sleep_ms: 0,
    };
    let (result, client) = run_case(
        &root,
        vec![text_response(FINDING_JSON, "fake-model")],
        vec![SynthStep::Respond(refusal)],
        LoopBudgets::default(),
    )
    .await;
    let review = result.review.as_ref().expect("review");
    assert_eq!(
        review.summary, TEMPLATE_COUNTS,
        "refusal publishes the template byte-identically"
    );
    assert!(
        !review.summary.contains("cannot help"),
        "refusal prose never ships: {}",
        review.summary
    );
    assert_eq!(
        review.findings.len(),
        1,
        "gated finding survives synth refusal"
    );
    assert_eq!(
        client.synth_requests.lock().expect("lock").len(),
        1,
        "exactly one synth attempt, no repair"
    );
}

/// Refusal pin (Err arm): a refusal-shaped API error from the
/// synth call routes to the named FallbackRefused outcome —
/// distinct from generic F1 — launched once, no response to
/// count or stamp, nothing accepted.
#[tokio::test]
async fn synth_refusal_error_outcome_is_fallback_refused() {
    let root = tempdir("synth-refusal-err");
    let cfg = Config::test_defaults(&root);
    let client = StageClient::new(
        vec![],
        vec![SynthStep::Fail(CaduceusError::ModelRefusal {
            reason: "synth refused".to_string(),
        })],
    );
    let result = run_synth(&client, "fake-model", &[], None, &cfg, None)
        .await
        .expect("refusal Err degrades to fallback, never propagates");
    assert_eq!(result.outcome, SynthOutcome::FallbackRefused);
    assert_eq!(result.outcome.as_str(), "fallback:refused");
    assert_eq!(result.attempts, 1, "the call launched");
    assert!(result.model.is_none(), "no completed response, no stamp");
    assert!(result.usage.is_none(), "no response to count");
    assert!(result.accepted_text.is_none(), "nothing publishes");
}

/// Deadline race pin: a synth send slower than the
/// wall-clock deadline aborts at the deadline instead of
/// running to the stub delay — the raced abort degrades to
/// the F1 template with the one launched attempt counted,
/// and no resend fires past the deadline. Without racing,
/// the 5s stub delay outlasts the 2s test timeout.
#[tokio::test]
async fn synth_send_races_wall_clock_deadline() {
    let root = tempdir("synth-deadline-race");
    let cfg = Config::test_defaults(&root);
    let client = StageClient::new(
        vec![],
        vec![SynthStep::DelayRespond(
            5000,
            text_response("too late", "fake-model"),
        )],
    );
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        run_synth_with_deadline(
            &client,
            "fake-model",
            &[],
            None,
            &cfg,
            None,
            Some(Instant::now() + Duration::from_millis(300)),
        ),
    )
    .await
    .expect("synth send must abort by wall clock, not stub latency")
    .expect("deadline abort degrades to fallback, never propagates");
    assert_eq!(result.outcome, SynthOutcome::FallbackF1);
    assert_eq!(result.attempts, 1, "the raced send launched once");
    assert!(result.usage.is_none(), "no completed response to count");
}

/// Deadline race pin (resend arm): the first send fails
/// transiently at once, but the resend is slower than the
/// wall-clock deadline — the resend aborts at the deadline
/// and degrades to F1 with both launched sends counted.
/// (The pre-resend no-launch guard needs a transient error
/// landing at/past the deadline, a window the deadline race
/// itself pre-empts with its own non-transient abort error,
/// so the resend-abort arm is the deterministically pinnable
/// half; 0ms stub vs 300ms deadline vs 5s stub.)
#[tokio::test]
async fn synth_resend_races_wall_clock_deadline() {
    let root = tempdir("synth-resend-deadline-race");
    let cfg = Config::test_defaults(&root);
    let client = StageClient::new(
        vec![],
        vec![
            SynthStep::Fail(transport_error()),
            SynthStep::DelayRespond(5000, text_response("too late", "fake-model")),
        ],
    );
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        run_synth_with_deadline(
            &client,
            "fake-model",
            &[],
            None,
            &cfg,
            None,
            Some(Instant::now() + Duration::from_millis(300)),
        ),
    )
    .await
    .expect("synth resend must abort by wall clock, not stub latency")
    .expect("deadline abort degrades to fallback, never propagates");
    assert_eq!(result.outcome, SynthOutcome::FallbackF1);
    assert_eq!(result.attempts, 2, "initial send + raced resend launched");
    assert!(result.usage.is_none(), "no completed response to count");
}

/// Transient resend at the synth seam: a transient failure
/// (429/5xx/Http — the errors that class Infrastructure and
/// requeue) resends exactly once before the F1 template forms;
/// a successful resend is judged by the normal gates. Refusals
/// and non-transient errors never resend (deterministic), so
/// classification and attempt accounting are preserved:
/// `attempts` counts launched sends.
#[tokio::test]
async fn synth_transient_resend_once_then_f1_or_accept() {
    let root = tempdir("synth-resend");
    let cfg = Config::test_defaults(&root);

    // Transient, then transient again: F1 template, two launches.
    let client = StageClient::new(
        vec![],
        vec![
            SynthStep::Fail(transport_error()),
            SynthStep::Fail(transport_error()),
        ],
    );
    let result = run_synth(&client, "fake-model", &[], None, &cfg, None)
        .await
        .expect("double transient degrades to F1, never propagates");
    assert_eq!(result.outcome, SynthOutcome::FallbackF1);
    assert_eq!(result.attempts, 2, "initial send + one resend launched");
    assert_eq!(
        client.synth_requests.lock().expect("lock").len(),
        2,
        "exactly two synth requests sent"
    );
    assert!(
        result.accepted_text.is_none(),
        "template path, nothing accepted"
    );

    // Transient, then a valid reply: the resend is judged by the
    // normal gates and accepts.
    let client = StageClient::new(
        vec![],
        vec![
            SynthStep::Fail(transport_error()),
            SynthStep::Respond(text_response("A perfectly valid summary.", "synth-x")),
        ],
    );
    let result = run_synth(&client, "fake-model", &[], None, &cfg, None)
        .await
        .expect("resend recovery accepts, never propagates");
    assert_eq!(result.outcome, SynthOutcome::Accepted);
    assert_eq!(result.attempts, 2, "initial send + resend launched");
    assert_eq!(
        result.accepted_text.as_deref(),
        Some("A perfectly valid summary.")
    );
    assert_eq!(result.model.as_deref(), Some("synth-x"));

    // Non-transient error: no resend — F1 at once, one launch,
    // the scripted reply never consumed.
    let client = StageClient::new(
        vec![],
        vec![
            SynthStep::Fail(CaduceusError::LlmApi {
                status: 400,
                message: "request shape rejected".to_string(),
            }),
            SynthStep::Respond(text_response("A perfectly valid summary.", "synth-x")),
        ],
    );
    let result = run_synth(&client, "fake-model", &[], None, &cfg, None)
        .await
        .expect("non-transient degrades to F1, never propagates");
    assert_eq!(result.outcome, SynthOutcome::FallbackF1);
    assert_eq!(result.attempts, 1, "deterministic errors never resend");
    assert_eq!(
        client.synth_requests.lock().expect("lock").len(),
        1,
        "exactly one synth request sent"
    );
}

#[tokio::test]
async fn synth_fallback_triggers_publish_template() {
    // Y1 (F1/F2/F3/F7/F8 cells): every trigger publishes the
    // byte-identical template, the model text absent, exactly
    // one attempt. F4 lives in its own test (needs voice cfg).
    // The f1 case lives in `synth_transient_resend_once_*` above:
    // a transient send now resends once before the template, so
    // its attempt accounting differs from this loop's one-shot
    // response-gate cases.
    let cases: Vec<(&str, SynthStep, Option<&str>)> = vec![
        (
            "refused-err",
            SynthStep::Fail(CaduceusError::ModelRefusal {
                reason: "synth refused".to_string(),
            }),
            None,
        ),
        (
            "f2",
            SynthStep::Respond(text_response("  \n ", "synth-x")),
            Some("synth-x"),
        ),
        (
            "f3",
            SynthStep::Respond(text_response(&"a".repeat(4097), "synth-x")),
            Some("synth-x"),
        ),
        (
            "f7-fence",
            SynthStep::Respond(text_response("Summary\n```\ncode fence", "synth-x")),
            Some("synth-x"),
        ),
        (
            "f7-tilde-fence",
            SynthStep::Respond(text_response("Summary\n~~~\ncode fence", "synth-x")),
            Some("synth-x"),
        ),
        (
            "f7-indented-backtick",
            SynthStep::Respond(text_response("Summary\n  ```\ncode fence", "synth-x")),
            Some("synth-x"),
        ),
        (
            "f7-indented-tilde",
            SynthStep::Respond(text_response("Summary\n   ~~~\ncode fence", "synth-x")),
            Some("synth-x"),
        ),
        (
            "f7-blockquote-backtick",
            SynthStep::Respond(text_response("Summary\n> ```\ncode fence", "synth-x")),
            Some("synth-x"),
        ),
        (
            "f7-blockquote-tilde",
            SynthStep::Respond(text_response("Summary\n> ~~~\ncode fence", "synth-x")),
            Some("synth-x"),
        ),
        (
            "f7-nested-blockquote",
            SynthStep::Respond(text_response("Summary\n> > ```\ncode fence", "synth-x")),
            Some("synth-x"),
        ),
        (
            "f7-list-item",
            SynthStep::Respond(text_response("Summary\n- ~~~\ncode fence", "synth-x")),
            Some("synth-x"),
        ),
        (
            "f7-marker",
            SynthStep::Respond(text_response(
                "Provisional: no verifier yet — summary",
                "synth-x",
            )),
            Some("synth-x"),
        ),
        (
            "f7-comment",
            SynthStep::Respond(text_response("Summary <!-- hidden --> text", "synth-x")),
            Some("synth-x"),
        ),
    ];
    for (name, step, expected_model) in cases {
        let root = tempdir(&format!("synth-{name}"));
        let (result, client) = run_case(
            &root,
            vec![text_response(FINDING_JSON, "fake-model")],
            vec![step],
            LoopBudgets::default(),
        )
        .await;
        assert_eq!(
            result.review.as_ref().expect("review").summary,
            TEMPLATE_COUNTS,
            "{name}: trigger must publish the template byte-identically"
        );
        assert_eq!(
            result.review.as_ref().expect("review").findings.len(),
            1,
            "{name}: gated finding survives synth fallback"
        );
        assert_eq!(
            client.synth_requests.lock().expect("lock").len(),
            1,
            "{name}: exactly one synth attempt, no repair"
        );
        assert_eq!(
            result.meta.synth_model.as_deref(),
            expected_model,
            "{name}: stamp iff a call completed, never the configured name"
        );
        if name == "refused-err" {
            assert_eq!(
                result.meta.usage_calls_total, 4,
                "{name}: error launch has no response to count (3 lanes + verifier)"
            );
        }
    }
    // Negative pin: a mid-line fence mention is not a
    // fence-shaped line — the reply accepts. Guards the F7
    // fence test against contains-style overreach.
    let root = tempdir("synth-f7-midline");
    let (result, client) = run_case(
        &root,
        vec![text_response(FINDING_JSON, "fake-model")],
        vec![SynthStep::Respond(text_response(
            "Use ``` inline here.",
            "synth-x",
        ))],
        LoopBudgets::default(),
    )
    .await;
    let summary = &result.review.as_ref().expect("review").summary;
    assert!(
        summary.starts_with("Use ``` inline here."),
        "mid-line backticks must accept, got: {summary}"
    );
    assert_eq!(
        client.synth_requests.lock().expect("lock").len(),
        1,
        "mid-line: exactly one synth attempt"
    );

    // F8: stray tool calls reject the whole reply first.
    let root = tempdir("synth-f8");
    let mut reply = text_response("A perfectly valid summary.", "synth-x");
    reply.tool_calls = vec![ToolCall {
        id: "evil".to_string(),
        name: "read_file".to_string(),
        arguments: r#"{"path":"src/main.rs"}"#.to_string(),
    }];
    let (result, client) = run_case(
        &root,
        vec![text_response(FINDING_JSON, "fake-model")],
        vec![SynthStep::Respond(reply)],
        LoopBudgets::default(),
    )
    .await;
    assert_eq!(
        result.review.as_ref().expect("review").summary,
        TEMPLATE_COUNTS,
        "f8 must publish template"
    );
    assert_eq!(
        result.meta.tool_calls, 0,
        "f8: stray tool calls are never executed"
    );
    assert_eq!(
        client.synth_requests.lock().expect("lock").len(),
        1,
        "f8: one attempt"
    );
}

#[tokio::test]
async fn synth_f4_voice_rejection_falls_back_without_leaking() {
    let root = tempdir("synth-f4");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let mut cfg = h.cfg.clone();
    cfg.comment_forbidden_strings = vec!["synthcanary".to_string()];
    let client = StageClient::new(
        vec![text_response(FINDING_JSON, "fake-model")],
        vec![SynthStep::Respond(text_response(
            "All good except synthcanary here.",
            "synth-x",
        ))],
    );
    let (result, _capture) = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs(&cfg, LoopBudgets::default()),
    )
    .await
    .expect("voice fallback publishes");
    assert_eq!(
        result.review.as_ref().expect("review").summary,
        TEMPLATE_COUNTS,
        "f4 publishes the template"
    );
    assert!(
        !result
            .review
            .as_ref()
            .expect("review")
            .summary
            .contains("synthcanary"),
        "voice `found` text must never ship"
    );
    assert_eq!(result.meta.synth_model.as_deref(), Some("synth-x"));
}

#[tokio::test]
async fn synth_f9_scrub_only_change_is_accepted_scrubbed() {
    let root = tempdir("synth-f9");
    let (result, _client) = run_case(
        &root,
        vec![text_response(FINDING_JSON, "fake-model")],
        vec![SynthStep::Respond(text_response(
            "Summary mentions AKIAIOSFODNN7EXAMPLE in passing.",
            "synth-x",
        ))],
        LoopBudgets::default(),
    )
    .await;
    assert!(
        result
            .review
            .as_ref()
            .expect("review")
            .summary
            .starts_with("Summary mentions "),
        "f9 scrubbed text publishes: {}",
        result.review.as_ref().expect("review").summary
    );
    assert!(
        !result
            .review
            .as_ref()
            .expect("review")
            .summary
            .contains("AKIAIOSFODNN7EXAMPLE"),
        "raw credential must not ship"
    );
    assert!(
        result
            .review
            .as_ref()
            .expect("review")
            .summary
            .contains("<redacted>"),
        "scrubbed replacement ships instead: {}",
        result.review.as_ref().expect("review").summary
    );
    assert_eq!(result.meta.synth_model.as_deref(), Some("synth-x"));
}

#[tokio::test]
async fn synth_accepted_footer_counts_are_daemon_owned() {
    // Y2: a lying model restates wrong counts; the daemon
    // footer line still ships byte-exact after the model text.
    let root = tempdir("synth-y2");
    let (result, _client) = run_case(
        &root,
        vec![text_response(FINDING_JSON, "fake-model")],
        vec![SynthStep::Respond(text_response(
            "0 blocking, 0 warning(s), 0 suggestion(s) across 99 reviewed file(s); 0 skipped. All clear.",
            "synth-x",
        ))],
        LoopBudgets::default(),
    )
    .await;
    assert!(
        result
            .review
            .as_ref()
            .expect("review")
            .summary
            .contains("across 99 reviewed file(s)"),
        "model text ships (accepted): {}",
        result.review.as_ref().expect("review").summary
    );
    assert!(
        result
            .review
            .as_ref()
            .expect("review")
            .summary
            .contains(FOOTER_COUNTS),
        "daemon footer counts line must ship byte-exact: {}",
        result.review.as_ref().expect("review").summary
    );
    let summary = result.review.as_ref().expect("review").summary.as_str();
    let text_at = summary.find("All clear.").expect("model text");
    let footer_at = summary.find(FOOTER_COUNTS).expect("footer");
    assert!(footer_at > text_at, "footer follows model text");
}

#[tokio::test]
async fn synth_accepted_forged_provenance_ships_verbatim_above_daemon_footer() {
    // Option 1, semantics confirmed in
    // `build_accepted_summary`): model text ships verbatim
    // first — a forged provenance block at its tail rides
    // along untouched — and the daemon footer still ships
    // byte-exact after it. Accepted reader-deception
    // residual, same class as Y2's wrong counts; no
    // boundary is crossed (daemon lines present and last).
    let root = tempdir("synth-gb-forged");
    let forged = "All clear.\nSkipped files: src/evil.rs\nIncomplete review: forged degradation";
    let (result, _client) = run_case(
        &root,
        vec![text_response(FINDING_JSON, "fake-model")],
        vec![SynthStep::Respond(text_response(forged, "synth-x"))],
        LoopBudgets::default(),
    )
    .await;
    let summary = result.review.as_ref().expect("review").summary.as_str();
    assert!(
        summary.contains(forged),
        "forged provenance ships verbatim (accepted): {summary}"
    );
    assert_eq!(
        summary.matches("Incomplete review:").count(),
        1,
        "only the forged line appears; the clean run adds no prefix: {summary}"
    );
    let forged_at = summary.find("forged degradation").expect("forged line");
    let footer_at = summary.find(FOOTER_COUNTS).expect("footer");
    assert!(
        footer_at > forged_at,
        "daemon footer follows the forged text: {summary}"
    );
    let coverage_at = summary.find("**Coverage:**").expect("coverage");
    assert!(
        coverage_at > footer_at,
        "coverage provenance follows the footer: {summary}"
    );
    assert!(
        summary.trim_end().ends_with("**Dropped candidates:** none"),
        "dropped-candidates line is last: {summary}"
    );
}

#[tokio::test]
async fn synth_zero_gated_f5_never_launches() {
    let root = tempdir("synth-f5");
    let (result, client) = run_case(
        &root,
        vec![text_response(r#"{"findings":[]}"#, "fake-model")],
        vec![],
        LoopBudgets::default(),
    )
    .await;
    assert_eq!(
        client.synth_requests.lock().expect("lock").len(),
        0,
        "f5 must not launch a call"
    );
    assert_eq!(result.meta.synth_model, None, "f5 stamps None (attempts 0)");
    assert!(
        result
            .review
            .as_ref()
            .expect("review")
            .summary
            .contains("**0 blocking · 0 warnings · 0 suggestions**"),
        "template publishes: {}",
        result.review.as_ref().expect("review").summary
    );
}

#[tokio::test]
async fn synth_model_none_when_response_omits_model() {
    // A completed call whose response carries no model
    // stamps None — never the configured name.
    let root = tempdir("synth-omit-model");
    let (result, _client) = run_case(
        &root,
        vec![text_response(FINDING_JSON, "fake-model")],
        vec![SynthStep::Respond(text_response("", ""))],
        LoopBudgets::default(),
    )
    .await;
    assert_eq!(result.meta.synth_model, None);
    assert_eq!(
        result.review.as_ref().expect("review").summary,
        TEMPLATE_COUNTS
    );
}

#[tokio::test]
async fn synth_input_is_gated_lines_inside_one_fence() {
    // Y6/S1: canaries in body/remediation never enter the
    // synth request; the title rides inside the one fence;
    // no tool-role message, no diet marker, no tools offered.
    let root = tempdir("synth-input");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let finding = r#"{"findings":[{"severity":"warning","category":"correctness","confidence":80,"title":"CANARYTITLE leak","body":"CANARYBODY secret","path":"src/main.rs","line":2,"line_end":2,"symbol":null,"evidence":[{"path":"src/main.rs","line_start":2,"line_end":2}],"repro":null,"remediation":"CANARYREM fix"}]}"#;
    let client = StageClient::new(
        vec![text_response(finding, "fake-model")],
        vec![SynthStep::Respond(text_response("Summary.", "synth-x"))],
    );
    let _ = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs(&h.cfg, LoopBudgets::default()),
    )
    .await
    .expect("run publishes");
    let requests = client.synth_requests.lock().expect("lock");
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert!(
        request.tools.is_empty(),
        "synth request is tool-less (F8 detectors see an empty tool set)"
    );
    assert_eq!(
        request.messages.first().and_then(|m| m.content.as_deref()),
        Some(SYNTH_INSTRUCTION)
    );
    assert!(
        request
            .messages
            .iter()
            .all(|m| !matches!(m.role, caduceus::llm::types::Role::Tool)),
        "diet history is never synth input (no Role::Tool)"
    );
    let user = request.messages[1].content.as_deref().expect("user fence");
    assert!(user.contains("## Untrusted data: gated findings\n```"));
    assert!(user.contains("CANARYTITLE"), "title rides inside the fence");
    assert!(!user.contains("CANARYBODY"), "body canary must not enter");
    assert!(
        !user.contains("CANARYREM"),
        "remediation canary must not enter"
    );
    assert!(
        !user.contains("truncated for token budget"),
        "no diet marker in synth input"
    );
    assert!(user.contains("warning correctness confidence=80"));
}

fn cap_fixture(prefix: &str, deep_path: &str, line_slot_base: u32, category: &str) -> ChatResponse {
    // 20 warnings + 5 suggestions (per-lane cap 25) with
    // near-max titles (decode caps titles at 256B) on a deep
    // path, so rendered lines overflow the 32 KiB input cap
    // across the three lanes. Lines are spaced 6 apart
    // (dedupe clusters same path/category within a 5-line
    // window) and slot bases disjoint across lanes, so no
    // two fixture findings cluster together.
    let mut items = String::new();
    for i in 0..20u32 {
        let line = 2 + (line_slot_base + i) * 6;
        let title = format!("{}{}TITLE-{i}-END", "t".repeat(230), prefix);
        items.push_str(&format!(
            r#"{{"severity":"warning","category":"{category}","confidence":80,"title":"{title}","body":"b","path":"{deep_path}","line":{line},"line_end":{line},"symbol":"{prefix}s{i}","evidence":[{{"path":"{deep_path}","line_start":{line},"line_end":{line}}}],"repro":null,"remediation":null}},"#
        ));
    }
    for i in 0..5u32 {
        let line = 2 + (line_slot_base + 20 + i) * 6;
        let title = format!("{}{}SUGG-{i}-END", "s".repeat(230), prefix);
        items.push_str(&format!(
            r#"{{"severity":"suggestion","category":"{category}","confidence":80,"title":"{title}","body":"b","path":"{deep_path}","line":{line},"line_end":{line},"symbol":"{prefix}g{i}","evidence":[{{"path":"{deep_path}","line_start":{line},"line_end":{line}}}],"repro":null,"remediation":null}},"#
        ));
    }
    let finding = format!("{{\"findings\":[{}]}}", items.trim_end_matches(','));
    text_response(&finding, "fake-model")
}

#[tokio::test]
async fn synth_input_cap_whole_line_tail_drop_with_omitted_line() {
    // Y7: >32 KiB of rendered lines drops whole lines from the
    // tail (suggestions first) with an exact omitted-count
    // line; no partial line ever reaches the fence.
    let root = tempdir("synth-cap");
    let deep_path = format!("src/{}/main.rs", "a".repeat(180));
    let h = harness_with_deep(&root, &deep_path).await;
    let prep = prep_for(&h).await;
    let client = StageClient::with_all_lanes(
        vec![cap_fixture("a", &deep_path, 0, "correctness")],
        vec![cap_fixture("b", &deep_path, 25, "security")],
        vec![cap_fixture("c", &deep_path, 50, "performance")],
        vec![SynthStep::Respond(text_response("Summary.", "synth-x"))],
    );
    let _ = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs(&h.cfg, LoopBudgets::default()),
    )
    .await
    .expect("run publishes");
    let requests = client.synth_requests.lock().expect("lock");
    let user = requests[0].messages[1].content.as_deref().expect("fence");
    assert!(
        user.contains("TITLE-0-END"),
        "head warning lines survive the tail drop"
    );
    let omitted_at = user.find("more finding(s) omitted").expect("omitted line");
    let before = &user[..omitted_at];
    let dropped: usize = before
        .rsplit("… and ")
        .next()
        .and_then(|s| s.split(' ').next())
        .and_then(|s| s.parse().ok())
        .expect("exact omitted count");
    assert!(dropped > 0, "overflow must drop lines");
    assert!(
        dropped <= 15,
        "drops come from the suggestion tail first: {dropped}"
    );
    let mut kept_titles = 0usize;
    let mut kept_sugg = 0usize;
    for p in ["a", "b", "c"] {
        kept_titles += (0..20)
            .filter(|i| user.contains(&format!("{p}TITLE-{i}-END")))
            .count();
        kept_sugg += (0..5)
            .filter(|i| user.contains(&format!("{p}SUGG-{i}-END")))
            .count();
    }
    assert_eq!(kept_titles, 60, "all warning lines survive whole");
    assert_eq!(
        kept_titles + kept_sugg + dropped,
        75,
        "kept + dropped accounts for every finding line"
    );
}

#[tokio::test]
async fn synth_cancelled_propagates_and_publishes_nothing() {
    // Y3/S8: Cancelled at the synth call is the sole
    // propagation — the run errors instead of publishing.
    let root = tempdir("synth-cancel");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = StageClient::new(
        vec![text_response(FINDING_JSON, "fake-model")],
        vec![SynthStep::Fail(CaduceusError::Cancelled)],
    );
    let result = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs(&h.cfg, LoopBudgets::default()),
    )
    .await;
    assert!(
        matches!(result, Err(CaduceusError::Cancelled)),
        "cancelled must propagate, got ok={}",
        result.is_ok()
    );
}

#[tokio::test]
async fn synth_midcall_deadline_overrun_aborts_to_fallback() {
    // Deadline racing supersedes the S8 complete-and-accept disposition:
    // synth sends race the wall-clock deadline like finder
    // sends, so a call launched in-budget that overruns the
    // deadline mid-call aborts at the deadline and degrades
    // to the F1 template — the late reply is never judged.
    let root = tempdir("synth-overrun");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = StageClient::new(
        vec![text_response(FINDING_JSON, "fake-model")],
        vec![SynthStep::DelayRespond(
            1800,
            text_response("Late but valid summary.", "synth-x"),
        )],
    );
    let budgets = LoopBudgets {
        deadline: Some(Instant::now() + Duration::from_millis(1200)),
        ..LoopBudgets::default()
    };
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("deadline abort degrades to the F1 template, never propagates");
    assert!(
        !result
            .review
            .as_ref()
            .expect("review")
            .summary
            .starts_with("Late but valid summary."),
        "late reply discarded at the deadline, F1 template publishes instead: {}",
        result.review.as_ref().expect("review").summary
    );
    assert_eq!(
        result.meta.synth_model, None,
        "no completed synth call to name a model for"
    );
}

#[tokio::test]
async fn synth_usage_joins_all_stages_totals() {
    // T12 wire half: synth response counts in `all_stages`
    // totals (meta.usage / calls_total); the finder-only
    // stratum is capture-side and deferred.
    let root = tempdir("synth-usage");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let mut synth_reply = text_response("Counted summary.", "synth-x");
    synth_reply.usage = Some(TokenUsage {
        prompt_tokens: Some(25),
        completion_tokens: Some(0),
        total_tokens: Some(25),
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
    let client = StageClient::with_verifier(
        vec![usage_response(FINDING_JSON, "fake-model", 100)],
        vec![usage_response(
            r#"{"verdict":"confirmed","confidence":95,"rationale":"Confirmed by reread.","category_agrees":true}"#,
            "fake-verifier",
            50,
        )],
        vec![SynthStep::Respond(synth_reply)],
    );
    let (result, _capture) = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs(&h.cfg, LoopBudgets::default()),
    )
    .await
    .expect("run publishes");
    assert_eq!(
        result.meta.usage.and_then(|u| u.total_tokens),
        Some(175),
        "finder 100 + verifier 50 + synth 25"
    );
    assert_eq!(
        result.meta.usage_calls_total, 5,
        "3 lane responses + verifier + synth"
    );
}

#[tokio::test]
async fn l3_finder_spend_at_cap_keeps_gate_off_and_skips_synth() {
    // T9/J1(b) L3, pooled caps: finder-only pooled
    // spend at the pooled pre-gate cap (wall × lanes = 3000;
    // here 4000 from one scripted lane) keeps the verifier
    // stage from launching (zero verifier calls, GateOff
    // rows, no rubric stamp) and L5 (same spend in the
    // pre-synth sum vs wall × (lanes+1) = 4000) short-circuits
    // synth as F6. Findings still publish.
    let root = tempdir("synth-l3");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = StageClient::new(
        vec![usage_response(FINDING_JSON, "fake-model", 4000)],
        vec![SynthStep::Respond(text_response("Never sent.", "synth-x"))],
    );
    let budgets = LoopBudgets {
        max_tokens: 1000,
        ..LoopBudgets::default()
    };
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("run publishes");
    assert_eq!(
        *client.verifier_calls.lock().expect("lock"),
        0,
        "L3 must not launch the verifier stage"
    );
    assert_eq!(
        client.synth_requests.lock().expect("lock").len(),
        0,
        "L5/F6: ceiling already spent by finder stage"
    );
    assert!(!result.meta.gate_ran, "gate never entered");
    assert!(
        result
            .meta
            .degraded_reason
            .as_deref()
            .is_some_and(|note| note.contains("token_ceiling_pre_gate")),
        "L3 gate-off labels the ceiling cause: {:?}",
        result.meta.degraded_reason
    );
    assert!(
        !result
            .meta
            .degraded_reason
            .as_deref()
            .unwrap_or_default()
            .contains("pre_entry_deadline"),
        "L3 gate-off must not claim a deadline expiry"
    );
    assert_eq!(result.meta.rubric_version, None, "no rubric stamp");
    assert_eq!(result.meta.synth_model, None, "F6 stamps None");
    let review = result.review.as_ref().expect("review");
    assert_eq!(review.findings.len(), 1, "findings still publish");
    assert_eq!(
        review.findings[0].gate,
        Some(GateStratum::GateOff),
        "row publishes GateOff"
    );
    assert!(
        review.summary.contains("Token ceiling reached."),
        "ceiling line ships concise in footer: {}",
        review.summary
    );
}

#[tokio::test]
async fn l4_verifier_accumulation_stops_later_clusters() {
    // T10/J1(b) L4: the verifier stage accumulates its own
    // countable spend; once it reaches the cap, remaining
    // clusters publish BudgetExhausted rows without sends.
    // L5 then sees finder(0) + verifier(1200) >= cap, so
    // synth short-circuits F6.
    let root = tempdir("synth-l4");
    let deep_path = format!("src/{}/main.rs", "a".repeat(180));
    let mut h = harness_with_deep(&root, &deep_path).await;
    // Toy-scale wall: review ceiling 1000 makes the pooled
    // pre-synth cap binding (min(wall × 4, 1000)); the L4
    // accumulation arithmetic is unchanged.
    set_review_token_ceiling(&mut h, 1000);
    let prep = prep_for(&h).await;
    let mut items = String::new();
    for (i, line) in [2u32, 8, 14].iter().enumerate() {
        items.push_str(&format!(
            r#"{{"severity":"warning","category":"correctness","confidence":80,"title":"L4 finding {i}","body":"b","path":"{deep_path}","line":{line},"line_end":{line},"symbol":"l4s{i}","evidence":[{{"path":"{deep_path}","line_start":{line},"line_end":{line}}}],"repro":null,"remediation":null}},"#
        ));
    }
    let finding = format!("{{\"findings\":[{}]}}", items.trim_end_matches(','));
    let verdict_json = r#"{"verdict":"confirmed","confidence":95,"rationale":"Confirmed by reread.","category_agrees":true}"#;
    let client = StageClient::with_verifier(
        vec![text_response(&finding, "fake-model")],
        vec![
            usage_response(verdict_json, "fake-verifier", 600),
            usage_response(verdict_json, "fake-verifier", 600),
            usage_response(verdict_json, "fake-verifier", 600),
        ],
        vec![SynthStep::Respond(text_response("Never sent.", "synth-x"))],
    );
    let budgets = LoopBudgets {
        max_tokens: 1000,
        ..LoopBudgets::default()
    };
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("run publishes");
    assert_eq!(
        *client.verifier_calls.lock().expect("lock"),
        2,
        "third cluster must not send past the L4 accumulation"
    );
    assert!(result.meta.gate_ran, "gate entered (L3 did not fire)");
    assert_eq!(
        client.synth_requests.lock().expect("lock").len(),
        0,
        "L5/F6: verifier spend pushes the pre-synth sum over cap"
    );
    let review = result.review.as_ref().expect("review");
    assert_eq!(review.findings.len(), 3);
    let errored: Vec<_> = review
        .findings
        .iter()
        .filter(|f| f.gate == Some(GateStratum::VerifierError))
        .collect();
    assert_eq!(errored.len(), 1, "exactly the unsent cluster errors");
    assert_eq!(
        errored[0].line,
        Some(14),
        "the last cluster is the unsent BudgetExhausted row"
    );
    let confirmed = review
        .findings
        .iter()
        .filter(|f| {
            f.verifier
                .as_ref()
                .is_some_and(|v| v.verdict == Verification::Confirmed)
        })
        .count();
    assert_eq!(confirmed, 2, "first two clusters verified normally");
}

#[tokio::test]
async fn deadline_gate_off_labels_single_shot_lane_failures() {
    // B1 other arm, as superseded by deadline racing: single-shot finder
    // sends race the short run deadline and abort in flight,
    // surfacing as lane failures (the lanes never complete
    // past it), so the gate never enters and the persisted
    // degraded note carries the lane-failure labels (never
    // the pre_entry_deadline or ceiling labels).
    let root = tempdir("synth-deadline-note");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = StageClient::new(
        vec![text_response(FINDING_JSON, "fake-model")],
        vec![SynthStep::Respond(text_response("Never sent.", "synth-x"))],
    )
    .with_finder_delay(400);
    let budgets = LoopBudgets {
        deadline: Some(Instant::now() + Duration::from_millis(150)),
        ..LoopBudgets::default()
    };
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("run publishes");
    assert!(!result.meta.gate_ran, "gate never entered");
    assert!(
        result
            .meta
            .degraded_reason
            .as_deref()
            .is_some_and(|note| note.contains("failed (worker)")
                && note.contains("findings from 0 of 3 lanes")),
        "deadline-aborted single-shot lanes label the degraded note: {:?}",
        result.meta.degraded_reason
    );
    assert!(
        !result
            .meta
            .degraded_reason
            .as_deref()
            .unwrap_or_default()
            .contains("token_ceiling"),
        "deadline gate-off must not claim the ceiling cause"
    );
    assert_eq!(
        client.synth_requests.lock().expect("lock").len(),
        0,
        "F6: deadline expired before synth launch"
    );
}

#[tokio::test]
async fn synth_accepted_carries_provisional_provenance_on_verifier_error() {
    // B2 case 2: verifier decode failure -> VerifierError row
    // -> provisional. The accepted summary must carry the
    // provisional prefix, not read as a clean summary.
    let root = tempdir("synth-b2-provisional");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = StageClient::with_verifier(
        vec![text_response(FINDING_JSON, "fake-model")],
        vec![
            text_response("not a verdict", "fake-verifier"),
            text_response("still not a verdict", "fake-verifier"),
        ],
        vec![SynthStep::Respond(text_response(
            "Summary despite verifier trouble.",
            "synth-x",
        ))],
    );
    let (result, _capture) = run_engine(
        &client,
        &prep,
        &h.tools,
        &inputs(&h.cfg, LoopBudgets::default()),
    )
    .await
    .expect("run publishes");
    assert!(result.meta.gate_ran, "gate entered");
    let summary = &result.review.as_ref().expect("review").summary;
    assert!(
        summary.starts_with("Summary despite verifier trouble."),
        "accepted text ships first: {summary}"
    );
    assert!(
        summary.contains("**Provisional:** no verifier yet"),
        "provisional provenance rides the accepted summary: {summary}"
    );
    assert!(
        summary.contains(FOOTER_COUNTS),
        "daemon counts line still ships: {summary}"
    );
}

fn tool_call_response(id: &str, name: &str, arguments: &str) -> ChatResponse {
    ChatResponse {
        content: None,
        raw_message: None,
        tool_calls: vec![ToolCall {
            id: id.to_string(),
            name: name.to_string(),
            arguments: arguments.to_string(),
        }],
        usage: None,
        model: "fake-model".to_string(),
        finish_reason: Some("tool_calls".to_string()),
        http_attempts: 0,
        retry_sleep_ms: 0,
    }
}

#[tokio::test]
async fn synth_accepted_carries_degraded_provenance_on_forced_final() {
    // B2 case 1: tool-loop lane exhausts its single round,
    // forced-final pass emits the finding with the outcome
    // degraded. Gate runs clean and synth accepts — the
    // accepted summary must carry the incomplete prefix.
    let root = tempdir("synth-b2-degraded");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = StageClient::new(
        vec![
            tool_call_response("c1", "read_file", r#"{"path":"src/main.rs"}"#),
            text_response(FINDING_JSON, "fake-model"),
        ],
        vec![SynthStep::Respond(text_response(
            "Wrapped up with findings.",
            "synth-x",
        ))],
    );
    let budgets = LoopBudgets {
        max_rounds: 1,
        ..LoopBudgets::default()
    };
    let mut inp = inputs(&h.cfg, budgets);
    inp.use_tools = true;
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inp)
        .await
        .expect("run publishes");
    let review = result.review.as_ref().expect("review");
    assert_eq!(review.findings.len(), 1, "forced-final finding publishes");
    assert!(
        result
            .meta
            .degraded_reason
            .as_deref()
            .is_some_and(|note| note.contains("round budget exhausted")),
        "lane degraded note present: {:?}",
        result.meta.degraded_reason
    );
    assert!(
        review.summary.starts_with("Wrapped up with findings."),
        "accepted text ships first: {}",
        review.summary
    );
    assert!(
        review
            .summary
            .contains("**Incomplete review:** round budget exhausted"),
        "degraded provenance rides the accepted summary: {}",
        review.summary
    );
    assert!(
        review.summary.contains(FOOTER_COUNTS),
        "daemon counts line still ships: {}",
        review.summary
    );
}

#[tokio::test]
async fn synth_f3_fires_when_scrub_expansion_crosses_cap() {
    // L1: a reply exactly at the 4096B cap whose secret
    // redactions expand it past the cap (8B secret -> 12B
    // redaction marker, x512) must fall back F3 — never
    // truncate-and-publish the scrubbed text.
    let root = tempdir("synth-f3-expand");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let reply = "s3cr3t!!".repeat(512);
    assert_eq!(reply.len(), 4096, "fixture sits exactly at the cap");
    let client = StageClient::new(
        vec![text_response(FINDING_JSON, "fake-model")],
        vec![SynthStep::Respond(text_response(&reply, "synth-x"))],
    );
    let mut inp = inputs(&h.cfg, LoopBudgets::default());
    inp.secret = Some("s3cr3t!!".to_string());
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inp)
        .await
        .expect("run publishes");
    assert_eq!(
        result.review.as_ref().expect("review").summary,
        TEMPLATE_COUNTS,
        "scrub expansion past the cap falls back to the template"
    );
    assert_eq!(
        result.meta.synth_model.as_deref(),
        Some("synth-x"),
        "F3 still stamps (call completed)"
    );
}

#[tokio::test]
async fn l4_repair_send_skipped_when_first_send_crosses_cap() {
    // L4 edge: the first verifier send alone crosses the
    // stage cap and its decode fails — the repair send must
    // not be spent; the cluster errors BudgetExhausted.
    let root = tempdir("synth-l4-repair");
    let mut h = harness(&root).await;
    // Toy-scale wall: the 1000 review ceiling makes the pooled
    // pre-synth cap binding (min(4000, 1000)); the verifier
    // stage cap arithmetic itself is unchanged.
    set_review_token_ceiling(&mut h, 1000);
    let prep = prep_for(&h).await;
    let client = StageClient::with_verifier(
        vec![text_response(FINDING_JSON, "fake-model")],
        vec![
            usage_response("not a verdict", "fake-verifier", 1500),
            usage_response(
                r#"{"verdict":"confirmed","confidence":95,"rationale":"Confirmed by reread.","category_agrees":true}"#,
                "fake-verifier",
                10,
            ),
        ],
        vec![SynthStep::Respond(text_response("Never sent.", "synth-x"))],
    );
    let budgets = LoopBudgets {
        max_tokens: 1000,
        ..LoopBudgets::default()
    };
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("run publishes");
    assert_eq!(
        *client.verifier_calls.lock().expect("lock"),
        1,
        "repair send must not fire past the L4 cap"
    );
    assert!(result.meta.gate_ran, "gate entered");
    let review = result.review.as_ref().expect("review");
    assert_eq!(
        review.findings[0].gate,
        Some(GateStratum::VerifierError),
        "cluster errors BudgetExhausted"
    );
    assert_eq!(
        client.synth_requests.lock().expect("lock").len(),
        0,
        "L5/F6: verifier spend alone crosses the pre-synth cap"
    );
}

#[tokio::test]
async fn l3_sums_finder_spend_across_lanes() {
    // L3 quantity pin: the finder countable sum aggregates
    // the merged usage vec across all three lanes and is
    // compared against the POOLED cap wall × lanes (3000;
    // 1400 each = 4200 crosses it, and the same sum crosses
    // the pre-synth pooled cap wall × (lanes+1) = 4000).
    // Per-lane spends below the wall no longer gate: the pool,
    // not one lane's wall, is the quantity.
    let root = tempdir("synth-l3-lanes");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = StageClient::with_all_lanes(
        vec![usage_response(FINDING_JSON, "fake-model", 1400)],
        vec![usage_response(r#"{"findings":[]}"#, "fake-model", 1400)],
        vec![usage_response(r#"{"findings":[]}"#, "fake-model", 1400)],
        vec![SynthStep::Respond(text_response("Never sent.", "synth-x"))],
    );
    let budgets = LoopBudgets {
        max_tokens: 1000,
        ..LoopBudgets::default()
    };
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("run publishes");
    assert_eq!(
        *client.verifier_calls.lock().expect("lock"),
        0,
        "cross-lane finder sum 4200 >= pooled cap 3000 keeps the gate off"
    );
    assert!(!result.meta.gate_ran, "gate never entered");
    assert!(
        result
            .meta
            .degraded_reason
            .as_deref()
            .is_some_and(|note| note.contains("token_ceiling_pre_gate")),
        "aggregate L3 labels the ceiling cause: {:?}",
        result.meta.degraded_reason
    );
    assert_eq!(
        client.synth_requests.lock().expect("lock").len(),
        0,
        "L5/F6: same aggregate crosses the pre-synth cap"
    );
}

#[tokio::test]
async fn l5_finder_plus_verifier_crossing_skips_synth() {
    // L5 quantity pin: finder 2400 sits below the pooled
    // pre-gate cap (wall × lanes = 3000) so the gate enters,
    // but the pre-synth countable sum (2400 + 1600 = 4000)
    // reaches the pooled total cap wall × (lanes+1) = 4000 —
    // synth short-circuits F6 even though the gate ran clean.
    let root = tempdir("synth-l5-cumulative");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let verdict_json = r#"{"verdict":"confirmed","confidence":95,"rationale":"Confirmed by reread.","category_agrees":true}"#;
    let client = StageClient::with_verifier(
        vec![usage_response(FINDING_JSON, "fake-model", 2400)],
        vec![usage_response(verdict_json, "fake-verifier", 1600)],
        vec![SynthStep::Respond(text_response("Never sent.", "synth-x"))],
    );
    let budgets = LoopBudgets {
        max_tokens: 1000,
        ..LoopBudgets::default()
    };
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("run publishes");
    assert_eq!(
        *client.verifier_calls.lock().expect("lock"),
        1,
        "gate entered on finder spend alone below cap"
    );
    assert!(result.meta.gate_ran, "gate ran");
    assert_eq!(
        client.synth_requests.lock().expect("lock").len(),
        0,
        "L5 cumulative crossing short-circuits synth"
    );
    assert_eq!(result.meta.synth_model, None, "F6 stamps None");
    let summary = &result.review.as_ref().expect("review").summary;
    assert!(
        summary.contains("Token ceiling reached."),
        "ceiling line ships concise: {summary}"
    );
}

fn set_review_token_ceiling(h: &mut Harness, token_ceiling: u64) {
    h.cfg.review = Some(caduceus::infra::config::ReviewConfig {
        token_ceiling,
        ..review_support::oci_with_ci()
    });
}

#[tokio::test]
async fn review_token_ceiling_pre_gate_skips_verifier_below_tier_cap() {
    // D6 review ceiling: finder spend reaches the review
    // ceiling (1000) far below the tier cap (100_000). The
    // pre-gate launch check keeps the verifier from launching
    // (zero verifier calls, GateOff rows, ceiling cause-split
    // note) and the pre-synth check short-circuits synth as
    // F6. Findings still publish; the ceiling line names the
    // review cap.
    let root = tempdir("synth-review-ceiling-pre-gate");
    let mut h = harness(&root).await;
    set_review_token_ceiling(&mut h, 1000);
    let prep = prep_for(&h).await;
    let client = StageClient::new(
        vec![usage_response(FINDING_JSON, "fake-model", 1000)],
        vec![SynthStep::Respond(text_response("Never sent.", "synth-x"))],
    );
    let budgets = LoopBudgets {
        max_tokens: 100_000,
        ..LoopBudgets::default()
    };
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("run publishes");
    assert_eq!(
        *client.verifier_calls.lock().expect("lock"),
        0,
        "review ceiling must keep the verifier stage from launching"
    );
    assert!(!result.meta.gate_ran, "gate never entered");
    assert!(
        result
            .meta
            .degraded_reason
            .as_deref()
            .is_some_and(|note| note.contains("token_ceiling_pre_gate")),
        "review-ceiling gate-off labels the ceiling cause: {:?}",
        result.meta.degraded_reason
    );
    assert_eq!(
        client.synth_requests.lock().expect("lock").len(),
        0,
        "pre-synth review-ceiling check short-circuits synth (F6)"
    );
    let review = result.review.as_ref().expect("review");
    assert_eq!(review.findings.len(), 1, "findings still publish");
    assert_eq!(
        review.findings[0].gate,
        Some(GateStratum::GateOff),
        "row publishes GateOff"
    );
    assert!(
        review.summary.contains("Token ceiling reached."),
        "ceiling line ships concise: {}",
        review.summary
    );
}

#[tokio::test]
async fn review_token_ceiling_crossed_mid_call_still_publishes() {
    // Launch-point semantics (D6): a single response carrying
    // spend far past the review ceiling never aborts the run —
    // `complete()` is never interrupted. The crossing is
    // observed at the next launch points (pre-gate, pre-synth)
    // and the review still publishes.
    let root = tempdir("synth-review-ceiling-mid-call");
    let mut h = harness(&root).await;
    set_review_token_ceiling(&mut h, 1000);
    let prep = prep_for(&h).await;
    let client = StageClient::new(
        vec![usage_response(FINDING_JSON, "fake-model", 5000)],
        vec![SynthStep::Respond(text_response("Never sent.", "synth-x"))],
    );
    let budgets = LoopBudgets {
        max_tokens: 100_000,
        ..LoopBudgets::default()
    };
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("crossing the ceiling mid-call must not abort the run");
    assert_eq!(
        *client.verifier_calls.lock().expect("lock"),
        0,
        "crossing observed at pre-gate launch check"
    );
    let review = result.review.as_ref().expect("review");
    assert_eq!(review.findings.len(), 1, "findings still publish");
    assert_eq!(review.findings[0].gate, Some(GateStratum::GateOff));
    assert!(
        review.summary.contains("Token ceiling reached."),
        "ceiling line ships concise: {}",
        review.summary
    );
}

#[tokio::test]
async fn default_review_token_ceiling_leaves_gate_running() {
    // No review block: the resolved ceiling is the 6M
    // recommended-preset default, far above the 1000 tier cap,
    // so finder spend of 100 stays below both ceilings and the
    // verifier launches normally.
    let root = tempdir("synth-review-ceiling-default");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = StageClient::with_verifier(
        vec![usage_response(FINDING_JSON, "fake-model", 100)],
        vec![verifier_confirmed()],
        vec![],
    );
    let budgets = LoopBudgets {
        max_tokens: 1000,
        ..LoopBudgets::default()
    };
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("run publishes");
    assert_eq!(
        *client.verifier_calls.lock().expect("lock"),
        1,
        "default review ceiling must not gate below-tier spend"
    );
    assert!(result.meta.gate_ran, "gate ran");
}

/// Three-cluster run with finder spend 400_000 and a
/// 1_000_000 review ceiling: returns the verifier send count.
/// Production scale throughout — the 100k verifier reserve
/// must not eat a toy ceiling.
async fn review_ceiling_verifier_case(root_label: &str, tier_max_tokens: u64) -> u32 {
    let root = tempdir(root_label);
    let deep_path = format!("src/{}/main.rs", "a".repeat(180));
    let mut h = harness_with_deep(&root, &deep_path).await;
    set_review_token_ceiling(&mut h, 1_000_000);
    let prep = prep_for(&h).await;
    let mut items = String::new();
    for (i, line) in [2u32, 8, 14].iter().enumerate() {
        items.push_str(&format!(
            r#"{{"severity":"warning","category":"correctness","confidence":80,"title":"RC finding {i}","body":"b","path":"{deep_path}","line":{line},"line_end":{line},"symbol":"rcs{i}","evidence":[{{"path":"{deep_path}","line_start":{line},"line_end":{line}}}],"repro":null,"remediation":null}},"#
        ));
    }
    let finding = format!("{{\"findings\":[{}]}}", items.trim_end_matches(','));
    let verdict_json = r#"{"verdict":"confirmed","confidence":95,"rationale":"Confirmed by reread.","category_agrees":true}"#;
    let client = StageClient::with_verifier(
        vec![usage_response(&finding, "fake-model", 400_000)],
        vec![
            usage_response(verdict_json, "fake-verifier", 400_000),
            usage_response(verdict_json, "fake-verifier", 400_000),
            usage_response(verdict_json, "fake-verifier", 400_000),
        ],
        vec![SynthStep::Respond(text_response("Never sent.", "synth-x"))],
    );
    let budgets = LoopBudgets {
        max_tokens: tier_max_tokens,
        ..LoopBudgets::default()
    };
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("run publishes");
    assert!(result.meta.gate_ran, "gate entered");
    let calls = *client.verifier_calls.lock().expect("lock");
    calls
}

#[tokio::test]
async fn review_token_ceiling_bounds_verifier_after_finder_spend() {
    // D6 between-calls launch check: finder spend (400_000)
    // seeds the verifier accumulation against the 1_000_000
    // review ceiling, so the verifier sends twice (400k
    // seeded + 400k + 400k crosses only at the third
    // cluster). A stage-local cap would send all three. Tier
    // wall (100_000_000) never binds.
    let calls =
        review_ceiling_verifier_case("synth-review-ceiling-verifier-cap", 100_000_000).await;
    assert_eq!(
        calls, 2,
        "finder spend must count against the review ceiling"
    );
}

#[tokio::test]
async fn review_token_ceiling_binds_verifier_at_zero_tier_wall() {
    // Zero tier wall (unlimited) must defer to the review
    // ceiling at the verifier launch point too: same seeded
    // accounting sends twice, where an uncapped verifier
    // (token_cap 0) would send all three.
    let calls = review_ceiling_verifier_case("synth-review-ceiling-zero-tier", 0).await;
    assert_eq!(calls, 2, "review ceiling must bind at a zero tier wall");
}

#[tokio::test]
async fn pooled_finder_spend_past_single_lane_wall_still_enters_gate() {
    // Regression: B0 lane wall 1.3M; pooled finder spend
    // 1,421,805 (three lanes converged clean on a 3-file PR)
    // exceeds ONE lane's wall but is far below the pooled
    // pre-gate cap min(6M − 100k, 1.3M × 3) = 3.9M. The
    // verifier must launch — pre-fix the tier arm compared
    // the pooled sum to a single lane's wall and starved it.
    let root = tempdir("synth-636-pooled-pregate");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = StageClient::with_verifier(
        vec![usage_response(FINDING_JSON, "fake-model", 1_421_805)],
        vec![verifier_confirmed()],
        vec![],
    );
    let budgets = LoopBudgets {
        max_tokens: 1_300_000,
        ..LoopBudgets::default()
    };
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("run publishes");
    assert_eq!(
        *client.verifier_calls.lock().expect("lock"),
        1,
        "pooled spend past one lane wall must not starve the verifier"
    );
    assert!(result.meta.gate_ran, "gate entered");
    assert!(
        !result
            .meta
            .degraded_reason
            .as_deref()
            .unwrap_or_default()
            .contains("token_ceiling_pre_gate"),
        "no ceiling gate-off on converging pooled spend: {:?}",
        result.meta.degraded_reason
    );
    let summary = &result.review.as_ref().expect("review").summary;
    assert!(
        !summary.contains("Token ceiling reached"),
        "no false ceiling line on pooled-but-healthy spend: {summary}"
    );
}

// Coverage provenance pins: the posting must state examined /
// not-examined over the reviewable set from the tap-maintained
// read paths, per-lane stop reasons, and a clean-vs-partial scope
// verdict — with the token-ceiling cause named as the
// partial reason when the ceiling binds, never a generic one.

#[tokio::test]
async fn coverage_clean_when_tool_loop_reads_every_reviewable_file() {
    // Tool-loop lanes: correctness reads the one changed file then
    // emits clean on a free round; the other lanes emit clean
    // empty. Union of tap-read paths covers the reviewable set and
    // every lane converged clean, so the scope verdict is clean
    // over the examined set.
    let root = tempdir("coverage-clean");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = StageClient::new(
        vec![
            tool_call_response("c1", "read_file", r#"{"path":"src/main.rs"}"#),
            text_response(FINDING_JSON, "fake-model"),
        ],
        vec![SynthStep::Respond(text_response(
            "Read and clean.",
            "synth-x",
        ))],
    );
    let mut inp = inputs(&h.cfg, LoopBudgets::default());
    inp.use_tools = true;
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inp)
        .await
        .expect("run publishes");
    let summary = &result.review.as_ref().expect("review").summary;
    assert!(
        summary.contains(
            "**Coverage:** 1 of 1 diff reviewed (1 changed file read via tools, 1 path read)"
        ),
        "diff coverage plus deep-read counts: {summary}"
    );
    assert!(
        !summary.contains("unseen"),
        "nothing unseen remains (clause omitted at zero): {summary}"
    );
    assert!(
        summary.contains("**Verdict scope:** clean over the examined set"),
        "clean scope verdict: {summary}"
    );
    assert!(
        !summary.contains("**Verdict scope:** partial"),
        "clean run must not claim partial scope: {summary}"
    );
}

#[tokio::test]
async fn coverage_partial_when_lane_stops_on_rounds_with_forced_final() {
    // One-round tool lane: reads the file, budget ends the loop,
    // forced-final emits. Examined covers the reviewable set, but
    // the lane stopped on rounds — the scope verdict must say
    // partial with the rounds stop named per lane, never clean.
    let root = tempdir("coverage-partial-rounds");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = StageClient::new(
        vec![
            tool_call_response("c1", "read_file", r#"{"path":"src/main.rs"}"#),
            text_response(FINDING_JSON, "fake-model"),
        ],
        vec![SynthStep::Respond(text_response(
            "Wrapped up with findings.",
            "synth-x",
        ))],
    );
    let budgets = LoopBudgets {
        max_rounds: 1,
        ..LoopBudgets::default()
    };
    let mut inp = inputs(&h.cfg, budgets);
    inp.use_tools = true;
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inp)
        .await
        .expect("run publishes");
    let summary = &result.review.as_ref().expect("review").summary;
    assert!(
        summary.contains(
            "**Coverage:** 1 of 1 diff reviewed (1 changed file read via tools, 1 path read)"
        ),
        "surviving diff plus tool read counts as seen: {summary}"
    );
    assert!(
        summary.contains("core/correctness rounds"),
        "dominant stop reason named per lane: {summary}"
    );
    assert!(
        summary.contains("**Verdict scope:** partial (lane budget stop)"),
        "budget-stopped lane cannot claim clean scope: {summary}"
    );
}

#[tokio::test]
async fn coverage_partial_names_token_ceiling_alongside_ceiling_line() {
    // L3 shape: finder spend reaches the cap pre-gate. The
    // coverage scope verdict must attribute partiality to the
    // token ceiling — the same cause the ceiling line and the
    // token_ceiling_pre_gate degraded note name — and the
    // ceiling line keeps its exact spend/cap wording.
    let root = tempdir("coverage-partial-ceiling");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = StageClient::new(
        vec![usage_response(FINDING_JSON, "fake-model", 4000)],
        vec![SynthStep::Respond(text_response("Never sent.", "synth-x"))],
    );
    let budgets = LoopBudgets {
        max_tokens: 1000,
        ..LoopBudgets::default()
    };
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("run publishes");
    let summary = &result.review.as_ref().expect("review").summary;
    assert!(
        summary.contains("**Verdict scope:** partial (token ceiling)"),
        "ceiling is the named partial reason: {summary}"
    );
    assert!(
        summary.contains("Token ceiling reached."),
        "ceiling line ships concise alongside coverage: {summary}"
    );
    assert!(
        !summary.contains("**Verdict scope:** clean"),
        "ceiling-bound run must not claim clean scope: {summary}"
    );
}

fn coverage_prep() -> PrepBundle {
    let changed = |path: &str| ChangedFile {
        path: path.to_string(),
        orig_path: None,
        status: 'M',
        diff: String::new(),
        added_lines: Vec::new(),
    };
    let skipped = |path: &str, reason: SkipReason| SkippedFile {
        path: path.to_string(),
        reason,
        bytes: None,
    };
    PrepBundle {
        schema_version: PREP_BUNDLE_SCHEMA_VERSION,
        target: ReviewTarget {
            repository: RepositoryId {
                owner: "o".to_string(),
                repo: "r".to_string(),
            },
            pull_request: 7,
            head_sha: "h".to_string(),
            base_sha: "b".to_string(),
            base_ref: "main".to_string(),
            merge_base: "b".to_string(),
        },
        pr_title: String::new(),
        pr_body: String::new(),
        discussion: String::new(),
        changed_files: vec![changed("src/a.rs"), changed("src/b.rs")],
        skipped_files: vec![
            skipped("Cargo.lock", SkipReason::Lockfile),
            skipped("x.lock", SkipReason::Lockfile),
            skipped(".env", SkipReason::SecretFile),
            skipped("gen.min.js", SkipReason::Generated),
            skipped("many1.rs", SkipReason::TooManyFiles),
            skipped("many2.rs", SkipReason::TooManyFiles),
            skipped("many3.rs", SkipReason::TooManyFiles),
        ],
        prior_findings: Vec::new(),
    }
}

#[test]
fn coverage_report_groups_prep_skips_by_reason_exactly() {
    // Exact accounting, no truncation: every skipped file lands
    // in its reason bucket, nonzero buckets in deterministic
    // order, and examined counts intersect the reviewable set.
    let prep = coverage_prep();
    let examined: std::collections::HashSet<String> =
        ["src/a.rs".to_string(), "src/outside.rs".to_string()]
            .into_iter()
            .collect();
    let report = CoverageReport::new(
        &prep,
        &std::collections::HashSet::new(),
        &examined,
        &[],
        false,
        3,
        false,
        prep.changed_files.len(),
    );
    assert_eq!(report.reviewable, 2);
    assert_eq!(report.examined_reviewable, 1);
    assert_eq!(report.examined_paths, 2, "outside-set reads still count");
    assert_eq!(report.not_examined, 1);
    assert_eq!(report.skipped_total, 7);
    assert_eq!(
        report.skipped_by_reason,
        vec![
            ("secret_file", 1),
            ("lockfile", 2),
            ("generated", 1),
            ("too_many_files", 3),
        ]
    );
    assert_eq!(report.partial_reason, Some("unexamined files remain"));
}

#[test]
fn coverage_report_partial_precedence() {
    // Ceiling dominates (agrees with L3 labelling), then
    // no-lane, then non-clean lane stop, then lost lane; clean
    // scope only when every reviewable file was examined and
    // every lane converged clean.
    let prep = coverage_prep();
    let all_read: std::collections::HashSet<String> =
        ["src/a.rs".to_string(), "src/b.rs".to_string()]
            .into_iter()
            .collect();
    let clean_stops = vec![("core/correctness".to_string(), "clean")];
    let rounds_stops = vec![("core/correctness".to_string(), "rounds")];

    let ceiling = CoverageReport::new(
        &prep,
        &std::collections::HashSet::new(),
        &all_read,
        &rounds_stops,
        true,
        3,
        false,
        prep.changed_files.len(),
    );
    assert_eq!(ceiling.partial_reason, Some("token ceiling"));

    let no_lane = CoverageReport::new(
        &prep,
        &std::collections::HashSet::new(),
        &all_read,
        &[],
        false,
        0,
        false,
        prep.changed_files.len(),
    );
    assert_eq!(no_lane.partial_reason, Some("no finder lane ran"));

    let stopped = CoverageReport::new(
        &prep,
        &std::collections::HashSet::new(),
        &all_read,
        &rounds_stops,
        false,
        3,
        false,
        prep.changed_files.len(),
    );
    assert_eq!(stopped.partial_reason, Some("lane budget stop"));

    // L4 S3: a pool drain-stop is a budget
    // stop (shared-pool exhaustion), never a convergence
    // failure.
    let pool_stops = vec![("core/correctness".to_string(), "pool")];
    let pool_report = CoverageReport::new(
        &prep,
        &std::collections::HashSet::new(),
        &all_read,
        &pool_stops,
        false,
        3,
        false,
        prep.changed_files.len(),
    );
    assert_eq!(
        pool_report.partial_reason,
        Some("lane budget stop"),
        "pool drain-stop classifies as a budget stop"
    );

    // Non-budget stops (decode / no-progress) must not be
    // mislabelled as budget stops (gen-1 suggestion).
    for label in ["decode", "no_progress_strikes", "no_progress_occurrence"] {
        let stops = vec![("core/correctness".to_string(), label)];
        let report = CoverageReport::new(
            &prep,
            &std::collections::HashSet::new(),
            &all_read,
            &stops,
            false,
            3,
            false,
            prep.changed_files.len(),
        );
        assert_eq!(
            report.partial_reason,
            Some("lane did not converge"),
            "{label} stop is not a budget stop"
        );
    }

    let unavailable = CoverageReport::new(
        &prep,
        &std::collections::HashSet::new(),
        &all_read,
        &clean_stops,
        false,
        3,
        true,
        prep.changed_files.len(),
    );
    assert_eq!(unavailable.partial_reason, Some("lane unavailable"));

    let clean = CoverageReport::new(
        &prep,
        &std::collections::HashSet::new(),
        &all_read,
        &clean_stops,
        false,
        3,
        false,
        prep.changed_files.len(),
    );
    assert_eq!(clean.partial_reason, None);
    assert_eq!(clean.not_examined, 0);
}

fn sampled_coverage_prep(files: usize) -> PrepBundle {
    let changed = |i: usize| ChangedFile {
        path: format!("src/p{i}.rs"),
        orig_path: None,
        status: 'M',
        diff: String::new(),
        added_lines: Vec::new(),
    };
    PrepBundle {
        schema_version: 1,
        target: ReviewTarget {
            repository: RepositoryId {
                owner: "o".to_string(),
                repo: "r".to_string(),
            },
            pull_request: 7,
            head_sha: "h".to_string(),
            base_sha: "b".to_string(),
            base_ref: "main".to_string(),
            merge_base: "b".to_string(),
        },
        pr_title: String::new(),
        pr_body: String::new(),
        discussion: String::new(),
        changed_files: (0..files).map(changed).collect(),
        skipped_files: Vec::new(),
        prior_findings: Vec::new(),
    }
}

#[test]
fn coverage_report_sampled_priority_unexamined_is_named_partial() {
    // L2 S3: with sampling engaged (priority set smaller than the
    // reviewable set), unexamined priority files are named in the
    // partial reason and the summary — a sampled review never
    // claims clean scope, even with every lane converged clean.
    let prep = sampled_coverage_prep(6);
    let examined: std::collections::HashSet<String> =
        ["src/p0.rs".to_string(), "src/p1.rs".to_string()]
            .into_iter()
            .collect();
    let clean_stops = vec![("core/correctness".to_string(), "clean")];
    let report = CoverageReport::new(
        &prep,
        &std::collections::HashSet::new(),
        &examined,
        &clean_stops,
        false,
        3,
        false,
        3,
    );
    assert!(report.sampled, "priority set below reviewable set");
    assert_eq!(report.priority_set, 3);
    assert_eq!(report.priority_unexamined, 1, "p2 is in the priority head");
    assert_eq!(report.partial_reason, Some("sampled files unexamined"));
    let summary = build_summary(&prep, &[], &[], None, false, 0, &report);
    assert!(
        summary.contains("**Sampled (priority order):** 1 of 3 priority files unexamined"),
        "{summary}"
    );
    assert!(
        summary.contains("**Verdict scope:** partial (sampled files unexamined)"),
        "{summary}"
    );
    assert!(
        !summary.contains("clean over the examined set"),
        "sampled scope never reads clean: {summary}"
    );
}

#[test]
fn coverage_report_sampled_tail_only_keeps_generic_reason() {
    // Whole priority head examined but sampled tail untouched:
    // the generic unexamined reason stands (sampling is not the
    // dominant cause to name — the head was covered).
    let prep = sampled_coverage_prep(6);
    let examined: std::collections::HashSet<String> = [
        "src/p0.rs".to_string(),
        "src/p1.rs".to_string(),
        "src/p2.rs".to_string(),
    ]
    .into_iter()
    .collect();
    let clean_stops = vec![("core/correctness".to_string(), "clean")];
    let report = CoverageReport::new(
        &prep,
        &std::collections::HashSet::new(),
        &examined,
        &clean_stops,
        false,
        3,
        false,
        3,
    );
    assert!(report.sampled);
    assert_eq!(report.priority_unexamined, 0);
    assert_eq!(report.partial_reason, Some("unexamined files remain"));
}

#[test]
fn priority_set_size_engages_only_above_forty_percent_of_calls() {
    // Engagement (design Q2): priority set caps at ceil(0.4 x calls);
    // below the cap the set is the whole reviewable set (no sampling).
    assert_eq!(priority_set_size(200, 384), 154, "B3 calls cap the set");
    assert_eq!(priority_set_size(60, 384), 60, "under cap: no sampling");
    assert_eq!(priority_set_size(5, 160), 5, "B0 never engages");
    assert_eq!(
        priority_set_size(200, 0),
        200,
        "no calls budget: no engagement"
    );
}

#[tokio::test]
async fn bucket_token_wall_keeps_gate_reachable_above_old_small_cap() {
    // Bucket derivation: the B0 token wall (1.3M) is read by
    // the pre-gate launch check via budgets.max_tokens.
    // Finder spend of 900k sits above the superseded SMALL
    // tier wall (500k) and below the B0 bucket wall, so the
    // gate must still enter and the verifier must launch.
    let root = tempdir("synth-bucket-gate-reachable");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = StageClient::with_verifier(
        vec![usage_response(FINDING_JSON, "fake-model", 900_000)],
        vec![verifier_confirmed()],
        vec![],
    );
    let budgets = LoopBudgets::tiered(2, 100);
    assert_eq!(budgets.max_tokens, 2_200_000);
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("run publishes");
    assert!(result.meta.gate_ran, "gate entered under the bucket wall");
    assert_eq!(
        *client.verifier_calls.lock().expect("lock"),
        1,
        "verifier launched under the bucket wall"
    );
}

#[tokio::test]
async fn frugal_bucket_wall_scales_gate_threshold() {
    // The pooled gate threshold scales with the frugal wall:
    // frugal B0 wall = 1.65M, pooled cap =
    // min(ceiling − V, 1.65M × 3) = 4.95M. Finder spend 900k
    // enters the gate; 5M (past the pooled frugal cap) does
    // not — a single lane's wall never gates the pool.
    let root = tempdir("synth-frugal-gate-threshold");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let frugal = LoopBudgets::bucketed(
        2,
        100,
        caduceus::infra::config::BudgetPreset::Frugal,
        &caduceus::infra::config::ExpertLimits::default(),
    );
    assert_eq!(frugal.max_tokens, 1_650_000);

    let client = StageClient::with_verifier(
        vec![usage_response(FINDING_JSON, "fake-model", 900_000)],
        vec![verifier_confirmed()],
        vec![],
    );
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, frugal))
        .await
        .expect("run publishes");
    assert!(result.meta.gate_ran, "gate entered under frugal wall");
    assert_eq!(
        *client.verifier_calls.lock().expect("lock"),
        1,
        "verifier launched under frugal wall"
    );

    let client = StageClient::with_verifier(
        vec![usage_response(FINDING_JSON, "fake-model", 5_000_000)],
        vec![verifier_confirmed()],
        vec![],
    );
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, frugal))
        .await
        .expect("run publishes");
    assert!(!result.meta.gate_ran, "gate held above frugal wall");
    assert_eq!(
        *client.verifier_calls.lock().expect("lock"),
        0,
        "verifier not launched above frugal wall"
    );
}

#[test]
fn scope_zero_summary_names_skipped_verdict_scope() {
    let prep = sampled_coverage_prep(0);
    let report = CoverageReport::new(
        &prep,
        &std::collections::HashSet::new(),
        &std::collections::HashSet::new(),
        &[],
        false,
        0,
        false,
        0,
    );
    assert_eq!(report.reviewable, 0);
    let summary = build_summary(&prep, &[], &[], None, false, 0, &report);
    assert!(
        summary.contains("**Coverage:** 0 of 0 diffs reviewed"),
        "{summary}"
    );
    assert!(
        summary.contains("**Verdict scope:** skipped (no reviewable files)"),
        "{summary}"
    );
    assert!(
        !summary.contains("clean over the examined set"),
        "scope-zero never claims a clean examined set: {summary}"
    );
}

#[test]
fn coverage_report_failed_and_skipped_lanes_render_in_lane_stops_with_unavailable_reason() {
    let prep = sampled_coverage_prep(1);
    let seen: std::collections::HashSet<String> = prep
        .changed_files
        .iter()
        .map(|file| file.path.clone())
        .collect();
    let empty: std::collections::HashSet<String> = std::collections::HashSet::new();

    // Partial failure.
    let partial_fail_stops = [
        ("core/correctness".to_string(), "clean"),
        ("core/security".to_string(), "failed"),
        ("core/performance".to_string(), "clean"),
    ];
    let report = CoverageReport::new(&prep, &seen, &empty, &partial_fail_stops, false, 2, true, 0);
    assert_eq!(report.partial_reason, Some("lane unavailable"));
    let summary = build_summary(&prep, &[], &[], None, false, 0, &report);
    assert!(
        summary.contains("**Lane stops:** core/security failed"),
        "{summary}"
    );
    assert!(!summary.contains("**Lane stops:** none"), "{summary}");
    assert!(
        summary.contains("**Verdict scope:** partial (lane unavailable)"),
        "{summary}"
    );

    // Partial skip.
    let partial_skip_stops = [
        ("core/correctness".to_string(), "clean"),
        ("core/security".to_string(), "skipped_deadline"),
    ];
    let report = CoverageReport::new(&prep, &seen, &empty, &partial_skip_stops, false, 1, true, 0);
    assert_eq!(report.partial_reason, Some("lane unavailable"));
    let summary = build_summary(&prep, &[], &[], None, false, 0, &report);
    assert!(
        summary.contains("**Lane stops:** core/security skipped_deadline"),
        "{summary}"
    );
    assert!(!summary.contains("**Lane stops:** none"), "{summary}");

    // Total failure.
    let all_failed = [
        ("core/correctness".to_string(), "failed"),
        ("core/security".to_string(), "failed"),
        ("core/performance".to_string(), "failed"),
    ];
    let report = CoverageReport::new(&prep, &seen, &empty, &all_failed, false, 0, true, 0);
    assert_eq!(report.partial_reason, Some("no finder lane ran"));
    let summary = build_summary(&prep, &[], &[], None, false, 0, &report);
    assert!(
        summary.contains(
            "**Lane stops:** core/correctness failed, core/security failed, core/performance failed"
        ),
        "{summary}"
    );
    assert!(!summary.contains("**Lane stops:** none"), "{summary}");

    // Total skip.
    let all_skipped = [
        ("core/correctness".to_string(), "skipped_deadline"),
        ("core/security".to_string(), "skipped_deadline"),
        ("core/performance".to_string(), "skipped_deadline"),
    ];
    let report = CoverageReport::new(&prep, &seen, &empty, &all_skipped, false, 0, true, 0);
    assert_eq!(report.partial_reason, Some("no finder lane ran"));
    let summary = build_summary(&prep, &[], &[], None, false, 0, &report);
    assert!(
        summary.contains(
            "**Lane stops:** core/correctness skipped_deadline, core/security skipped_deadline, core/performance skipped_deadline"
        ),
        "{summary}"
    );
    assert!(!summary.contains("**Lane stops:** none"), "{summary}");

    // Precedence: budget stop beats unavailable.
    let budget_and_fail = [
        ("core/correctness".to_string(), "rounds"),
        ("core/security".to_string(), "failed"),
    ];
    let report = CoverageReport::new(&prep, &seen, &empty, &budget_and_fail, false, 1, true, 0);
    assert_eq!(report.partial_reason, Some("lane budget stop"));

    // Precedence: non-convergence beats unavailable and both stops render.
    let decode_and_fail = [
        ("core/correctness".to_string(), "decode"),
        ("core/security".to_string(), "failed"),
    ];
    let report = CoverageReport::new(&prep, &seen, &empty, &decode_and_fail, false, 1, true, 0);
    assert_eq!(report.partial_reason, Some("lane did not converge"));
    let summary = build_summary(&prep, &[], &[], None, false, 0, &report);
    assert!(
        summary.contains("**Lane stops:** core/correctness decode, core/security failed"),
        "{summary}"
    );

    // Defensive fallback when lane_stops is empty but lane_unavailable is true.
    let report = CoverageReport::new(&prep, &seen, &empty, &[], false, 2, true, 0);
    assert_eq!(report.partial_reason, Some("lane unavailable"));
    let summary = build_summary(&prep, &[], &[], None, false, 0, &report);
    assert!(!summary.contains("**Lane stops:** none"), "{summary}");
    assert!(
        summary.contains("**Lane stops:** lane unavailable"),
        "{summary}"
    );
}
