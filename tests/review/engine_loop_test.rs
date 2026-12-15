//! Tool-loop tests (Phase 1 §1.5): multi-round tool use,
//! malformed-arguments recovery (B3), call/round/deadline
//! exhaustion degrading instead of hanging (B9), and
//! pre-cancelled tokens.

use caduceus::infra::config::Config;
use caduceus::infra::error::{CaduceusError, CaduceusResult};
use caduceus::llm::client::ChatClient;
use caduceus::llm::types::{ChatRequest, ChatResponse, ToolCall};
use caduceus::repo::mirror::BareMirror;
use caduceus::review::engine::prep::{build_prep, PrepBundle, PrepInputs};
use caduceus::review::engine::r#loop::LoopBudgets;
use caduceus::review::engine::tools::RepoTools;
use caduceus::review::engine::{run_engine, EngineInputs};
use caduceus::review::{RepositoryId, ReviewTarget};
use caduceus::worktree::GitRunner;
#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::tempdir;
use std::collections::VecDeque;
use std::path::Path;
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

fn run_command(cmd: &mut Command) {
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

#[derive(Debug, Default)]
struct FakeClient {
    queue: Mutex<VecDeque<ChatResponse>>,
    requests: Mutex<Vec<ChatRequest>>,
}

impl FakeClient {
    fn new(responses: Vec<ChatResponse>) -> Self {
        Self {
            queue: Mutex::new(responses.into()),
            requests: Mutex::new(Vec::new()),
        }
    }
}

impl ChatClient for FakeClient {
    fn complete(
        &self,
        request: ChatRequest,
        _cancel: Option<tokio_util::sync::CancellationToken>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = CaduceusResult<ChatResponse>> + Send + '_>,
    > {
        self.requests.lock().expect("lock").push(request);
        let response = self
            .queue
            .lock()
            .expect("lock")
            .pop_front()
            .expect("FakeClient queue exhausted: test under-queued its responses");
        Box::pin(async move { Ok(response) })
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

fn tool_response(id: &str, name: &str, arguments: &str) -> ChatResponse {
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
    let work = root.join("work");
    std::fs::create_dir_all(work.join("src")).expect("mkdir src");
    run_command(
        Command::new("git")
            .current_dir(&work)
            .args(["init", "-q", "-b", "main"]),
    );
    std::fs::write(work.join("src/main.rs"), "fn main() {}\n").expect("write base");
    let base = commit_all(&work, "base");
    std::fs::write(
        work.join("src/main.rs"),
        "fn main() {\n    println!(\"world\");\n}\n",
    )
    .expect("write head");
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
            pr_title: "Loop test PR",
            pr_body: "",
            discussion: "",
            prior_findings: Vec::new(),
            cancel: None,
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
        cancel: None,
        use_tools: true,
        budgets,
        started_at: None,
        finished_at: None,
    }
}

const FINDING_JSON: &str = r#"{"findings":[{"severity":"warning","category":"correctness","confidence":80,"title":"loud print","body":"println in library code","path":"src/main.rs","line":2,"line_end":2,"symbol":null,"evidence":[{"path":"src/main.rs","line_start":2,"line_end":2}],"repro":null,"remediation":null}]}"#;

#[tokio::test]
async fn tool_round_then_findings_completes_clean() {
    let root = tempdir("loop-tools");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::new(vec![
        tool_response("c1", "read_file", r#"{"path":"src/main.rs"}"#),
        json_response(FINDING_JSON),
    ]);

    let result = run_engine(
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
    let second = &requests[1];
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
    let client = FakeClient::new(vec![
        tool_response("c1", "read_file", "not json at all"),
        json_response(r#"{"findings":[]}"#),
    ]);

    let result = run_engine(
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
    let err_text = requests[1]
        .messages
        .iter()
        .filter_map(|m| m.content.as_deref())
        .find(|c| c.contains("invalid arguments"))
        .expect("per-call error fed back");
    assert!(
        err_text.contains("read_file"),
        "error names tool: {err_text}"
    );
}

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
    let client = FakeClient::new(vec![two_calls, json_response(FINDING_JSON)]);
    let budgets = LoopBudgets {
        max_calls: 1,
        ..LoopBudgets::default()
    };

    let result = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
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
}

#[tokio::test]
async fn round_budget_exhaustion_still_emits_final_findings() {
    let root = tempdir("loop-rounds");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::new(vec![
        tool_response("c1", "search", r#"{"pattern":"println"}"#),
        json_response(FINDING_JSON),
    ]);
    let budgets = LoopBudgets {
        max_rounds: 1,
        ..LoopBudgets::default()
    };

    let result = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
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
async fn past_deadline_degrades_without_calling() {
    let root = tempdir("loop-deadline");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::new(vec![json_response(FINDING_JSON)]);
    let budgets = LoopBudgets {
        deadline: Some(Instant::now() - Duration::from_secs(1)),
        ..LoopBudgets::default()
    };

    let result = run_engine(&client, &prep, &h.tools, &inputs(&h.cfg, budgets))
        .await
        .expect("deadline degrades instead of hanging");
    let review = result.review.expect("review");
    assert!(
        review.summary.contains("Incomplete review"),
        "summary: {}",
        review.summary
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
    let client = FakeClient::new(vec![json_response(FINDING_JSON)]);
    let token = CancellationToken::new();
    token.cancel();
    let mut inp = inputs(&h.cfg, LoopBudgets::default());
    inp.cancel = Some(token);

    let err = run_engine(&client, &prep, &h.tools, &inp)
        .await
        .expect_err("cancelled run errors");
    assert!(matches!(err, CaduceusError::Cancelled), "err: {err:?}");
}
