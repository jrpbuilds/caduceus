//! H0-TAP ordered lab call taps:
//! every executed tool call in a lab finder run records
//! `(lane, round, tool, path argument, duration ms)` in call
//! (serve) order at the loop's serve point, so lab executions
//! reconstruct the serial `Σ` wall, per-round batch sizes,
//! and joint batch×duration samples.
//!
//! Mechanics evidence only: taps measure lab executions over
//! the delay seam (`ToolExecutor` fakes with scripted
//! delays/gates). They never enter `FinderLoopStats` or the
//! capture record and never feed a production gate —
//! production gate evidence still comes from capture
//! timing echoes. Every consumer surface in this file
//! (`batch_distribution`) carries the mechanics label.
//!
//! Pins:
//! - ordered rows for every execution, serial and batched,
//!   with `Σ` taps == echoed `tool_exec_ms` (exact: the same
//!   measured durations feed both) and per-round `Σ − max`
//!   == echoed `batch_saving_ms` (exact);
//! - serial-wall reconstruction against an untapped control
//!   run of the same script (band pin over scripted delays);
//! - leakage pin: tap order is call order, not completion
//!   order (reverse-completion gated batch), and a
//!   prefix-only predictor over taps never uses a future tap
//!   (known-future-read fixture);
//! - one shared sink across concurrent lanes preserves
//!   per-lane call order.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use caduceus::infra::config::Config;
use caduceus::llm::types::{ChatResponse, ToolCall};
use caduceus::repo::mirror::BareMirror;
use caduceus::review::engine::finder::{FinderInputs, FinderOutcome};
use caduceus::review::engine::lanes::{LaneDef, LANES};
use caduceus::review::engine::prep::{build_prep, PrepBundle, PrepInputs};
use caduceus::review::engine::r#loop::{
    new_lab_tap_sink, run_finder_loop_with, LabCallTap, LabTapSink, LegWeights, LoopBudgets,
};
use caduceus::review::engine::tool_exec::{BatchContext, ToolExecutor};
use caduceus::review::engine::tools::{RepoTools, ToolResult};
use caduceus::review::engine::LaneFailure;
use caduceus::review::{RepositoryId, ReviewTarget};
use caduceus::worktree::GitRunner;
use serde_json::Value;
use tokio::sync::{Barrier, Notify, Semaphore};

#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::{tempdir, FakeClient};

// ---------------------------------------------------------------------------
// Slim git harness (mirrors the engine-loop home's shape): a
// one-file base→head change behind a bare mirror + prep. Tool
// executions never touch `RepoTools` — the delayed executor
// below replaces them — but prep and the tool schemas are the
// production assemblies.
// ---------------------------------------------------------------------------

fn run_command(cmd: &mut Command) {
    cmd.env_remove("GIT_CONFIG_GLOBAL")
        .env_remove("GIT_CONFIG_SYSTEM")
        .env_remove("GIT_CONFIG_COUNT")
        .env_remove("GIT_CONFIG_KEY_0")
        .env_remove("GIT_CONFIG_KEY_1")
        .env_remove("GIT_CONFIG_VALUE_0")
        .env_remove("GIT_CONFIG_VALUE_1");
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
        "--allow-empty",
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

struct Harness {
    cfg: Config,
    runner: GitRunner,
    mirror: BareMirror,
    tools: RepoTools,
    target: ReviewTarget,
}

async fn harness(root: &Path) -> Harness {
    let work = root.join("work");
    let src: PathBuf = work.join("src");
    std::fs::create_dir_all(&src).expect("mkdir src");
    run_command(
        Command::new("git")
            .current_dir(&work)
            .args(["init", "-q", "-b", "main"]),
    );
    std::fs::write(src.join("main.rs"), "fn main() {}\n").expect("write base");
    let base = commit_all(&work, "base");
    std::fs::write(
        src.join("main.rs"),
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
            pr_title: "Lab taps test PR",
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

// ---------------------------------------------------------------------------
// Scripted replies + delay-seam executor (the delay seam,
// test-side): per-(tool, principal-arg) delays and `Notify`
// gates, execution counts, and a completion-order log so pins
// can prove tap order is call order, not completion order.
// ---------------------------------------------------------------------------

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

fn empty_finder() -> ChatResponse {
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

/// Principal argument per tool (test mirror of the loop's tap
/// extraction): `path` for read_file/file_diff, `pattern` for
/// search, `prefix` for list_files.
fn principal_arg(tool: &str, args: &Value) -> String {
    let key = match tool {
        "search" => "pattern",
        "list_files" => "prefix",
        _ => "path",
    };
    args.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

struct Script {
    text: String,
    delay: Duration,
    gate: Option<Arc<Notify>>,
}

type ToolKey = (String, String);

#[derive(Default)]
struct DelayedExecutor {
    scripts: HashMap<ToolKey, Script>,
    executions: Mutex<HashMap<ToolKey, usize>>,
    completion_order: Mutex<Vec<String>>,
    batches: HashMap<String, Arc<Barrier>>,
    windows: Mutex<HashMap<ToolKey, (Instant, Instant)>>,
}

impl DelayedExecutor {
    fn new() -> Self {
        Self::default()
    }

    fn script(&mut self, tool: &str, principal: &str, text: &str, delay_ms: u64) {
        self.scripts.insert(
            (tool.to_string(), principal.to_string()),
            Script {
                text: text.to_string(),
                delay: Duration::from_millis(delay_ms),
                gate: None,
            },
        );
    }

    fn script_gate(&mut self, tool: &str, principal: &str, text: &str) -> Arc<Notify> {
        let gate = Arc::new(Notify::new());
        self.scripts.insert(
            (tool.to_string(), principal.to_string()),
            Script {
                text: text.to_string(),
                delay: Duration::ZERO,
                gate: Some(Arc::clone(&gate)),
            },
        );
        gate
    }

    fn require_overlap(&mut self, paths: &[&str]) {
        let barrier = Arc::new(Barrier::new(paths.len()));
        for path in paths {
            self.batches
                .insert((*path).to_string(), Arc::clone(&barrier));
        }
    }

    fn total_executions(&self) -> usize {
        self.executions
            .lock()
            .expect("executions lock")
            .values()
            .sum()
    }

    fn completions(&self) -> Vec<String> {
        self.completion_order
            .lock()
            .expect("completion lock")
            .clone()
    }
}

impl ToolExecutor for DelayedExecutor {
    fn execute<'a>(
        &'a self,
        call: &'a ToolCall,
        args: &'a Value,
    ) -> Pin<Box<dyn Future<Output = Result<ToolResult, String>> + Send + 'a>> {
        Box::pin(async move {
            let key = (call.name.clone(), principal_arg(&call.name, args));
            {
                let mut executions = self.executions.lock().expect("executions lock");
                *executions.entry(key.clone()).or_insert(0) += 1;
            }
            let (text, delay, gate) = match self.scripts.get(&key) {
                Some(script) => (script.text.clone(), script.delay, script.gate.clone()),
                None => (format!("ran {} {}", key.0, key.1), Duration::ZERO, None),
            };
            let batch = self.batches.get(&key.1);
            let started = Instant::now();
            if let Some(barrier) = batch {
                barrier.wait().await;
            }
            if let Some(gate) = gate {
                gate.notified().await;
            }
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            if batch.is_some() {
                self.windows
                    .lock()
                    .expect("windows")
                    .insert(key.clone(), (started, Instant::now()));
            }
            self.completion_order
                .lock()
                .expect("completion lock")
                .push(key.1);
            Ok(ToolResult {
                text,
                truncated: false,
            })
        })
    }
}

async fn wait_executions(fake: &DelayedExecutor, count: usize) {
    for _ in 0..4000 {
        if fake.total_executions() >= count {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("executor never reached {count} executions");
}

async fn wait_completions(fake: &DelayedExecutor, count: usize) {
    for _ in 0..4000 {
        if fake.completions().len() >= count {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("executor never reached {count} completions");
}

// ---------------------------------------------------------------------------
// Loop driver + tap analysis surface (the tap consumers).
// ---------------------------------------------------------------------------

fn lab_budgets(tool_batching: bool) -> LoopBudgets {
    let mut budgets = LoopBudgets::tiered(1, 10);
    budgets.max_rounds = 4;
    budgets.max_tokens = 0;
    budgets.tool_batching = tool_batching;
    budgets
}

#[allow(clippy::result_large_err)]
#[allow(clippy::too_many_arguments)]
async fn run_lane(
    h: &Harness,
    prep: &PrepBundle,
    client: &FakeClient,
    lane: &'static LaneDef,
    lane_index: usize,
    executor: Arc<DelayedExecutor>,
    budgets: LoopBudgets,
    batch_width: usize,
    sink: Option<LabTapSink>,
) -> Result<FinderOutcome, LaneFailure> {
    let finder_inputs = FinderInputs {
        voice_cfg: &h.cfg,
        secret: None,
        cancel: None,
        instruction: None,
        deadline: budgets.deadline,
        leg_weights: LegWeights::FACE,
    };
    let batch = budgets.tool_batching.then(|| BatchContext {
        executor: Arc::clone(&executor),
        sema: Arc::new(Semaphore::new(batch_width.max(1))),
    });
    run_finder_loop_with(
        client,
        "fake-model",
        prep,
        &h.tools,
        &finder_inputs,
        budgets,
        false,
        lane,
        lane_index,
        None,
        executor.as_ref(),
        batch.as_ref(),
        sink.as_ref(),
    )
    .await
}

fn loop_stats(outcome: &FinderOutcome) -> caduceus::review::engine::finder::FinderLoopStats {
    outcome
        .loop_stats
        .clone()
        .expect("loop lane stamps loop stats")
}

fn snapshot(sink: &LabTapSink) -> Vec<LabCallTap> {
    sink.lock().expect("tap sink lock").clone()
}

/// Serial wall reconstruction: saturating `Σ` of tap
/// durations — what serial execution of the same calls would
/// have paid in tool time.
fn serial_wall_ms(taps: &[LabCallTap]) -> u64 {
    taps.iter()
        .fold(0u64, |acc, tap| acc.saturating_add(tap.duration_ms))
}

/// Observed batch size per `(lane, round)` group.
fn batch_sizes(taps: &[LabCallTap]) -> BTreeMap<(String, u32), usize> {
    let mut sizes: BTreeMap<(String, u32), usize> = BTreeMap::new();
    for tap in taps {
        *sizes.entry((tap.lane.clone(), tap.round)).or_insert(0) += 1;
    }
    sizes
}

/// Every batch-distribution consumer output carries this
/// label: tap-derived batch shape is lab
/// mechanics, never production evidence.
const LAB_MECHANICS_NOTE: &str =
    "lab mechanics only: tap rows measure lab executions, never production gate evidence";

struct LabeledBatchDistribution {
    note: &'static str,
    /// Batch size → number of `(lane, round)` groups.
    histogram: BTreeMap<usize, usize>,
}

fn batch_distribution(taps: &[LabCallTap]) -> LabeledBatchDistribution {
    let mut histogram: BTreeMap<usize, usize> = BTreeMap::new();
    for size in batch_sizes(taps).values() {
        *histogram.entry(*size).or_insert(0) += 1;
    }
    LabeledBatchDistribution {
        note: LAB_MECHANICS_NOTE,
        histogram,
    }
}

/// Exact-path per-round saving reconstructed from taps alone:
/// `Σ (Σ − max)` over `(lane, round)` groups. Must equal the
/// loop's echoed `batch_saving_ms` (same measured durations).
fn reconstructed_batch_saving_ms(taps: &[LabCallTap]) -> u64 {
    let mut groups: BTreeMap<(String, u32), Vec<u64>> = BTreeMap::new();
    for tap in taps {
        groups
            .entry((tap.lane.clone(), tap.round))
            .or_default()
            .push(tap.duration_ms);
    }
    let mut total = 0u64;
    for durations in groups.values() {
        let sum: u64 = durations
            .iter()
            .fold(0u64, |acc, value| acc.saturating_add(*value));
        let max = durations.iter().copied().max().unwrap_or(0);
        total = total.saturating_add(sum.saturating_sub(max));
    }
    total
}

/// Prefix-only predictor (prefetch-candidate shape): the
/// distinct principal arguments tapped at or before the
/// available prefix. Takes only the prefix slice, so a future
/// tap cannot influence an earlier prediction by construction.
fn predict_seen_paths(prefix: &[LabCallTap]) -> BTreeSet<String> {
    prefix
        .iter()
        .filter_map(|tap| tap.path_arg.clone())
        .collect()
}

// ---------------------------------------------------------------------------
// T1: serial ordered rows + untapped-control reconstruction.
// ---------------------------------------------------------------------------

fn t1_executor() -> DelayedExecutor {
    let mut fake = DelayedExecutor::new();
    fake.script("read_file", "a.txt", "alpha", 40);
    fake.script("read_file", "b.txt", "bravo", 50);
    fake.script("search", "needle", "hit", 30);
    fake.script("file_diff", "a.txt", "diff-alpha", 60);
    fake.script("list_files", "src", "listing", 20);
    fake
}

fn t1_responses() -> Vec<ChatResponse> {
    vec![
        tool_reply(&[
            ("c1", "read_file", r#"{"path":"a.txt"}"#),
            ("c2", "read_file", r#"{"path":"b.txt"}"#),
            ("c3", "search", r#"{"pattern":"needle"}"#),
        ]),
        tool_reply(&[
            ("c4", "file_diff", r#"{"path":"a.txt"}"#),
            ("c5", "list_files", r#"{"prefix":"src"}"#),
        ]),
        empty_finder(),
    ]
}

#[tokio::test]
async fn lab_taps_record_every_execution_in_call_order_serial() {
    let root = tempdir("labtaps-serial");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;
    let lane_id = LANES[0].id.to_string();

    let sink = new_lab_tap_sink();
    let client = FakeClient::laned(t1_responses(), Vec::new(), Vec::new(), Vec::new());
    let outcome = run_lane(
        &h,
        &prep,
        &client,
        &LANES[0],
        0,
        Arc::new(t1_executor()),
        lab_budgets(false),
        1,
        Some(Arc::clone(&sink)),
    )
    .await
    .expect("serial tapped lane");
    let stats = loop_stats(&outcome);
    assert_eq!(stats.executed_calls, 5);

    let taps = snapshot(&sink);
    let shape: Vec<(String, u32, String, Option<String>)> = taps
        .iter()
        .map(|tap| {
            (
                tap.lane.clone(),
                tap.round,
                tap.tool.clone(),
                tap.path_arg.clone(),
            )
        })
        .collect();
    assert_eq!(
        shape,
        vec![
            (
                lane_id.clone(),
                0,
                "read_file".to_string(),
                Some("a.txt".to_string())
            ),
            (
                lane_id.clone(),
                0,
                "read_file".to_string(),
                Some("b.txt".to_string())
            ),
            (
                lane_id.clone(),
                0,
                "search".to_string(),
                Some("needle".to_string())
            ),
            (
                lane_id.clone(),
                1,
                "file_diff".to_string(),
                Some("a.txt".to_string())
            ),
            (
                lane_id.clone(),
                1,
                "list_files".to_string(),
                Some("src".to_string())
            ),
        ],
        "taps must record every execution in call order with lane/round/tool/path"
    );

    // Sufficiency vs echoes (exact: same measured durations).
    assert_eq!(
        serial_wall_ms(&taps),
        stats.tool_exec_ms.expect("echoed tool exec ms"),
        "tap serial sum must reconstruct the echoed tool-exec total"
    );
    assert_eq!(
        reconstructed_batch_saving_ms(&taps),
        stats.batch_saving_ms.expect("echoed batch saving"),
        "tap per-round saving must reconstruct the echoed batch saving"
    );
    assert_eq!(stats.tool_rounds, 2);
    assert_eq!(batch_sizes(&taps).len(), 2);

    // Untapped control: same script, no sink. Both walls sit
    // in the scripted-delay band (200 ms of sleeps + overhead).
    let control_client = FakeClient::laned(t1_responses(), Vec::new(), Vec::new(), Vec::new());
    let control = run_lane(
        &h,
        &prep,
        &control_client,
        &LANES[0],
        0,
        Arc::new(t1_executor()),
        lab_budgets(false),
        1,
        None,
    )
    .await
    .expect("serial untapped lane");
    let control_ms = loop_stats(&control)
        .tool_exec_ms
        .expect("control tool exec ms");
    let scripted_sum_ms = 200u64;
    let tapped_ms = serial_wall_ms(&taps);
    assert!(
        tapped_ms >= scripted_sum_ms.saturating_sub(5) && tapped_ms < scripted_sum_ms + 500,
        "tapped serial wall {tapped_ms} outside scripted-delay band"
    );
    assert!(
        control_ms >= scripted_sum_ms.saturating_sub(5) && control_ms < scripted_sum_ms + 500,
        "untapped serial wall {control_ms} outside scripted-delay band"
    );
}

// ---------------------------------------------------------------------------
// T2: batched taps are call order, not completion order.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn lab_taps_call_order_not_completion_order_batched() {
    let root = tempdir("labtaps-order");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;

    let mut fake = DelayedExecutor::new();
    let gate_a = fake.script_gate("read_file", "a.txt", "alpha");
    let gate_b = fake.script_gate("read_file", "b.txt", "bravo");
    let gate_c = fake.script_gate("read_file", "c.txt", "charlie");
    let fake = Arc::new(fake);

    let specs = [
        ("c1", "read_file", r#"{"path":"a.txt"}"#),
        ("c2", "read_file", r#"{"path":"b.txt"}"#),
        ("c3", "read_file", r#"{"path":"c.txt"}"#),
    ];
    let client = Arc::new(FakeClient::laned(
        vec![tool_reply(&specs), empty_finder()],
        Vec::new(),
        Vec::new(),
        Vec::new(),
    ));
    let sink = new_lab_tap_sink();
    let task_fake = Arc::clone(&fake);
    let task_client = Arc::clone(&client);
    let task_sink = Arc::clone(&sink);
    let task = tokio::spawn(async move {
        let budgets = lab_budgets(true);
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
            Some(&task_sink),
        )
        .await
    });
    wait_executions(&fake, 3).await;
    // Release in reverse completion order: c, then b, then a.
    gate_c.notify_one();
    wait_completions(&fake, 1).await;
    gate_b.notify_one();
    wait_completions(&fake, 2).await;
    gate_a.notify_one();
    let outcome = task.await.expect("lane task").expect("batched lane");
    let stats = loop_stats(&outcome);
    assert_eq!(stats.executed_calls, 3);

    assert_eq!(
        fake.completions(),
        vec![
            "c.txt".to_string(),
            "b.txt".to_string(),
            "a.txt".to_string()
        ],
        "fixture must actually complete in reverse order"
    );
    let taps = snapshot(&sink);
    let tapped_paths: Vec<Option<String>> = taps.iter().map(|tap| tap.path_arg.clone()).collect();
    assert_eq!(
        tapped_paths,
        vec![
            Some("a.txt".to_string()),
            Some("b.txt".to_string()),
            Some("c.txt".to_string())
        ],
        "tap order must be call order, not completion order"
    );
    assert!(taps
        .iter()
        .all(|tap| tap.round == 0 && tap.tool == "read_file"));
    assert_eq!(
        serial_wall_ms(&taps),
        stats.tool_exec_ms.expect("echoed tool exec ms")
    );
    assert_eq!(
        reconstructed_batch_saving_ms(&taps),
        stats.batch_saving_ms.expect("echoed batch saving")
    );
}

// ---------------------------------------------------------------------------
// T3: multi-round batch distribution (labelled) + serial
// reconstruction under batching.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn lab_taps_batch_distribution_labelled_and_reconstructs_serial_wall() {
    let root = tempdir("labtaps-batch");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;

    let mut fake = DelayedExecutor::new();
    fake.script("read_file", "a.txt", "alpha", 60);
    fake.script("read_file", "b.txt", "bravo", 100);
    fake.script("read_file", "c.txt", "charlie", 140);
    fake.script("read_file", "d.txt", "delta", 80);
    fake.script("read_file", "e.txt", "echo", 120);

    let rounds: [&[&str]; 2] = [&["a.txt", "b.txt", "c.txt"], &["d.txt", "e.txt"]];
    for paths in rounds {
        fake.require_overlap(paths);
    }
    let fake = Arc::new(fake);
    let client = FakeClient::laned(
        vec![
            tool_reply(&[
                ("c1", "read_file", r#"{"path":"a.txt"}"#),
                ("c2", "read_file", r#"{"path":"b.txt"}"#),
                ("c3", "read_file", r#"{"path":"c.txt"}"#),
            ]),
            tool_reply(&[
                ("c4", "read_file", r#"{"path":"d.txt"}"#),
                ("c5", "read_file", r#"{"path":"e.txt"}"#),
            ]),
            empty_finder(),
        ],
        Vec::new(),
        Vec::new(),
        Vec::new(),
    );
    let sink = new_lab_tap_sink();
    let lane = run_lane(
        &h,
        &prep,
        &client,
        &LANES[0],
        0,
        Arc::clone(&fake),
        lab_budgets(true),
        3,
        Some(Arc::clone(&sink)),
    );
    let lane_start = Instant::now();
    let outcome = tokio::time::timeout(Duration::from_secs(10), lane)
        .await
        .map(|result| result.expect("batched lane"))
        .unwrap_or_else(|_| {
            panic!(
                "batched lane timed out with {} started and {} completed",
                fake.total_executions(),
                fake.completions().len()
            )
        });
    let lane_end = Instant::now();
    client.assert_exhausted();
    assert_eq!(client.request_count(), 3, "two tool rounds and final reply");
    assert_eq!(client.scripted_served_count(), 3, "no fallback replies");
    let stats = loop_stats(&outcome);
    assert_eq!(stats.executed_calls, 5);

    let taps = snapshot(&sink);
    assert_eq!(taps.len(), 5);
    let sizes = batch_sizes(&taps);
    assert_eq!(sizes.values().copied().collect::<Vec<_>>(), vec![3, 2]);

    let distribution = batch_distribution(&taps);
    assert_eq!(
        distribution.note, LAB_MECHANICS_NOTE,
        "batch-distribution output must be labelled lab mechanics"
    );
    assert!(
        distribution.note.contains("lab mechanics")
            && distribution.note.contains("never production gate evidence"),
        "mechanics label must state the production-evidence bar: {}",
        distribution.note
    );
    assert_eq!(
        distribution.histogram,
        BTreeMap::from([(2usize, 1usize), (3usize, 1usize)]),
        "one round of 3 and one round of 2"
    );

    // The production timer encloses the fake's interval and is itself inside the lane.
    // Script order identifies each call even when the tasks finish in a different order.
    let lane_ms = (lane_end - lane_start).as_millis();
    let windows = fake.windows.lock().expect("windows");
    assert_eq!(windows.len(), 5);
    let mut calls = taps.iter();
    let mut batched = Duration::ZERO;
    for (round, paths) in (0u32..).zip(rounds) {
        let mut first = lane_end;
        let mut last = lane_start;
        for &path in paths {
            let tap = calls.next().expect("missing scripted tap");
            assert_eq!(
                (
                    tap.lane.as_str(),
                    tap.round,
                    tap.tool.as_str(),
                    tap.path_arg.as_deref()
                ),
                (LANES[0].id, round, "read_file", Some(path)),
                "unexpected tap for {path}"
            );
            let key = ("read_file".to_string(), path.to_string());
            let &(start, end) = windows
                .get(&key)
                .unwrap_or_else(|| panic!("missing executor interval for {path}"));
            let inner_ms = (end - start).as_millis();
            assert!(
                (inner_ms..=lane_ms).contains(&u128::from(tap.duration_ms)),
                "{path} tap {} ms outside executor {inner_ms} ms to lane {lane_ms} ms",
                tap.duration_ms
            );
            first = first.min(start);
            last = last.max(end);
        }
        batched += last - first;
    }
    let reconstructed = serial_wall_ms(&taps);
    assert!(reconstructed >= 500 - 5, "serial sum below scripted delays");
    assert!(
        batched.as_millis() < u128::from(reconstructed),
        "overlapping tool rounds must beat serial execution"
    );
    assert_eq!(
        reconstructed_batch_saving_ms(&taps),
        stats.batch_saving_ms.expect("echoed batch saving"),
        "batch saving echo mismatch"
    );
    assert_eq!(
        reconstructed,
        stats.tool_exec_ms.expect("echoed tool exec ms"),
        "serial sum echo mismatch"
    );
    assert_eq!(stats.tool_rounds, 2);
}

// ---------------------------------------------------------------------------
// T4: leakage pin — prefix-only prediction never uses a
// future tap (known-future-read fixture).
// ---------------------------------------------------------------------------

#[tokio::test]
async fn lab_taps_leakage_prefix_only_prediction() {
    let root = tempdir("labtaps-leakage");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;

    let mut fake = DelayedExecutor::new();
    fake.script("read_file", "a.txt", "alpha", 10);
    fake.script("read_file", "b.txt", "bravo", 10);
    fake.script("read_file", "future.txt", "from-the-future", 10);

    let client = FakeClient::laned(
        vec![
            tool_reply(&[
                ("c1", "read_file", r#"{"path":"a.txt"}"#),
                ("c2", "read_file", r#"{"path":"b.txt"}"#),
            ]),
            tool_reply(&[("c3", "read_file", r#"{"path":"future.txt"}"#)]),
            empty_finder(),
        ],
        Vec::new(),
        Vec::new(),
        Vec::new(),
    );
    let sink = new_lab_tap_sink();
    let outcome = run_lane(
        &h,
        &prep,
        &client,
        &LANES[0],
        0,
        Arc::new(fake),
        lab_budgets(false),
        1,
        Some(Arc::clone(&sink)),
    )
    .await
    .expect("leakage lane");
    assert_eq!(loop_stats(&outcome).executed_calls, 3);

    let taps = snapshot(&sink);
    assert_eq!(taps.len(), 3);
    let future_idx = taps
        .iter()
        .position(|tap| tap.path_arg.as_deref() == Some("future.txt"))
        .expect("future read tapped");
    assert_eq!(taps[future_idx].round, 1, "future read lands in round 1");
    // Prefix-only predictions at t < future_idx must equal
    // an independent fold over taps[..=t] (the helper is
    // checked against the fold, never against itself on an
    // identical slice) and must not contain the future path.
    for t in 0..future_idx {
        let prefix_pred = predict_seen_paths(&taps[..=t]);
        let mut expected: BTreeSet<String> = BTreeSet::new();
        for tap in &taps[..=t] {
            if let Some(path) = &tap.path_arg {
                expected.insert(path.clone());
            }
        }
        assert_eq!(
            prefix_pred, expected,
            "prediction at tap {t} must fold exactly the taps at or before {t}"
        );
        assert!(
            !prefix_pred.contains("future.txt"),
            "prediction at tap {t} leaked the future read"
        );
    }
    // The fixture bites: predicting from the FULL stream
    // (the leak shape) does see the future read, so the
    // prefix assertions above can actually fail.
    assert!(
        predict_seen_paths(&taps).contains("future.txt"),
        "full-stream prediction sees the future read (fixture sensitivity)"
    );
    let at_one = predict_seen_paths(&taps[..=1]);
    assert_eq!(
        at_one,
        BTreeSet::from(["a.txt".to_string(), "b.txt".to_string()]),
        "predictor at round 0 sees exactly the round-0 reads"
    );
    assert!(
        predict_seen_paths(&taps).contains("future.txt"),
        "after its tap index the future read is legitimately visible"
    );
}

// ---------------------------------------------------------------------------
// T5: one shared sink across concurrent lanes preserves
// per-lane call order (lane field is load-bearing).
// ---------------------------------------------------------------------------

#[tokio::test]
async fn lab_taps_multi_lane_shared_sink_preserves_per_lane_order() {
    let root = tempdir("labtaps-lanes");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;

    let mut fake = DelayedExecutor::new();
    fake.script("read_file", "x.txt", "xray", 30);
    fake.script("read_file", "y.txt", "yankee", 30);
    fake.script("read_file", "p.txt", "papa", 30);
    fake.script("read_file", "q.txt", "quebec", 30);
    let fake = Arc::new(fake);

    let client = FakeClient::laned(
        vec![
            tool_reply(&[
                ("c1", "read_file", r#"{"path":"x.txt"}"#),
                ("c2", "read_file", r#"{"path":"y.txt"}"#),
            ]),
            empty_finder(),
        ],
        vec![
            tool_reply(&[
                ("c3", "read_file", r#"{"path":"p.txt"}"#),
                ("c4", "read_file", r#"{"path":"q.txt"}"#),
            ]),
            empty_finder(),
        ],
        Vec::new(),
        Vec::new(),
    );
    let sink = new_lab_tap_sink();
    let budgets = lab_budgets(true);
    let (first, second) = tokio::join!(
        run_lane(
            &h,
            &prep,
            &client,
            &LANES[0],
            0,
            Arc::clone(&fake),
            budgets,
            4,
            Some(Arc::clone(&sink)),
        ),
        run_lane(
            &h,
            &prep,
            &client,
            &LANES[1],
            1,
            Arc::clone(&fake),
            budgets,
            4,
            Some(Arc::clone(&sink)),
        ),
    );
    let first = first.expect("correctness lane");
    let second = second.expect("security lane");
    assert_eq!(loop_stats(&first).executed_calls, 2);
    assert_eq!(loop_stats(&second).executed_calls, 2);

    let taps = snapshot(&sink);
    assert_eq!(taps.len(), 4, "every execution tapped exactly once");
    let lane_paths = |lane_id: &str| -> Vec<String> {
        taps.iter()
            .filter(|tap| tap.lane == lane_id)
            .filter_map(|tap| tap.path_arg.clone())
            .collect()
    };
    assert_eq!(
        lane_paths(LANES[0].id),
        vec!["x.txt".to_string(), "y.txt".to_string()],
        "correctness-lane taps keep call order under a shared sink"
    );
    assert_eq!(
        lane_paths(LANES[1].id),
        vec!["p.txt".to_string(), "q.txt".to_string()],
        "security-lane taps keep call order under a shared sink"
    );
    assert!(taps.iter().all(|tap| tap.round == 0));
    let sizes = batch_sizes(&taps);
    assert_eq!(sizes.len(), 2);
    assert!(sizes.values().all(|size| *size == 2));
    // Per-lane serial sums still reconcile exactly with each
    // lane's echoed tool-exec total.
    for (outcome, lane) in [(&first, &LANES[0]), (&second, &LANES[1])] {
        let lane_taps: Vec<LabCallTap> = taps
            .iter()
            .filter(|tap| tap.lane == lane.id)
            .cloned()
            .collect();
        assert_eq!(
            serial_wall_ms(&lane_taps),
            loop_stats(outcome)
                .tool_exec_ms
                .expect("echoed tool exec ms"),
            "lane {} tap sum must reconstruct its echo",
            lane.id
        );
    }
}

// ---------------------------------------------------------------------------
// T6: executed-only set — a single-flight duplicate and an
// inline (malformed-arguments) error contribute no tap rows,
// and the sums still reconcile exactly with the echoes.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn lab_taps_duplicate_and_inline_error_emit_no_row() {
    let root = tempdir("labtaps-executed-only");
    let h = harness(&root).await;
    let prep = prep_for(&h).await;

    let mut fake = DelayedExecutor::new();
    fake.script("read_file", "a.txt", "alpha", 30);
    fake.script("read_file", "b.txt", "bravo", 50);

    let client = FakeClient::laned(
        vec![
            tool_reply(&[
                ("c1", "read_file", r#"{"path":"a.txt"}"#),
                // Single-flight duplicate of c1: shares the
                // leader's execution, never executes itself.
                ("c2", "read_file", r#"{"path":"a.txt"}"#),
                ("c3", "read_file", r#"{"path":"b.txt"}"#),
                // Malformed arguments (non-object): inline
                // error, the executor is never invoked.
                ("c4", "read_file", "[1,2,3]"),
            ]),
            empty_finder(),
        ],
        Vec::new(),
        Vec::new(),
        Vec::new(),
    );
    let sink = new_lab_tap_sink();
    let outcome = run_lane(
        &h,
        &prep,
        &client,
        &LANES[0],
        0,
        Arc::new(fake),
        lab_budgets(true),
        3,
        Some(Arc::clone(&sink)),
    )
    .await
    .expect("executed-only lane");
    let stats = loop_stats(&outcome);
    // `executed_calls` counts leaders + inline resolutions
    // (the duplicate is the only non-counting disposition);
    // taps exist only for launched leaders (exec_ms-bearing),
    // so the tap set is strictly the executed-with-duration set.
    assert_eq!(
        stats.executed_calls, 3,
        "leaders + inline error count; the duplicate does not"
    );

    let taps = snapshot(&sink);
    let tapped_paths: Vec<Option<String>> = taps.iter().map(|tap| tap.path_arg.clone()).collect();
    assert_eq!(
        tapped_paths,
        vec![Some("a.txt".to_string()), Some("b.txt".to_string())],
        "duplicate and inline-error calls emit no tap row"
    );
    assert_eq!(
        serial_wall_ms(&taps),
        stats.tool_exec_ms.expect("echoed tool exec ms"),
        "tap sum reconciles with the echo on the executed-only set"
    );
    assert_eq!(
        reconstructed_batch_saving_ms(&taps),
        stats.batch_saving_ms.expect("echoed batch saving")
    );
}
