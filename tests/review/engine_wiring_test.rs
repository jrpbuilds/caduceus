//! Wiring pins: `run_engine` stage
//! entry, verifier+gate composition, usage stage-join, degraded
//! join, capture recompute, and the stamp arms.
//! Every assert message is static text by repo rule.

use caduceus::config::GateMode;
use caduceus::infra::config::Config;
use caduceus::infra::error::CaduceusError;
use caduceus::llm::types::ChatResponse;
use caduceus::repo::mirror::BareMirror;
use caduceus::review::engine::capture::{CaptureCluster, CaptureRow};
use caduceus::review::engine::prep::{build_prep, PrepInputs};
use caduceus::review::engine::synth::{build_summary, CoverageReport};
use caduceus::review::engine::tools::RepoTools;
use caduceus::review::engine::{run_engine, EngineInputs};
use caduceus::review::gate::{
    apply_decision, gate, GateErrorClass, GateEvidence, GateInput, PreGate, VerifierHalf,
    PRODUCTION_BANDS,
};
use caduceus::review::{
    is_provisional, rubric_stratum, validate_review_result, Category, Finding, GateStratum,
    RepositoryId, ReviewResult, ReviewTarget, RubricStratum, Severity, TokenUsage, Verdict,
    VerifierOutcome,
};
use caduceus::worktree::GitRunner;
#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::tempdir;
use fixtures::{tool_response, FakeClient, FakeStep as Step};
use std::path::Path;
use std::process::Command;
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

fn resp(body: &str, model: &str) -> ChatResponse {
    resp_usage(body, model, Some((10, 5, 15)))
}

fn resp_usage(body: &str, model: &str, usage: Option<(u64, u64, u64)>) -> ChatResponse {
    ChatResponse {
        content: Some(body.to_string()),
        tool_calls: Vec::new(),
        raw_message: None,
        usage: usage.map(|(prompt, completion, total)| TokenUsage {
            prompt_tokens: Some(prompt),
            completion_tokens: Some(completion),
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
        model: model.to_string(),
        finish_reason: Some("stop".to_string()),
        http_attempts: 0,
        retry_sleep_ms: 0,
    }
}

fn item(severity: &str, category: &str, confidence: u32, title: &str, line: u32) -> String {
    format!(
        "{{\"severity\":\"{severity}\",\"category\":\"{category}\",\"confidence\":{confidence},\
         \"title\":\"{title}\",\"body\":\"body of {title}\",\"path\":\"src/main.rs\",\
         \"line\":{line},\"line_end\":{line},\"symbol\":null,\
         \"evidence\":[{{\"path\":\"src/main.rs\",\"line_start\":{line},\"line_end\":{line}}}],\
         \"repro\":null,\"remediation\":null}}"
    )
}

fn findings_body(items: &[String]) -> String {
    format!("{{\"findings\":[{}]}}", items.join(","))
}

fn verifier_body(verdict: &str, confidence: u32, rationale: &str, agrees: bool) -> String {
    format!(
        "{{\"verdict\":\"{verdict}\",\"confidence\":{confidence},\"rationale\":\"{rationale}\",\"category_agrees\":{agrees}}}"
    )
}

async fn http_error() -> CaduceusError {
    let err = reqwest::Client::new()
        .get("http://127.0.0.1:1/")
        .send()
        .await
        .expect_err("loopback port refuses");
    CaduceusError::Http(err)
}

struct Harness {
    cfg: Config,
    runner: GitRunner,
    mirror: BareMirror,
    tools: RepoTools,
    target: ReviewTarget,
}

async fn harness(root: &Path, marker: bool) -> Harness {
    let extra_main = if marker {
        "<<<<<<< HEAD\n    println!(\"world\");\n=======\n    println!(\"mars\");\n>>>>>>> branch\n"
    } else {
        ""
    };
    harness_files(root, extra_main, &[]).await
}

async fn harness_files(root: &Path, extra_main: &str, extras: &[(&str, &str)]) -> Harness {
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
    for n in 2..=59u32 {
        head_content.push_str(&format!("    println!(\"line-{n}\");\n"));
    }
    head_content.push_str(extra_main);
    head_content.push_str("}\n");
    std::fs::write(work.join("src/main.rs"), head_content).expect("write head");
    for (path, content) in extras {
        let full = work.join(path);
        if let Some(parent) = full.parent() {
            std::fs::create_dir_all(parent).expect("mkdir extra parent");
        }
        std::fs::write(&full, content).expect("write extra file");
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
            pr_title: "Wiring test PR",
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

fn base_inputs(cfg: &Config) -> EngineInputs<'_> {
    EngineInputs {
        voice_cfg: cfg,
        secret: None,
        instruction: None,
        model: "fake-model".to_string(),
        verifier_model: "configured-verifier".to_string(),
        cancel: None,
        use_tools: false,
        budgets: caduceus::review::engine::r#loop::LoopBudgets::default(),
        coverage_nudge_prototype: false,
        started_at: None,
        finished_at: None,
        prep_timings: None,
    }
}

fn rows(result: &ReviewResult) -> &Vec<Finding> {
    &result.review.as_ref().expect("review present").findings
}

fn assert_invariant(result: &ReviewResult) {
    assert_eq!(
        result.meta.rubric_version.is_some(),
        result.meta.gate_ran,
        "rubric stamp iff gate entered"
    );
    assert!(
        validate_review_result(result).is_ok(),
        "whole document validates"
    );
}

/// The six stamp arms over wired `run_engine` runs.
#[tokio::test]
async fn a9_rubric_stamp_iff_gate_entered() {
    // Arm 1 · entered + verified.
    {
        let root = tempdir("a9-arm1");
        let h = harness(&root, false).await;
        let prep = prep_for(&h).await;
        let finder = findings_body(&[item("blocking", "security", 90, "hardcoded secret", 2)]);
        let client = FakeClient::laned_steps(
            vec![],
            vec![Step::Ok(resp(&finder, "finder-model"))],
            vec![],
            vec![Step::Ok(resp(
                &verifier_body("confirmed", 95, "Confirmed by reread.", true),
                "verifier-model",
            ))],
        );
        let (result, _capture) = run_engine(&client, &prep, &h.tools, &base_inputs(&h.cfg))
            .await
            .expect("arm1 run");
        assert_invariant(&result);
        assert!(result.meta.gate_ran, "arm1 gate ran");
        assert_eq!(result.meta.rubric_version, Some(1), "arm1 rubric stamped");
        assert_eq!(
            result.meta.verifier_model,
            Some("verifier-model".to_string()),
            "arm1 verifier stamp from response"
        );
        assert_eq!(
            result.meta.engine_version, "caduceus-engine-3",
            "arm1 engine v3"
        );
        assert_eq!(rows(&result).len(), 1, "arm1 one row");
        assert_eq!(
            rows(&result)[0].gate,
            Some(GateStratum::Gated),
            "arm1 gated row"
        );
        assert_eq!(
            rubric_stratum(&result.meta, rows(&result)),
            RubricStratum::Version(1),
            "arm1 stratum"
        );
        assert!(
            !is_provisional(&result.meta, rows(&result)),
            "arm1 not provisional"
        );
    }
    // Arm 2 · entered + empty.
    {
        let root = tempdir("a9-arm2");
        let h = harness(&root, false).await;
        let prep = prep_for(&h).await;
        let client = FakeClient::laned_steps(vec![], vec![], vec![], vec![]);
        let (result, _capture) = run_engine(&client, &prep, &h.tools, &base_inputs(&h.cfg))
            .await
            .expect("arm2 run");
        assert_invariant(&result);
        assert!(result.meta.gate_ran, "arm2 gate entered over empty");
        assert_eq!(result.meta.rubric_version, Some(1), "arm2 rubric stamped");
        assert_eq!(result.meta.verifier_model, None, "arm2 no verifier call");
        assert!(rows(&result).is_empty(), "arm2 no rows");
        assert_eq!(
            rubric_stratum(&result.meta, rows(&result)),
            RubricStratum::Version(1),
            "arm2 stratum"
        );
        assert!(
            !is_provisional(&result.meta, rows(&result)),
            "arm2 not provisional"
        );
    }
    // Arm 3 · entered + static-only.
    {
        let root = tempdir("a9-arm3");
        let h = harness(&root, true).await;
        let prep = prep_for(&h).await;
        let client = FakeClient::laned_steps(vec![], vec![], vec![], vec![]);
        let (result, _capture) = run_engine(&client, &prep, &h.tools, &base_inputs(&h.cfg))
            .await
            .expect("arm3 run");
        assert_invariant(&result);
        assert!(result.meta.gate_ran, "arm3 gate entered");
        assert_eq!(result.meta.rubric_version, Some(1), "arm3 rubric stamped");
        assert_eq!(result.meta.verifier_model, None, "arm3 no verifier call");
        assert_eq!(rows(&result).len(), 1, "arm3 static row only");
        assert_eq!(
            rows(&result)[0].gate,
            Some(GateStratum::StaticExempt),
            "arm3 static row"
        );
        assert_eq!(
            rubric_stratum(&result.meta, rows(&result)),
            RubricStratum::Version(1),
            "arm3 stratum"
        );
        assert!(
            !is_provisional(&result.meta, rows(&result)),
            "arm3 not provisional"
        );
    }
    // Arm 4 · pre-entry abort: the deadline expires during
    // finder evidence resolution (58 candidates × subprocess
    // mirror reads), so captures survive but the stage-entry
    // check finds the deadline passed.
    {
        let root = tempdir("a9-arm4");
        let h = harness(&root, false).await;
        let prep = prep_for(&h).await;
        let items: Vec<String> = (2..=59u32)
            .map(|line| {
                item(
                    "warning",
                    "correctness",
                    80,
                    &format!("finding-{line}"),
                    line,
                )
            })
            .collect();
        let client = FakeClient::laned_steps(
            vec![Step::Ok(resp(&findings_body(&items), "finder-model"))],
            vec![],
            vec![],
            vec![],
        );
        let mut inputs = base_inputs(&h.cfg);
        inputs.budgets.deadline = Some(Instant::now() + Duration::from_millis(30));
        let (result, capture) = run_engine(&client, &prep, &h.tools, &inputs)
            .await
            .expect("arm4 run");
        assert_invariant(&result);
        assert!(!result.meta.gate_ran, "arm4 gate never entered");
        assert_eq!(result.meta.rubric_version, None, "arm4 rubric unstamped");
        assert_eq!(result.meta.verifier_model, None, "arm4 no verifier call");
        assert!(
            !rows(&result).is_empty(),
            "arm4 survived rows persist gate-off"
        );
        assert!(
            rows(&result)
                .iter()
                .all(|r| r.gate == Some(GateStratum::GateOff)),
            "arm4 rows are gate-off pass-through"
        );
        assert_eq!(
            rubric_stratum(&result.meta, rows(&result)),
            RubricStratum::Unstamped,
            "arm4 stratum"
        );
        assert!(
            is_provisional(&result.meta, rows(&result)),
            "arm4 provisional"
        );
        assert!(!capture.gate_ran, "arm4 capture echoes gate_ran false");
        assert!(
            capture
                .clusters
                .iter()
                .all(|c| c.representative.gate_stratum == Some(GateStratum::GateOff)),
            "arm4 capture rows gate-off"
        );
        // GateOff identity: persisted severity/confidence equal
        // the capture's pre-gate effective/finder values.
        for row in rows(&result) {
            let cap = capture
                .clusters
                .iter()
                .map(|c| &c.representative)
                .find(|r| r.finding_id == row.id)
                .expect("capture row for blob row");
            assert_eq!(
                row.severity, cap.effective_severity,
                "arm4 severity identity"
            );
            assert_eq!(
                row.confidence, cap.finder_confidence,
                "arm4 confidence identity"
            );
        }
    }
    // Arm 5 · mid-batch exhaustion (GR1 rides here too: the
    // Gated prefix validates inside the entered run).
    {
        let (result, capture) = arm5_run(Exhaustion::Deadline, None).await;
        assert_invariant(&result);
        assert!(result.meta.gate_ran, "arm5 gate entered");
        assert_eq!(
            result.meta.rubric_version,
            Some(1),
            "arm5 rubric stamped at entry"
        );
        assert_eq!(rows(&result).len(), 2, "arm5 both rows persist");
        let gated = rows(&result)
            .iter()
            .filter(|r| r.gate == Some(GateStratum::Gated))
            .count();
        let err_rows: Vec<&Finding> = rows(&result)
            .iter()
            .filter(|r| r.gate == Some(GateStratum::VerifierError))
            .collect();
        assert_eq!(gated, 1, "arm5 verified prefix gated");
        assert_eq!(err_rows.len(), 1, "arm5 remainder verifier-error");
        assert_eq!(
            err_rows[0].severity,
            Severity::Warning,
            "arm5 remainder capped"
        );
        assert!(
            is_provisional(&result.meta, rows(&result)),
            "arm5 provisional"
        );
        assert!(
            capture
                .clusters
                .iter()
                .any(|c| c.representative.verifier_error.as_deref()
                    == Some("verifier_error:budget_exhausted")),
            "arm5 capture budget-exhausted remainder"
        );
    }
    // Arm 6 · cancel pre-set: Err, no document.
    {
        let root = tempdir("a9-arm6");
        let h = harness(&root, false).await;
        let prep = prep_for(&h).await;
        let finder = findings_body(&[item("blocking", "security", 90, "hardcoded secret", 2)]);
        let client = FakeClient::laned_steps(
            vec![],
            vec![Step::Ok(resp(&finder, "finder-model"))],
            vec![],
            vec![],
        );
        let token = tokio_util::sync::CancellationToken::new();
        token.cancel();
        let mut inputs = base_inputs(&h.cfg);
        inputs.cancel = Some(token);
        let err = run_engine(&client, &prep, &h.tools, &inputs)
            .await
            .expect_err("arm6 cancelled run errors");
        assert!(
            matches!(err, CaduceusError::Cancelled),
            "arm6 cancellation surfaces as Cancelled"
        );
    }
}

enum Exhaustion {
    Deadline,
    Tokens,
}

async fn arm5_run(
    exhaustion: Exhaustion,
    secret: Option<String>,
) -> (
    ReviewResult,
    caduceus::review::engine::capture::CaptureRecord,
) {
    let root = tempdir("arm5-shape");
    let h = harness(&root, false).await;
    let prep = prep_for(&h).await;
    let finder = findings_body(&[
        item("blocking", "correctness", 90, "first finding", 2),
        item("blocking", "correctness", 85, "second finding", 20),
    ]);
    let reply = resp(
        &verifier_body("confirmed", 95, "Confirmed by reread.", true),
        "verifier-model",
    );
    let mut inputs = base_inputs(&h.cfg);
    inputs.secret = secret;
    let step = match exhaustion {
        Exhaustion::Deadline => {
            inputs.budgets.deadline = Some(Instant::now() + Duration::from_millis(200));
            Step::SleepOk(400, reply)
        }
        Exhaustion::Tokens => {
            // Finder spend 15 fits the pooled 21. The first verifier adds 15, crossing
            // both the verifier cap (15 + 7) and the pre-synthesis cap (4 × 7).
            inputs.budgets.max_tokens = 7;
            Step::Ok(reply)
        }
    };
    let client = FakeClient::laned_steps(
        vec![Step::Ok(resp(&finder, "finder-model"))],
        vec![],
        vec![],
        vec![step],
    );
    let run = run_engine(&client, &prep, &h.tools, &inputs)
        .await
        .expect("arm5 shape run");
    client.assert_exhausted();
    assert_eq!(client.request_count(), 4, "three finders and one verifier");
    run
}

#[tokio::test]
async fn vm1_last_completed_model_wins() {
    let root = tempdir("vm1");
    let h = harness(&root, false).await;
    let prep = prep_for(&h).await;
    let correctness_finder =
        findings_body(&[item("blocking", "correctness", 90, "first finding", 2)]);
    let security_finder = findings_body(&[item("blocking", "security", 85, "second finding", 20)]);
    let client = FakeClient::laned_steps(
        vec![Step::Ok(resp(&correctness_finder, "finder-model"))],
        vec![Step::Ok(resp(&security_finder, "finder-model"))],
        vec![],
        vec![
            Step::Ok(resp(
                &verifier_body("confirmed", 95, "Confirmed by reread.", true),
                "verifier-model-first",
            )),
            Step::Ok(resp(
                &verifier_body("confirmed", 95, "Confirmed by reread.", true),
                "verifier-model-second",
            )),
        ],
    );
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &base_inputs(&h.cfg))
        .await
        .expect("vm1 run");
    assert_eq!(
        result.meta.verifier_model,
        Some("verifier-model-second".to_string()),
        "vm1 stamp is last completed response model"
    );
}

#[tokio::test]
async fn vm2_zero_completed_is_none() {
    let root = tempdir("vm2");
    let h = harness(&root, false).await;
    let prep = prep_for(&h).await;
    let finder = findings_body(&[item("blocking", "security", 90, "hardcoded secret", 2)]);
    // Verifier send + its one transient resend both fail.
    let client = FakeClient::laned_steps(
        vec![],
        vec![Step::Ok(resp(&finder, "finder-model"))],
        vec![],
        vec![
            Step::Fail(http_error().await),
            Step::Fail(http_error().await),
        ],
    );
    let (result, capture) = run_engine(&client, &prep, &h.tools, &base_inputs(&h.cfg))
        .await
        .expect("vm2 run");
    assert_eq!(
        result.meta.verifier_model, None,
        "vm2 attempted is not completed"
    );
    assert_eq!(rows(&result).len(), 1, "vm2 row persists capped");
    assert_eq!(
        rows(&result)[0].gate,
        Some(GateStratum::VerifierError),
        "vm2 error row"
    );
    assert_eq!(
        rows(&result)[0].severity,
        Severity::Warning,
        "vm2 capped severity"
    );
    assert!(
        is_provisional(&result.meta, rows(&result)),
        "vm2 provisional"
    );
    let cap_row = &capture.clusters[0].representative;
    assert_eq!(
        cap_row.verifier_error.as_deref(),
        Some("verifier_error:transport_transient"),
        "vm2 capture transient string"
    );
    assert_eq!(cap_row.verify_sends, 2, "vm2 send + resend attempted");
}

/// VM3 parity (R-G6): `model_for_verifier` fails only when
/// neither model is set, where `require_model` fails too —
/// the per_review Terminal route beside `require_model` is
/// the enforcement site; this pins the config-level parity
/// the route relies on. The fallback half pins R-G6 too.
#[test]
fn vm3_unresolvable_parity_and_fallback() {
    let root = tempdir("vm3");
    let mut cfg = Config::test_defaults(&root);
    cfg.llm.model = None;
    cfg.llm.verifier_model = None;
    assert_eq!(
        cfg.llm.model_for_verifier(),
        None,
        "vm3 neither model set resolves none"
    );
    assert!(
        cfg.llm.require_model().is_err(),
        "vm3 require_model fails in parity"
    );
    cfg.llm.model = Some("base-model".to_string());
    assert_eq!(
        cfg.llm.model_for_verifier(),
        Some("base-model"),
        "vm3 verifier falls back to base model"
    );
}

#[tokio::test]
async fn u1_stage_join_sums() {
    let root = tempdir("u1");
    let h = harness(&root, false).await;
    let prep = prep_for(&h).await;
    let dropped = findings_body(&["{\"bogus\":true}".to_string()]);
    let correctness_finder =
        findings_body(&[item("blocking", "correctness", 90, "first finding", 2)]);
    let security_finder = findings_body(&[item("blocking", "security", 85, "second finding", 20)]);
    let client = FakeClient::laned_steps(
        vec![
            Step::Ok(resp_usage(&dropped, "finder-model", Some((1, 2, 3)))),
            Step::Ok(resp_usage(
                &correctness_finder,
                "finder-model",
                Some((10, 20, 30)),
            )),
        ],
        vec![Step::Ok(resp_usage(
            &security_finder,
            "finder-model",
            Some((0, 0, 0)),
        ))],
        vec![],
        vec![
            Step::Ok(resp_usage(
                &verifier_body("confirmed", 95, "Confirmed by reread.", true),
                "verifier-model",
                Some((100, 200, 300)),
            )),
            Step::Ok(resp_usage(
                &verifier_body("confirmed", 95, "Confirmed by reread.", true),
                "verifier-model",
                Some((1000, 2000, 3000)),
            )),
        ],
    );
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &base_inputs(&h.cfg))
        .await
        .expect("u1 run");
    assert_invariant(&result);
    assert_eq!(
        result.meta.usage_calls_total, 7,
        "u1 calls total across stages (synth included)"
    );
    assert_eq!(result.meta.usage_prompt_n, 5, "u1 prompt n");
    assert_eq!(result.meta.usage_completion_n, 5, "u1 completion n");
    assert_eq!(result.meta.usage_total_n, 5, "u1 total n");
    let usage = result.meta.usage.expect("u1 usage present");
    assert_eq!(usage.prompt_tokens, Some(1111), "u1 prompt sum");
    assert_eq!(usage.completion_tokens, Some(2222), "u1 completion sum");
    assert_eq!(usage.total_tokens, Some(3333), "u1 total sum");
}

#[tokio::test]
async fn u2_blind_verifier_responses() {
    let root = tempdir("u2");
    let h = harness(&root, false).await;
    let prep = prep_for(&h).await;
    let correctness_finder =
        findings_body(&[item("blocking", "correctness", 90, "first finding", 2)]);
    let security_finder = findings_body(&[item("blocking", "security", 85, "second finding", 20)]);
    let client = FakeClient::laned_steps(
        vec![Step::Ok(resp_usage(
            &correctness_finder,
            "finder-model",
            Some((10, 20, 30)),
        ))],
        vec![Step::Ok(resp_usage(&security_finder, "finder-model", None))],
        vec![],
        vec![
            Step::Ok(resp_usage(
                &verifier_body("confirmed", 95, "Confirmed by reread.", true),
                "verifier-model",
                None,
            )),
            Step::Ok(resp_usage(
                &verifier_body("confirmed", 95, "Confirmed by reread.", true),
                "verifier-model",
                None,
            )),
        ],
    );
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &base_inputs(&h.cfg))
        .await
        .expect("u2 run");
    assert_invariant(&result);
    assert_eq!(
        result.meta.usage_calls_total, 6,
        "u2 blind calls count in total (synth included)"
    );
    assert_eq!(result.meta.usage_prompt_n, 1, "u2 prompt n finder only");
    assert_eq!(
        result.meta.usage_completion_n, 1,
        "u2 completion n finder only"
    );
    assert_eq!(result.meta.usage_total_n, 1, "u2 total n finder only");
    let usage = result.meta.usage.expect("u2 usage present");
    assert_eq!(usage.prompt_tokens, Some(10), "u2 prompt sum finder only");
}

#[tokio::test]
async fn u3_all_blind_run() {
    let root = tempdir("u3");
    let h = harness(&root, false).await;
    let prep = prep_for(&h).await;
    let finder = findings_body(&[item("blocking", "security", 90, "hardcoded secret", 2)]);
    let client = FakeClient::laned_steps(
        vec![],
        vec![Step::Ok(resp_usage(&finder, "finder-model", None))],
        vec![],
        vec![Step::Ok(resp_usage(
            &verifier_body("confirmed", 95, "Confirmed by reread.", true),
            "verifier-model",
            None,
        ))],
    );
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &base_inputs(&h.cfg))
        .await
        .expect("u3 run");
    assert_invariant(&result);
    assert_eq!(result.meta.usage, None, "u3 usage absent when all blind");
    assert_eq!(
        result.meta.usage_calls_total, 5,
        "u3 total counts blind calls (synth included)"
    );
    assert_eq!(result.meta.usage_prompt_n, 0, "u3 prompt n zero");
    assert_eq!(result.meta.usage_completion_n, 0, "u3 completion n zero");
    assert_eq!(result.meta.usage_total_n, 0, "u3 total n zero");
}

#[tokio::test]
async fn u4_repair_responses_count() {
    let root = tempdir("u4");
    let h = harness(&root, false).await;
    let prep = prep_for(&h).await;
    let finder = findings_body(&[item("blocking", "security", 90, "hardcoded secret", 2)]);
    let client = FakeClient::laned_steps(
        vec![],
        vec![Step::Ok(resp_usage(
            &finder,
            "finder-model",
            Some((1, 1, 1)),
        ))],
        vec![],
        vec![
            Step::Ok(resp_usage(
                "this is not verifier json",
                "verifier-model",
                Some((2, 2, 2)),
            )),
            Step::Ok(resp_usage(
                &verifier_body("confirmed", 95, "Confirmed by reread.", true),
                "verifier-model",
                Some((4, 4, 4)),
            )),
        ],
    );
    let (result, capture) = run_engine(&client, &prep, &h.tools, &base_inputs(&h.cfg))
        .await
        .expect("u4 run");
    assert_invariant(&result);
    assert_eq!(
        result.meta.usage_calls_total, 6,
        "u4 repair response counts individually (synth included)"
    );
    let usage = result.meta.usage.expect("u4 usage present");
    assert_eq!(
        usage.prompt_tokens,
        Some(7),
        "u4 prompt sum includes repair"
    );
    let cap_row = &capture.clusters[0].representative;
    assert_eq!(cap_row.verify_sends, 2, "u4 two sends recorded");
    assert_eq!(cap_row.verify_attempts, 2, "u4 two decode tries recorded");
}

#[tokio::test]
async fn l1_lane_failures_present_empty() {
    let root = tempdir("l1");
    let h = harness(&root, false).await;
    let prep = prep_for(&h).await;
    let finder = findings_body(&[item("blocking", "security", 90, "hardcoded secret", 2)]);
    let client = FakeClient::laned_steps(
        vec![],
        vec![Step::Ok(resp(&finder, "finder-model"))],
        vec![],
        vec![Step::Ok(resp(
            &verifier_body("confirmed", 95, "Confirmed by reread.", true),
            "verifier-model",
        ))],
    );
    let (result, _capture) = run_engine(&client, &prep, &h.tools, &base_inputs(&h.cfg))
        .await
        .expect("l1 run");
    assert_invariant(&result);
    let serialised = serde_json::to_string(&result.meta).expect("meta serialises");
    assert!(
        serialised.contains("\"lane_failures\":[]"),
        "l1 lane_failures present empty on the wire"
    );
}

#[tokio::test]
async fn l2_exhaustion_degraded_scrubbed() {
    let secret = "budget_exhausted";
    let (result, capture) = arm5_run(Exhaustion::Tokens, Some(secret.to_string())).await;
    assert!(
        result.meta.gate_ran && capture.degraded,
        "l2 entered gate degraded"
    );
    assert_eq!(capture.synth_attempts, 0, "l2 synthesis suppressed");
    let [first, second] = capture.clusters.as_slice() else {
        panic!("l2 both clusters persist");
    };
    assert_eq!(
        first.representative.gate_stratum,
        Some(GateStratum::Gated),
        "l2 gated prefix"
    );
    assert_eq!(first.representative.verify_sends, 1, "l2 one verifier send");
    assert_eq!(second.representative.verify_sends, 0, "l2 unsent remainder");
    assert_eq!(
        second.representative.verifier_error.as_deref(),
        Some("verifier_error:budget_exhausted"),
        "l2 exhausted remainder"
    );
    let degraded = result
        .meta
        .degraded_reason
        .as_deref()
        .expect("l2 exhaustion degraded note present");
    assert_eq!(
        degraded, "verifier gate incomplete: «redacted»_mid_batch",
        "l2 scrubbed mid-batch note"
    );
    assert_eq!(
        capture.degraded_reason.as_deref(),
        Some(degraded),
        "l2 capture echoes scrubbed note"
    );
    assert!(!degraded.contains(secret), "l2 planted token redacted");
    assert!(degraded.len() <= 512, "l2 note bounded");
    let summary = &result.review.as_ref().expect("review present").summary;
    assert!(
        summary.contains(&format!("**Incomplete review:** {degraded}")),
        "l2 summary carries scrubbed note"
    );
    assert!(
        !summary.contains(secret),
        "l2 summary redacts planted token"
    );
}

/// D4 ownership: wired Verifiable rows always carry a verifier
/// half — the precondition fallback (GateOff label on
/// a verifiable row) is unreachable through `run_engine`.
#[tokio::test]
async fn d4_verifiable_rows_never_gateoff_fallback() {
    let root = tempdir("d4");
    let h = harness(&root, true).await;
    let prep = prep_for(&h).await;
    let correctness_finder =
        findings_body(&[item("blocking", "correctness", 90, "first finding", 2)]);
    let security_finder = findings_body(&[item("blocking", "security", 85, "second finding", 20)]);
    let client = FakeClient::laned_steps(
        vec![Step::Ok(resp(&correctness_finder, "finder-model"))],
        vec![Step::Ok(resp(&security_finder, "finder-model"))],
        vec![],
        vec![
            Step::Ok(resp(
                &verifier_body("confirmed", 95, "Confirmed by reread.", true),
                "verifier-model",
            )),
            Step::Ok(resp(
                &verifier_body("confirmed", 95, "Confirmed by reread.", true),
                "verifier-model",
            )),
        ],
    );
    let (result, capture) = run_engine(&client, &prep, &h.tools, &base_inputs(&h.cfg))
        .await
        .expect("d4 run");
    assert_invariant(&result);
    for row in rows(&result) {
        if row.source_finder.starts_with("core/") {
            assert_eq!(row.gate, Some(GateStratum::Gated), "d4 llm row gated");
            assert!(row.verifier.is_some(), "d4 llm row carries verifier");
        }
    }
    for cluster in &capture.clusters {
        let cap_row = &cluster.representative;
        if cap_row.source_finder.starts_with("core/") {
            assert!(
                cap_row.verifier.is_some() || cap_row.verifier_error.is_some(),
                "d4 capture row has verifier or error half"
            );
            assert_ne!(
                cap_row.gate_stratum,
                Some(GateStratum::GateOff),
                "d4 no gate-off fallback on verifiable rows"
            );
        }
    }
}

/// N2 re-check once wired: the capped-category
/// conversion (tests Blocking→Warning) is the severity the
/// gate consumes; the proposal rides through untouched. Pins
/// the `confidence_bands` rollback so the banded gate reason
/// (`confirmed_high`) stays stable regardless of the default mode.
#[tokio::test]
async fn n2_conversion_cap_feeds_gate_end_to_end() {
    let root = tempdir("n2");
    let h = harness(&root, false).await;
    let mut cfg = h.cfg.clone();
    cfg.apply_gate_mode(GateMode::ConfidenceBands);
    let prep = prep_for(&h).await;
    let finder = findings_body(&[item("blocking", "tests", 90, "missing coverage", 2)]);
    let client = FakeClient::laned_steps(
        vec![Step::Ok(resp(&finder, "finder-model"))],
        vec![],
        vec![],
        vec![Step::Ok(resp(
            &verifier_body("confirmed", 95, "Confirmed by reread.", true),
            "verifier-model",
        ))],
    );
    let (result, capture) = run_engine(&client, &prep, &h.tools, &base_inputs(&cfg))
        .await
        .expect("n2 run");
    assert_invariant(&result);
    assert_eq!(rows(&result).len(), 1, "n2 one row");
    let row = &rows(&result)[0];
    assert_eq!(
        row.severity,
        Severity::Warning,
        "n2 gate consumed capped severity"
    );
    assert_eq!(
        row.proposed_severity,
        Some(Severity::Blocking),
        "n2 proposal preserved"
    );
    assert_eq!(row.confidence, 90, "n2 final confidence is min of stages");
    assert_eq!(row.gate, Some(GateStratum::Gated), "n2 gated row");
    let cap_row = &capture.clusters[0].representative;
    assert_eq!(
        cap_row.proposed_severity,
        Severity::Blocking,
        "n2 capture proposal"
    );
    assert_eq!(
        cap_row.effective_severity,
        Severity::Warning,
        "n2 capture effective"
    );
    assert_eq!(
        cap_row.gate_reason, "confirmed_high",
        "n2 capture gate reason"
    );
}

/// The configured gate mode reaches the wired gate: a verifier-
/// confirmed blocking row at 55 persists as Blocking under the
/// default severity-verdict mode and caps to Warning under the
/// rollback, with meta and capture stamping the mode either way.
#[tokio::test]
async fn n5_gate_mode_reaches_the_wired_gate() {
    let root = tempdir("n5-gate-mode");
    let h = harness(&root, false).await;
    let prep = prep_for(&h).await;
    let finder = findings_body(&[item("blocking", "security", 60, "hardcoded secret", 2)]);
    let verifier = verifier_body("confirmed", 55, "Confirmed by reread.", true);

    let sv_client = FakeClient::laned_steps(
        vec![],
        vec![Step::Ok(resp(&finder, "finder-model"))],
        vec![],
        vec![Step::Ok(resp(&verifier, "verifier-model"))],
    );
    let (result, capture) = run_engine(&sv_client, &prep, &h.tools, &base_inputs(&h.cfg))
        .await
        .expect("severity_verdict run");
    assert_invariant(&result);
    assert_eq!(
        result.meta.gate_mode.as_deref(),
        Some("severity_verdict"),
        "meta stamps the default mode"
    );
    let row = &rows(&result)[0];
    assert_eq!(
        row.severity,
        Severity::Blocking,
        "confirmed blocking persists under severity_verdict"
    );
    assert_eq!(row.confidence, 55, "final confidence recorded for display");
    assert_eq!(row.gate, Some(GateStratum::Gated), "row stays gated");
    assert_eq!(
        result.review.as_ref().expect("review").verdict,
        Verdict::Fail,
        "blocking row fails the review"
    );
    assert_eq!(
        capture.gate_signal.as_deref(),
        Some("severity_verdict"),
        "capture stamps the mode"
    );
    assert_eq!(
        capture.clusters[0].representative.gate_reason, "confirmed_severity",
        "capture names the severity-verdict reason"
    );

    let mut cfg = h.cfg.clone();
    cfg.apply_gate_mode(GateMode::ConfidenceBands);
    let cb_client = FakeClient::laned_steps(
        vec![],
        vec![Step::Ok(resp(&finder, "finder-model"))],
        vec![],
        vec![Step::Ok(resp(&verifier, "verifier-model"))],
    );
    let (result, capture) = run_engine(&cb_client, &prep, &h.tools, &base_inputs(&cfg))
        .await
        .expect("confidence_bands run");
    assert_invariant(&result);
    assert_eq!(
        result.meta.gate_mode.as_deref(),
        Some("confidence_bands"),
        "meta stamps the rollback"
    );
    let row = &rows(&result)[0];
    assert_eq!(
        row.severity,
        Severity::Warning,
        "rollback caps a confirmed row below the high band"
    );
    assert_eq!(row.confidence, 55, "rollback keeps the final confidence");
    assert_eq!(
        capture.gate_signal.as_deref(),
        Some("confidence_bands"),
        "capture stamps the rollback"
    );
    assert_eq!(
        capture.clusters[0].representative.gate_reason, "band_downgrade",
        "rollback keeps the banded reason"
    );
}

fn parse_category_wire(wire: &str) -> Category {
    match wire {
        "correctness" => Category::Correctness,
        "security" => Category::Security,
        "performance" => Category::Performance,
        "api_compat" => Category::ApiCompat,
        "tests" => Category::Tests,
        "docs" => Category::Docs,
        "style" => Category::Style,
        "other" => Category::Other,
        _ => panic!("unknown category wire name in capture row"),
    }
}

fn parse_error_class(token: &str) -> GateErrorClass {
    match token {
        "decode_failed" => GateErrorClass::DecodeFailed,
        "transport_transient" => GateErrorClass::TransportTransient,
        "budget_exhausted" => GateErrorClass::BudgetExhausted,
        _ => panic!("unknown verifier error class in capture row"),
    }
}

/// T1 recompute: rebuild the gate input from the capture row,
/// re-run `gate` + `apply_decision`, and compare the
/// gate-owned fields against the blob row.
fn recompute_applied(blob_row: &Finding, cluster: &CaptureCluster) -> Finding {
    let row: &CaptureRow = &cluster.representative;
    let pre = if cluster.static_tier.is_some() {
        PreGate::StaticExempt
    } else {
        match row.gate_stratum {
            None => PreGate::Legacy,
            Some(GateStratum::GateOff) => PreGate::GateOff,
            Some(GateStratum::StaticExempt) => PreGate::StaticExempt,
            Some(_) => PreGate::Verifiable,
        }
    };
    let half = if let Some(v) = &row.verifier {
        Some(VerifierHalf::Outcome {
            verdict: v.verdict,
            confidence: v.confidence,
            category_agrees: v.category_agrees,
        })
    } else if let Some(err) = &row.verifier_error {
        let token = err
            .strip_prefix("verifier_error:")
            .expect("capture error string prefix");
        Some(VerifierHalf::Error(parse_error_class(token)))
    } else {
        None
    };
    let input = GateInput {
        pre,
        effective_severity: row.effective_severity,
        finder_confidence: row.finder_confidence,
        verifier: half,
        evidence: GateEvidence {
            representative_resolved: row.evidence_resolved,
            union_n: row.union_n,
        },
        category: parse_category_wire(&row.category),
    };
    let decision = gate(&input, PRODUCTION_BANDS);
    let mut pre_gate = blob_row.clone();
    pre_gate.severity = row.effective_severity;
    pre_gate.confidence = row.finder_confidence;
    pre_gate.proposed_severity =
        (row.effective_severity != row.proposed_severity).then_some(row.proposed_severity);
    pre_gate.gate = None;
    pre_gate.verifier = None;
    let outcome = row.verifier.as_ref().map(|v| VerifierOutcome {
        verdict: v.verdict,
        confidence: v.confidence,
        rationale: v.rationale.clone(),
        category_agrees: v.category_agrees,
    });
    apply_decision(&pre_gate, outcome.as_ref(), &decision)
        .expect("persisted capture row recomputes to a persist")
}

#[tokio::test]
async fn t1_capture_recompute_matches_blob() {
    let root = tempdir("t1");
    let h = harness(&root, true).await;
    let prep = prep_for(&h).await;
    let correctness_finder =
        findings_body(&[item("warning", "correctness", 90, "first finding", 2)]);
    let security_finder = findings_body(&[item("blocking", "security", 85, "second finding", 10)]);
    let client = FakeClient::laned_steps(
        vec![Step::Ok(resp(&correctness_finder, "finder-model"))],
        vec![Step::Ok(resp(&security_finder, "finder-model"))],
        vec![],
        vec![
            Step::Ok(resp(
                &verifier_body("confirmed", 95, "Confirmed by reread.", true),
                "verifier-model",
            )),
            Step::Ok(resp(
                &verifier_body("uncertain", 80, "Plausible but thin.", true),
                "verifier-model",
            )),
        ],
    );
    let (result, capture) = run_engine(&client, &prep, &h.tools, &base_inputs(&h.cfg))
        .await
        .expect("t1 run");
    assert_invariant(&result);
    assert_eq!(rows(&result).len(), 3, "t1 two llm rows plus static row");
    assert_eq!(capture.clusters.len(), 3, "t1 three capture clusters");
    for cluster in &capture.clusters {
        let cap_row = &cluster.representative;
        let blob_row = rows(&result)
            .iter()
            .find(|r| r.id == cap_row.finding_id)
            .expect("blob row for capture cluster");
        let applied = recompute_applied(blob_row, cluster);
        assert_eq!(
            applied.severity, blob_row.severity,
            "t1 severity recomputes"
        );
        assert_eq!(
            applied.confidence, blob_row.confidence,
            "t1 confidence recomputes"
        );
        assert_eq!(applied.gate, blob_row.gate, "t1 gate stratum recomputes");
        assert_eq!(
            applied.verifier, blob_row.verifier,
            "t1 verifier stamp recomputes"
        );
        if let (Some(cap_v), Some(blob_v)) = (&cap_row.verifier, &blob_row.verifier) {
            assert_eq!(
                cap_v.rationale, blob_v.rationale,
                "t1 rationale scrub idempotent across blob and capture"
            );
        }
    }
}

#[tokio::test]
async fn t2_dropped_disjoint_and_histogram_accounts() {
    let root = tempdir("t2");
    let h = harness(&root, false).await;
    let prep = prep_for(&h).await;
    let correctness_finder = findings_body(&[
        item("blocking", "correctness", 90, "refuted finding", 2),
        item("warning", "correctness", 85, "thin finding", 20),
    ]);
    let security_finder =
        findings_body(&[item("blocking", "security", 95, "confirmed finding", 10)]);
    let client = FakeClient::laned_steps(
        vec![Step::Ok(resp(&correctness_finder, "finder-model"))],
        vec![Step::Ok(resp(&security_finder, "finder-model"))],
        vec![],
        vec![
            Step::Ok(resp(
                &verifier_body("refuted", 90, "Disproved by the cited code.", true),
                "verifier-model",
            )),
            Step::Ok(resp(
                &verifier_body("uncertain", 30, "Too thin to keep.", true),
                "verifier-model",
            )),
            Step::Ok(resp(
                &verifier_body("confirmed", 95, "Confirmed by reread.", true),
                "verifier-model",
            )),
        ],
    );
    let (result, capture) = run_engine(&client, &prep, &h.tools, &base_inputs(&h.cfg))
        .await
        .expect("t2 run");
    assert_invariant(&result);
    let blob_ids: Vec<&str> = rows(&result).iter().map(|r| r.id.as_str()).collect();
    assert_eq!(blob_ids.len(), 1, "t2 only the confirmed row persists");
    assert_eq!(capture.dropped.len(), 2, "t2 two capture drops");
    for dropped in &capture.dropped {
        assert!(
            !blob_ids.contains(&dropped.finding_id.as_str()),
            "t2 dropped ids disjoint from blob"
        );
    }
    let drop_reasons: Vec<&str> = capture
        .dropped
        .iter()
        .map(|d| d.gate_reason.as_str())
        .collect();
    assert!(drop_reasons.contains(&"refuted"), "t2 capture refuted drop");
    assert!(
        drop_reasons.contains(&"below_drop_band"),
        "t2 capture below-band drop"
    );
    let summary = &result.review.as_ref().expect("review present").summary;
    assert!(
        summary.contains("**Dropped candidates:**"),
        "t2 summary carries the inline dropped-candidates label"
    );
    assert!(
        summary.contains("refuted 1"),
        "t2 summary counts refuted drop"
    );
    assert!(
        summary.contains("below_drop_band 1"),
        "t2 summary counts below-band drop"
    );
    assert_eq!(
        rows(&result)[0].gate,
        Some(GateStratum::Gated),
        "t2 survivor gated"
    );
}

/// C2 · unguarded-path marker: no path-guard downgrade, the
/// capture reason is the plain static-exempt row.
#[tokio::test]
async fn c2_unguarded_marker_no_guard_reason() {
    let root = tempdir("c2");
    let h = harness(&root, true).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned_steps(vec![], vec![], vec![], vec![]);
    let (result, capture) = run_engine(&client, &prep, &h.tools, &base_inputs(&h.cfg))
        .await
        .expect("c2 run");
    assert_invariant(&result);
    assert_eq!(capture.clusters.len(), 1, "c2 static cluster only");
    let cap_row = &capture.clusters[0].representative;
    assert_eq!(
        cap_row.proposed_severity,
        Severity::Blocking,
        "c2 proposed blocking"
    );
    assert_eq!(
        cap_row.effective_severity,
        Severity::Blocking,
        "c2 effective blocking"
    );
    assert_eq!(
        cap_row.gate_reason, "static_exempt",
        "c2 plain static reason"
    );
    assert_eq!(
        rows(&result)[0].severity,
        Severity::Blocking,
        "c2 blob severity"
    );
}

/// C3 · Tier-A capture string: the marker cluster carries the
/// tier-A marker on the wire.
#[tokio::test]
async fn c3_tier_a_string_assertion() {
    let root = tempdir("c3");
    let h = harness(&root, true).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned_steps(vec![], vec![], vec![], vec![]);
    let (_result, capture) = run_engine(&client, &prep, &h.tools, &base_inputs(&h.cfg))
        .await
        .expect("c3 run");
    assert_eq!(
        capture.clusters[0].static_tier.as_deref(),
        Some("A"),
        "c3 tier A field"
    );
    let serialised = serde_json::to_string(&capture).expect("capture serialises");
    assert!(
        serialised.contains("\"static_tier\":\"A\""),
        "c3 tier A wire string"
    );
}

/// Suspect wiring (R-G4): per-item decode failures count in
/// the capture run-level field; semantic drops and the valid
/// item do not.
#[tokio::test]
async fn suspect_decode_failures_counted() {
    let root = tempdir("suspect");
    let h = harness(&root, false).await;
    let prep = prep_for(&h).await;
    let valid = item("blocking", "security", 90, "hardcoded secret", 2);
    let empty_body = "{\"severity\":\"warning\",\"category\":\"correctness\",\"confidence\":80,\"title\":\"empty body\",\"body\":\"\",\"path\":\"src/main.rs\",\"line\":3,\"line_end\":3,\"symbol\":null,\"evidence\":[],\"repro\":null,\"remediation\":null}";
    let body = format!("{{\"findings\":[{valid},{empty_body},{{\"bogus\":true}},42]}}");
    let client = FakeClient::laned_steps(
        vec![],
        vec![Step::Ok(resp(&body, "finder-model"))],
        vec![],
        vec![Step::Ok(resp(
            &verifier_body("confirmed", 95, "Confirmed by reread.", true),
            "verifier-model",
        ))],
    );
    let (_result, capture) = run_engine(&client, &prep, &h.tools, &base_inputs(&h.cfg))
        .await
        .expect("suspect run");
    assert_eq!(
        capture.suspect_decode_failures, 2,
        "suspect counts decode items only"
    );
    assert_eq!(capture.clusters.len(), 1, "suspect valid item survived");
}

#[tokio::test]
async fn truncated_summary_line_golden() {
    let root = tempdir("trunc-line");
    let h = harness(&root, false).await;
    let prep = prep_for(&h).await;
    let coverage = CoverageReport::new(
        &prep,
        &std::collections::HashSet::new(),
        &[],
        false,
        3,
        false,
        prep.changed_files.len(),
    );
    let summary = build_summary(&prep, &[], &[], None, false, 3, &coverage);
    assert!(
        summary.contains("3 deduped clusters truncated at the dedupe cap."),
        "truncated line rendered when count positive"
    );
    let summary_zero = build_summary(&prep, &[], &[], None, false, 0, &coverage);
    assert!(
        !summary_zero.contains("truncated at the dedupe cap"),
        "truncated line absent at zero"
    );
}

fn item_ev(
    severity: &str,
    category: &str,
    confidence: u32,
    title: &str,
    line: u32,
    evidence_line: u32,
) -> String {
    format!(
        "{{\"severity\":\"{severity}\",\"category\":\"{category}\",\"confidence\":{confidence},\
         \"title\":\"{title}\",\"body\":\"body of {title}\",\"path\":\"src/main.rs\",\
         \"line\":{line},\"line_end\":{line},\"symbol\":null,\
         \"evidence\":[{{\"path\":\"src/main.rs\",\"line_start\":{evidence_line},\"line_end\":{evidence_line}}}],\
         \"repro\":null,\"remediation\":null}}"
    )
}

const AKIA_LINE: &str = "let k = \"AKIA1234567890ABCDEF\";\n";

/// F5-3 · Tier-B gains no exemption: a Tier-B static twin
/// never exempts an LLM representative from the verifier,
/// and a lower-confidence LLM twin never takes the
/// representative slot from the Tier-B row.
#[tokio::test]
async fn f5_tier_b_gains_no_exemption() {
    // Arm 1: LLM Blocking@90 outranks Tier-B Warning@85.
    let root = tempdir("f5-3-arm1");
    let h = harness_files(&root, AKIA_LINE, &[]).await;
    let prep = prep_for(&h).await;
    let finder = findings_body(&[item("blocking", "security", 90, "llm credential claim", 60)]);
    let client = FakeClient::laned_steps(
        vec![],
        vec![Step::Ok(resp(&finder, "finder-model"))],
        vec![],
        vec![Step::Ok(resp(
            &verifier_body("confirmed", 95, "Confirmed by reread.", true),
            "verifier-model",
        ))],
    );
    let (result, capture) = run_engine(&client, &prep, &h.tools, &base_inputs(&h.cfg))
        .await
        .expect("f5-3 arm1 run");
    assert_invariant(&result);
    assert_eq!(rows(&result).len(), 1, "f5-3 arm1 one persisted row");
    let row = &rows(&result)[0];
    assert_eq!(
        row.title, "llm credential claim",
        "f5-3 arm1 LLM row is the representative"
    );
    assert_eq!(
        row.source_finder, "core/security",
        "f5-3 arm1 row is not static"
    );
    assert_eq!(
        row.gate,
        Some(GateStratum::Gated),
        "f5-3 arm1 row gated, not exempt"
    );
    assert!(row.verifier.is_some(), "f5-3 arm1 verifier outcome on row");
    assert_eq!(capture.clusters.len(), 1, "f5-3 arm1 one capture cluster");
    let cap_row = &capture.clusters[0].representative;
    assert_eq!(
        cap_row.gate_stratum,
        Some(GateStratum::Gated),
        "f5-3 arm1 capture stratum gated"
    );
    assert!(
        cap_row.verifier.is_some(),
        "f5-3 arm1 verifier called and recorded"
    );
    assert!(
        cap_row.verify_sends >= 1,
        "f5-3 arm1 verifier actually sent"
    );

    // Arm 2: LLM Warning@80 below Tier-B@85 — the static row
    // is the representative verbatim; no verifier call.
    let root = tempdir("f5-3-arm2");
    let h = harness_files(&root, AKIA_LINE, &[]).await;
    let prep = prep_for(&h).await;
    let finder = findings_body(&[item(
        "warning",
        "security",
        80,
        "llm soft credential claim",
        60,
    )]);
    let client = FakeClient::laned_steps(
        vec![],
        vec![Step::Ok(resp(&finder, "finder-model"))],
        vec![],
        vec![],
    );
    let (result, capture) = run_engine(&client, &prep, &h.tools, &base_inputs(&h.cfg))
        .await
        .expect("f5-3 arm2 run");
    assert_invariant(&result);
    assert_eq!(rows(&result).len(), 1, "f5-3 arm2 one persisted row");
    let row = &rows(&result)[0];
    assert_eq!(
        row.source_finder, "static:core/cloud-credential",
        "f5-3 arm2 Tier-B row is the representative"
    );
    assert_eq!(
        row.title, "Possible cloud access key committed",
        "f5-3 arm2 static title verbatim"
    );
    assert_eq!(
        row.gate,
        Some(GateStratum::StaticExempt),
        "f5-3 arm2 static row exempt"
    );
    assert_eq!(capture.clusters.len(), 1, "f5-3 arm2 one capture cluster");
    assert!(
        capture.clusters[0].members.iter().any(|m| {
            m.source_finder == "core/security"
                && m.severity == Severity::Warning
                && m.confidence == 80
        }),
        "f5-3 arm2 LLM claim only in members"
    );
}

/// F5-4 · Tier-B gains no severity: the (gate decision,
/// persisted severity, confidence) triple for an LLM row is
/// identical with and without a Tier-B twin in its cluster.
#[tokio::test]
async fn f5_tier_b_gains_no_severity() {
    let finder = findings_body(&[item("blocking", "security", 90, "llm credential claim", 60)]);
    let script = || {
        FakeClient::laned_steps(
            vec![],
            vec![Step::Ok(resp(&finder, "finder-model"))],
            vec![],
            vec![Step::Ok(resp(
                &verifier_body("confirmed", 95, "Confirmed by reread.", true),
                "verifier-model",
            ))],
        )
    };

    let root_a = tempdir("f5-4-a");
    let ha = harness_files(&root_a, AKIA_LINE, &[]).await;
    let prep_a = prep_for(&ha).await;
    let (result_a, _capture_a) = run_engine(&script(), &prep_a, &ha.tools, &base_inputs(&ha.cfg))
        .await
        .expect("f5-4 arm a run");
    assert_invariant(&result_a);
    assert_eq!(rows(&result_a).len(), 1, "f5-4 arm a one row");
    let triple_a = (
        rows(&result_a)[0].gate,
        rows(&result_a)[0].severity,
        rows(&result_a)[0].confidence,
    );

    let root_b = tempdir("f5-4-b");
    let hb = harness_files(&root_b, "", &[]).await;
    let prep_b = prep_for(&hb).await;
    let (result_b, _capture_b) = run_engine(&script(), &prep_b, &hb.tools, &base_inputs(&hb.cfg))
        .await
        .expect("f5-4 arm b run");
    assert_invariant(&result_b);
    assert_eq!(rows(&result_b).len(), 1, "f5-4 arm b one row");
    let triple_b = (
        rows(&result_b)[0].gate,
        rows(&result_b)[0].severity,
        rows(&result_b)[0].confidence,
    );

    assert_eq!(
        triple_a.0,
        Some(GateStratum::Gated),
        "f5-4 with-member arm actually gated"
    );
    assert_eq!(
        triple_a, triple_b,
        "f5-4 Tier-B twin does not change the triple"
    );
}

/// F5-5 · No unverified persistence: under an LLM
/// representative the persisted row always carries a verifier
/// outcome (success arm) or a VerifierError stratum (error
/// arm) — never a silent no-verifier row, never exempt.
#[tokio::test]
async fn f5_no_unverified_persistence() {
    let finder = findings_body(&[item("blocking", "security", 90, "llm credential claim", 60)]);

    // Success arm.
    let root = tempdir("f5-5-ok");
    let h = harness_files(&root, AKIA_LINE, &[]).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned_steps(
        vec![],
        vec![Step::Ok(resp(&finder, "finder-model"))],
        vec![],
        vec![Step::Ok(resp(
            &verifier_body("confirmed", 95, "Confirmed by reread.", true),
            "verifier-model",
        ))],
    );
    let (result, capture) = run_engine(&client, &prep, &h.tools, &base_inputs(&h.cfg))
        .await
        .expect("f5-5 success run");
    assert_invariant(&result);
    assert_eq!(rows(&result).len(), 1, "f5-5 success one row");
    assert_eq!(
        rows(&result)[0].gate,
        Some(GateStratum::Gated),
        "f5-5 success stratum gated"
    );
    let cap_row = &capture.clusters[0].representative;
    assert!(
        cap_row.verifier.is_some(),
        "f5-5 success verifier outcome recorded"
    );
    assert_eq!(
        cap_row.gate_stratum,
        Some(GateStratum::Gated),
        "f5-5 success capture stratum gated"
    );

    // Error arm: verifier transport failure (send + resend).
    let root = tempdir("f5-5-err");
    let h = harness_files(&root, AKIA_LINE, &[]).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned_steps(
        vec![],
        vec![Step::Ok(resp(&finder, "finder-model"))],
        vec![],
        vec![
            Step::Fail(http_error().await),
            Step::Fail(http_error().await),
        ],
    );
    let (result, capture) = run_engine(&client, &prep, &h.tools, &base_inputs(&h.cfg))
        .await
        .expect("f5-5 error run");
    assert_invariant(&result);
    assert_eq!(rows(&result).len(), 1, "f5-5 error one row");
    assert_eq!(
        rows(&result)[0].gate,
        Some(GateStratum::VerifierError),
        "f5-5 error stratum verifier-error"
    );
    let cap_row = &capture.clusters[0].representative;
    assert!(
        cap_row.verifier.is_none(),
        "f5-5 error arm has no verifier outcome"
    );
    assert!(
        cap_row.verifier_error.is_some(),
        "f5-5 error arm records the verifier error"
    );
    assert_eq!(
        cap_row.gate_stratum,
        Some(GateStratum::VerifierError),
        "f5-5 error capture stratum verifier-error"
    );
}

/// F5-1 persisted-row half · The Tier-A exempt blob row
/// carries only the static row's own content: static
/// source, exempt gate, no verifier, no LLM claim text, and
/// evidence equal to the representative's (sibling evidence
/// stays on the carried member in capture).
#[tokio::test]
async fn f5_1_exempt_blob_row_carries_no_llm_claim() {
    let root = tempdir("f5-1-blob");
    let h = harness_files(&root, "-----BEGIN RSA PRIVATE KEY-----\n", &[]).await;
    let prep = prep_for(&h).await;
    let finder = findings_body(&[item_ev(
        "blocking",
        "security",
        100,
        "LLM PEM CLAIM",
        60,
        59,
    )]);
    let client = FakeClient::laned_steps(
        vec![],
        vec![Step::Ok(resp(&finder, "finder-model"))],
        vec![],
        vec![],
    );
    let (result, capture) = run_engine(&client, &prep, &h.tools, &base_inputs(&h.cfg))
        .await
        .expect("f5-1 run");
    assert_invariant(&result);
    assert_eq!(rows(&result).len(), 1, "f5-1 one persisted row");
    let row = &rows(&result)[0];
    assert_eq!(
        row.source_finder, "static:core/private-key-block",
        "f5-1 blob row is the static row"
    );
    assert_eq!(
        row.gate,
        Some(GateStratum::StaticExempt),
        "f5-1 blob row exempt"
    );
    assert!(row.verifier.is_none(), "f5-1 blob row has no verifier");
    assert_eq!(
        row.title, "Private key material committed",
        "f5-1 blob title is the static row's"
    );
    assert!(
        !row.body.contains("LLM PEM CLAIM"),
        "f5-1 LLM body absent from blob row"
    );
    assert_eq!(capture.clusters.len(), 1, "f5-1 one capture cluster");
    let cluster = &capture.clusters[0];
    let cap_row = &cluster.representative;
    assert_eq!(
        cap_row.finding_id, row.id,
        "f5-1 capture row is the blob row"
    );
    assert_eq!(
        cap_row.evidence.len(),
        1,
        "f5-1 representative evidence is its own only"
    );
    assert_eq!(
        row.evidence, cap_row.evidence,
        "f5-1 blob evidence equals representative evidence"
    );
    assert_eq!(cluster.members.len(), 1, "f5-1 one carried member");
    assert_eq!(
        cluster.members[0].source_finder, "core/security",
        "f5-1 sibling carried as LLM member"
    );
    assert_eq!(
        cluster.members[0].confidence, 100,
        "f5-1 sibling is the LLM claim row"
    );
    assert!(
        !cap_row
            .evidence
            .iter()
            .any(|e| e.snippet.contains("line-59")),
        "f5-1 sibling evidence absent from representative"
    );
}

/// F5-6 capture-reason e2e · A marker on a guarded path
/// downgrades through the full wiring: blob Warning with
/// proposed Blocking, capture reason `static_path_guard`.
#[tokio::test]
async fn f5_6_guarded_marker_capture_reason() {
    let root = tempdir("f5-6-guard");
    let h = harness_files(&root, "", &[("docs/notes.md", "title\n<<<<<<< HEAD\n")]).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned_steps(vec![], vec![], vec![], vec![]);
    let (result, capture) = run_engine(&client, &prep, &h.tools, &base_inputs(&h.cfg))
        .await
        .expect("f5-6 run");
    assert_invariant(&result);
    assert_eq!(rows(&result).len(), 1, "f5-6 one persisted row");
    let row = &rows(&result)[0];
    assert_eq!(
        row.path.as_deref(),
        Some("docs/notes.md"),
        "f5-6 row is the guarded-path marker"
    );
    assert_eq!(
        row.severity,
        Severity::Warning,
        "f5-6 blob severity downgraded"
    );
    assert_eq!(
        row.proposed_severity,
        Some(Severity::Blocking),
        "f5-6 proposed severity preserved"
    );
    assert_eq!(
        row.gate,
        Some(GateStratum::StaticExempt),
        "f5-6 blob row exempt"
    );
    assert_eq!(capture.clusters.len(), 1, "f5-6 one capture cluster");
    assert_eq!(
        capture.clusters[0].representative.gate_reason, "static_path_guard",
        "f5-6 capture reason is the guard string"
    );
    assert_eq!(
        capture.clusters[0].representative.gate_secondary_reason, None,
        "f5-6 producer marking keeps the secondary field empty"
    );
}

/// F7 conjoining cell: one persisted exempt row
/// carries gate, verifier absence, static source and the
/// capture tier together.
#[tokio::test]
async fn f7_exempt_row_fields_conjoin() {
    let root = tempdir("f7");
    let h = harness(&root, true).await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned_steps(vec![], vec![], vec![], vec![]);
    let (result, capture) = run_engine(&client, &prep, &h.tools, &base_inputs(&h.cfg))
        .await
        .expect("f7 run");
    assert_invariant(&result);
    assert_eq!(rows(&result).len(), 1, "f7 one persisted row");
    let row = &rows(&result)[0];
    assert_eq!(
        row.gate,
        Some(GateStratum::StaticExempt),
        "f7 blob gate exempt"
    );
    assert!(row.verifier.is_none(), "f7 blob verifier absent");
    assert_eq!(
        row.source_finder, "static:core/merge-conflict-marker",
        "f7 blob source is the static rule"
    );
    let cluster = capture
        .clusters
        .iter()
        .find(|c| c.representative.finding_id == row.id)
        .expect("f7 capture cluster for blob row");
    assert_eq!(
        cluster.static_tier.as_deref(),
        Some("A"),
        "f7 capture tier set for the same row"
    );
}

/// Wiring: `run_engine` threads prep facts
/// onto the capture record and fills each lane row's
/// `examined_priority_count` from the tap read set ∩ the
/// priority set. Priority cap 4 of 6 reviewable files
/// (`max_calls` 10 → ceil(0.4 × 10)); the correctness lane
/// reads main + extra_a (priority) and extra_e (outside
/// the cap), so its count is 2.
#[tokio::test]
async fn v12_prep_facts_and_examined_priority_wired() {
    let root = tempdir("l2s5-wiring");
    let h = harness_files(
        &root,
        "",
        &[
            ("src/extra_a.rs", "pub fn a() {}\n"),
            ("src/extra_b.rs", "pub fn b() {}\n"),
            ("src/extra_c.rs", "pub fn c() {}\n"),
            ("src/extra_d.rs", "pub fn d() {}\n"),
            ("src/extra_e.rs", "pub fn e() {}\n"),
            ("Cargo.lock", "version = 3\n"),
        ],
    )
    .await;
    let prep = prep_for(&h).await;
    let client = FakeClient::laned_steps(
        vec![
            Step::Ok(tool_response(
                "c1",
                "read_file",
                r#"{"path":"src/main.rs"}"#,
            )),
            Step::Ok(tool_response(
                "c2",
                "read_file",
                r#"{"path":"src/extra_a.rs"}"#,
            )),
            Step::Ok(tool_response(
                "c3",
                "read_file",
                r#"{"path":"src/extra_e.rs"}"#,
            )),
            Step::Ok(resp(&findings_body(&[]), "finder-model")),
        ],
        vec![],
        vec![],
        vec![Step::Ok(resp(
            &verifier_body("confirmed", 95, "Confirmed by reread.", true),
            "verifier-model",
        ))],
    );
    let mut inputs = base_inputs(&h.cfg);
    inputs.use_tools = true;
    inputs.budgets.max_calls = 10;
    let (_result, capture) = run_engine(&client, &prep, &h.tools, &inputs)
        .await
        .expect("s5 wiring run");
    assert_eq!(capture.reviewable_files, 6, "six reviewable prep files");
    assert_eq!(
        capture.changed_files, 7,
        "raw count includes the skipped Cargo.lock"
    );
    assert_eq!(
        capture.total_churn,
        prep.reviewable_churn() as u32,
        "churn echoes the bucket-derivation input"
    );
    assert_eq!(capture.priority_set_size, 4, "cap is ceil(0.4 x calls)");
    assert!(capture.sampled, "priority set smaller than reviewable set");
    let row = capture
        .finder_lane_loop_stats
        .iter()
        .find(|row| row.lane == "core/correctness")
        .expect("correctness lane stats row present");
    assert_eq!(
        row.examined_priority_count, 2,
        "lane read main + extra_a inside the cap, extra_e outside"
    );
}
