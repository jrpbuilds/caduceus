//! Auto Review CI gate at discovery.
//!
//! Existing discovery tests keep `require_ci_pass: false`. These
//! cases opt in and mount combined-status + check-runs responses.

use caduceus::config::{Config, ForkPolicy, PublicationMode, ReviewConfig};
use caduceus::daemon::tick::review_discovery::{
    emit_skipped_ci_failed_for_tests, poll_review_step_for_tests, ADMITTED_EVENT, DISCOVERED_EVENT,
    SKIPPED_CI_FAILED_EVENT,
};
use caduceus::error::CaduceusError;
use caduceus::github::{Client, HttpCache};
use caduceus::infra::logging::build_test_subscriber;
use caduceus::repo::fork_quarantine::fork_quarantine_root;
use caduceus::review::RepositoryId;
use caduceus::state::review::ReviewStore;
use caduceus::worktree::GitRunner;
use serial_test::serial;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::process::Command;
use wiremock::matchers::{method, path, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::tempdir;

fn ar_gated() -> ReviewConfig {
    ReviewConfig {
        instruction: String::new(),
        show_spend: false,
        tool_batching: false,
        coverage_token_nudge: false,
        saturation_clean_exit_guard: false,
        checks_enabled: true,
        min_display_confidence: None,
        draft_pull_requests: false,
        rerun_command: "/caduceus review".to_string(),
        fork_policy: None,
        publication_mode: PublicationMode::Update,
        engine: caduceus::config::ReviewEngine::Oci,
        gate_mode: caduceus::config::GateMode::SeverityVerdict,
        require_ci_pass: true,
        cancel_if_merged: true,
        merge_poll_interval_seconds: 30,
        token_ceiling: 6_000_000,
        max_changed_files: caduceus::infra::config::DEFAULT_MAX_CHANGED_FILES,
        budget_preset: caduceus::config::BudgetPreset::Recommended,
        limits: caduceus::config::ExpertLimits::default(),
        usd_ceiling_micro: None,
        usd_pricing_lookup: false,
        usd_rates: Default::default(),
        usd_rate_sources: Default::default(),
    }
}

fn discovery_config(root: &Path, api_base: &str) -> Config {
    let mut cfg = Config::test_defaults(root);
    cfg.api_base = api_base.to_string();
    cfg.watched_repos = vec!["owner/r".to_string()];
    cfg.review = Some(ar_gated());
    cfg
}

fn review_store(state_dir: &Path) -> ReviewStore {
    ReviewStore::open(state_dir).expect("review store opens")
}

fn init_bare_remote(remote: &Path) -> (String, String, String) {
    std::fs::create_dir_all(remote).expect("mkdir");
    let status = Command::new("git")
        .args(["init", "--bare", "-b", "main"])
        .arg(remote)
        .status()
        .expect("git init");
    assert!(status.success());
    let work = remote.parent().unwrap().join("seed");
    std::fs::create_dir_all(&work).expect("workdir");
    let run = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(&work)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    run(&["init", "-b", "main"]);
    run(&["config", "user.email", "ci@example.com"]);
    run(&["config", "user.name", "CI"]);
    std::fs::write(work.join("a.txt"), "a").unwrap();
    run(&["add", "a.txt"]);
    run(&["commit", "-m", "A"]);
    let base = run(&["rev-parse", "HEAD"]);
    run(&["checkout", "-b", "feature"]);
    std::fs::write(work.join("b.txt"), "b").unwrap();
    run(&["add", "b.txt"]);
    run(&["commit", "-m", "B"]);
    let tip = run(&["rev-parse", "HEAD"]);
    run(&["remote", "add", "origin", &remote.display().to_string()]);
    run(&["push", "origin", "main"]);
    run(&["push", "origin", "feature"]);
    run(&["checkout", "main"]);
    run(&["checkout", "-b", "feature2"]);
    std::fs::write(work.join("c.txt"), "c").unwrap();
    run(&["add", "c.txt"]);
    run(&["commit", "-m", "C"]);
    let tip2 = run(&["rev-parse", "HEAD"]);
    run(&["push", "origin", "feature2"]);
    (base, tip, tip2)
}

fn pr_row(pr: u64, head: &str, base: &str) -> serde_json::Value {
    serde_json::json!({
        "number": pr,
        "title": "CI gate",
        "state": "open",
        "draft": false,
        "base": {"ref": "main", "sha": base, "repo": {"full_name": "owner/r"}},
        "head": {"ref": "feature", "sha": head, "repo": {"full_name": "owner/r"}},
    })
}

fn fork_pr_row(pr: u64, head: &str, base: &str) -> serde_json::Value {
    let mut row = pr_row(pr, head, base);
    row["head"]["repo"] = serde_json::json!({"full_name": "forkuser/r"});
    row
}

fn draft_row(pr: u64, head: &str, base: &str) -> serde_json::Value {
    let mut row = pr_row(pr, head, base);
    row["draft"] = serde_json::json!(true);
    row
}

fn empty_ci() -> (serde_json::Value, serde_json::Value) {
    (
        serde_json::json!({"state": "pending", "total_count": 0, "statuses": []}),
        serde_json::json!({"total_count": 0, "check_runs": []}),
    )
}

fn pending_ci() -> (serde_json::Value, serde_json::Value) {
    (
        serde_json::json!({"state": "pending", "total_count": 0, "statuses": []}),
        serde_json::json!({
            "total_count": 1,
            "check_runs": [{"status": "in_progress", "conclusion": null}]
        }),
    )
}

fn failed_ci() -> (serde_json::Value, serde_json::Value) {
    (
        serde_json::json!({"state": "pending", "total_count": 0, "statuses": []}),
        serde_json::json!({
            "total_count": 1,
            "check_runs": [{"status": "completed", "conclusion": "failure"}]
        }),
    )
}

fn green_ci() -> (serde_json::Value, serde_json::Value) {
    (
        serde_json::json!({"state": "success", "total_count": 1, "statuses": []}),
        serde_json::json!({
            "total_count": 1,
            "check_runs": [{"status": "completed", "conclusion": "success"}]
        }),
    )
}

struct GateHarness {
    cfg: Config,
    server: MockServer,
    store: ReviewStore,
    remote_dir: std::path::PathBuf,
    base_sha: String,
    tip_sha: String,
    tip2_sha: String,
}

impl GateHarness {
    async fn start(label: &str) -> Self {
        let root = tempdir(label);
        let server = MockServer::start().await;
        let mut cfg = discovery_config(&root, &server.uri());
        cfg.repo_storage_root = root.join("repos");
        cfg.git_timeout_seconds = 30;
        let remote_dir = root.join("origin.git");
        let (base_sha, tip_sha, tip2_sha) = init_bare_remote(&remote_dir);
        let store = review_store(&root.join("state"));
        Self {
            cfg,
            server,
            store,
            remote_dir,
            base_sha,
            tip_sha,
            tip2_sha,
        }
    }

    fn client(&self) -> Client {
        let cache = HttpCache::open(&self.cfg.state_dir).expect("cache");
        Client::with_cache(&self.cfg, cache).expect("client")
    }

    fn remote_url(&self) -> String {
        format!("file://{}", self.remote_dir.display())
    }

    async fn mount_pulls(&self, rows: Vec<serde_json::Value>) {
        Mock::given(method("GET"))
            .and(path("/repos/owner/r/pulls"))
            .respond_with(ResponseTemplate::new(200).set_body_json(rows))
            .mount(&self.server)
            .await;
    }

    async fn mount_ci(&self, sha: &str, status: serde_json::Value, checks: serde_json::Value) {
        Mock::given(method("GET"))
            .and(path(format!("/repos/owner/r/commits/{sha}/status")))
            .respond_with(ResponseTemplate::new(200).set_body_json(status))
            .mount(&self.server)
            .await;
        Mock::given(method("GET"))
            .and(path_regex(format!(
                r"^/repos/owner/r/commits/{sha}/check-runs"
            )))
            .respond_with(ResponseTemplate::new(200).set_body_json(checks))
            .mount(&self.server)
            .await;
    }

    async fn poll(&self) -> caduceus::daemon::tick::review_discovery::ReviewDiscoveryStats {
        let remote = self.remote_url();
        poll_review_step_for_tests(
            &["owner/r".to_string()],
            &self.client(),
            &self.cfg,
            &self.store,
            &GitRunner::new(&self.cfg),
            &move |_o, _r| Ok(remote.clone()),
            &|_repository: &RepositoryId, _head_repo: &str| {
                Box::pin(async { None })
                    as Pin<Box<dyn Future<Output = Option<String>> + Send + 'static>>
            },
        )
        .await
        .expect("step ok")
    }
}

#[tokio::test]
async fn no_checks_admits() {
    let h = GateHarness::start("ci-absent").await;
    h.mount_pulls(vec![pr_row(7, &h.tip_sha, &h.base_sha)])
        .await;
    let (st, ck) = empty_ci();
    h.mount_ci(&h.tip_sha, st, ck).await;
    let stats = h.poll().await;
    assert_eq!(stats.admitted, 1);
    assert_eq!(stats.skipped_ci_failed, 0);
}

#[tokio::test]
async fn pending_ci_admits_then_dedups() {
    // Fast-merge coverage: a head whose CI is still pending at
    // first sight admits immediately instead of waiting for a
    // green observation a quick merge can beat (the ready+green
    // window can be narrower than one poll). The next poll
    // dedups on the active queue entry (already-complete path).
    let h = GateHarness::start("ci-pending").await;
    h.mount_pulls(vec![pr_row(7, &h.tip_sha, &h.base_sha)])
        .await;
    let (st, ck) = pending_ci();
    h.mount_ci(&h.tip_sha, st, ck).await;
    let stats = h.poll().await;
    assert_eq!(stats.admitted, 1);
    assert_eq!(stats.discovered, 1);
    assert_eq!(h.store.review_queue_snapshot().unwrap().entries.len(), 1);
    let stats2 = h.poll().await;
    assert_eq!(stats2.skipped_already_complete, 1);
    assert_eq!(stats2.discovered, 0);
    assert_eq!(stats2.admitted, 0);
    assert_eq!(h.store.review_queue_snapshot().unwrap().entries.len(), 1);
}

#[test]
#[serial]
fn ci_failed_event_emits_structured_line() {
    let root = tempdir("ci-failed-event");
    let log_path = root.join("e.log");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .expect("open");
    let (writer, guard) = tracing_appender::non_blocking(file);
    let subscriber = build_test_subscriber(writer);
    tracing::subscriber::with_default(subscriber, || {
        emit_skipped_ci_failed_for_tests("o/r", 7, "abc");
    });
    drop(guard);
    let body = std::fs::read_to_string(&log_path).expect("read");
    assert!(
        body.contains(&format!("\"event\":\"{SKIPPED_CI_FAILED_EVENT}\"")),
        "{body}"
    );
    assert!(
        body.contains("\"level\":\"DEBUG\""),
        "CI-failed skip must be DEBUG so idle ticks stay quiet: {body}"
    );
}

#[tokio::test]
async fn failure_persists_then_rechecks_and_retains() {
    // A durable rejection no longer short-circuits later
    // polls before the CI gate — check runs mutate on rerun, so
    // each poll re-fetches. Still red: skipped as CI-failed again
    // (not already-complete) and the record is retained.
    let h = GateHarness::start("ci-fail").await;
    h.mount_pulls(vec![pr_row(7, &h.tip_sha, &h.base_sha)])
        .await;
    let (st, ck) = failed_ci();
    h.mount_ci(&h.tip_sha, st, ck).await;
    let stats = h.poll().await;
    assert_eq!(stats.skipped_ci_failed, 1);
    assert_eq!(stats.discovered, 0);
    assert_eq!(stats.admitted, 0);
    let repo = RepositoryId {
        owner: "owner".to_string(),
        repo: "r".to_string(),
    };
    let rejected = h.store.ci_rejected_head_shas(&repo, 7).unwrap();
    assert_eq!(rejected, vec![h.tip_sha.clone()]);

    let stats2 = h.poll().await;
    assert_eq!(
        stats2.skipped_ci_failed, 1,
        "recheck still red -> CI-failed skip"
    );
    assert_eq!(stats2.skipped_already_complete, 0);
    assert_eq!(stats2.discovered, 0);
    assert_eq!(stats2.admitted, 0);
    assert_eq!(stats2.ci_lookup_failed, 0);
    let rejected2 = h.store.ci_rejected_head_shas(&repo, 7).unwrap();
    assert_eq!(
        rejected2,
        vec![h.tip_sha.clone()],
        "rejection retained while red"
    );
}

#[tokio::test]
async fn rejected_head_rerun_green_clears_and_admits() {
    // The head was durably rejected under an
    // earlier (cancelled/transient) verdict; the same SHA's rerun
    // is green. The recheck must clear the record and admit.
    let h = GateHarness::start("ci-recheck-green").await;
    let repo = RepositoryId {
        owner: "owner".to_string(),
        repo: "r".to_string(),
    };
    h.store
        .record_ci_rejection(&repo, 7, &h.tip_sha)
        .expect("seed rejection");
    h.mount_pulls(vec![pr_row(7, &h.tip_sha, &h.base_sha)])
        .await;
    let (st, ck) = green_ci();
    h.mount_ci(&h.tip_sha, st, ck).await;
    let stats = h.poll().await;
    assert_eq!(stats.admitted, 1, "green rerun of rejected SHA admits");
    assert_eq!(stats.skipped_ci_failed, 0);
    assert!(
        h.store.ci_rejected_head_shas(&repo, 7).unwrap().is_empty(),
        "rejection cleared on green recheck"
    );
    assert_eq!(h.store.review_queue_snapshot().unwrap().entries.len(), 1);
}

#[tokio::test]
async fn cancelled_first_attempt_admits_without_rejection() {
    // Cancelled-first-attempt shape end-to-end: first attempt
    // cancelled within seconds of ready while a sibling check is
    // still running. The rollup is Pending (transient), which
    // admits — and crucially records no durable rejection.
    let h = GateHarness::start("ci-cancelled-first").await;
    h.mount_pulls(vec![pr_row(7, &h.tip_sha, &h.base_sha)])
        .await;
    let st = serde_json::json!({"state": "pending", "total_count": 0, "statuses": []});
    let ck = serde_json::json!({
        "total_count": 3,
        "check_runs": [
            {"status": "completed", "conclusion": "cancelled"},
            {"status": "completed", "conclusion": "cancelled"},
            {"status": "in_progress", "conclusion": null}
        ]
    });
    h.mount_ci(&h.tip_sha, st, ck).await;
    let stats = h.poll().await;
    assert_eq!(
        stats.admitted, 1,
        "cancelled-first-attempt shape admits as pending"
    );
    assert_eq!(stats.skipped_ci_failed, 0);
    let repo = RepositoryId {
        owner: "owner".to_string(),
        repo: "r".to_string(),
    };
    assert!(
        h.store.ci_rejected_head_shas(&repo, 7).unwrap().is_empty(),
        "transient cancelled verdict must not be durably recorded"
    );
}

#[tokio::test]
async fn later_green_sha_admits() {
    let h = GateHarness::start("ci-new-green").await;
    // Seed a prior red SHA rejection for a different head.
    let repo = RepositoryId {
        owner: "owner".to_string(),
        repo: "r".to_string(),
    };
    h.store
        .record_ci_rejection(&repo, 7, &h.base_sha)
        .expect("seed red");
    h.mount_pulls(vec![pr_row(7, &h.tip_sha, &h.base_sha)])
        .await;
    let (st, ck) = green_ci();
    h.mount_ci(&h.tip_sha, st, ck).await;
    let stats = h.poll().await;
    assert_eq!(stats.admitted, 1);
}

#[tokio::test]
async fn require_ci_pass_false_skips_commits_api() {
    let h = GateHarness::start("ci-off").await;
    let mut cfg = h.cfg.clone();
    cfg.review = Some(ReviewConfig {
        instruction: String::new(),
        show_spend: false,
        tool_batching: false,
        coverage_token_nudge: false,
        saturation_clean_exit_guard: false,
        checks_enabled: true,
        min_display_confidence: None,
        draft_pull_requests: false,
        rerun_command: "/caduceus review".to_string(),
        fork_policy: None,
        publication_mode: PublicationMode::Update,
        engine: caduceus::config::ReviewEngine::Oci,
        gate_mode: caduceus::config::GateMode::SeverityVerdict,
        require_ci_pass: false,
        cancel_if_merged: true,
        merge_poll_interval_seconds: 30,
        token_ceiling: 6_000_000,
        max_changed_files: caduceus::infra::config::DEFAULT_MAX_CHANGED_FILES,
        budget_preset: caduceus::config::BudgetPreset::Recommended,
        limits: caduceus::config::ExpertLimits::default(),
        usd_ceiling_micro: None,
        usd_pricing_lookup: false,
        usd_rates: Default::default(),
        usd_rate_sources: Default::default(),
    });
    // Even with a prior rejection, flag-off must admit without CI GETs.
    let repo = RepositoryId {
        owner: "owner".to_string(),
        repo: "r".to_string(),
    };
    h.store
        .record_ci_rejection(&repo, 7, &h.tip_sha)
        .expect("seed");
    h.mount_pulls(vec![pr_row(7, &h.tip_sha, &h.base_sha)])
        .await;
    Mock::given(method("GET"))
        .and(path_regex(r"^/repos/owner/r/commits/"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&h.server)
        .await;
    let remote = h.remote_url();
    let stats = poll_review_step_for_tests(
        &["owner/r".to_string()],
        &h.client(),
        &cfg,
        &h.store,
        &GitRunner::new(&cfg),
        &move |_o, _r| Ok(remote.clone()),
        &|_repository: &RepositoryId, _head_repo: &str| {
            Box::pin(async { None })
                as Pin<Box<dyn Future<Output = Option<String>> + Send + 'static>>
        },
    )
    .await
    .expect("ok");
    assert_eq!(stats.admitted, 1);
}

#[tokio::test]
async fn draft_skips_before_ci_call() {
    let h = GateHarness::start("ci-draft").await;
    h.mount_pulls(vec![draft_row(7, &h.tip_sha, &h.base_sha)])
        .await;
    Mock::given(method("GET"))
        .and(path_regex(r"^/repos/owner/r/commits/"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&h.server)
        .await;
    let stats = h.poll().await;
    assert_eq!(stats.skipped_draft, 1);
    assert_eq!(stats.admitted, 0);
}

#[tokio::test]
async fn allowed_fork_failed_ci_skips_before_quarantine() {
    let h = GateHarness::start("ci-fork-fail").await;
    let mut cfg = h.cfg.clone();
    cfg.review = Some(ReviewConfig {
        instruction: String::new(),
        show_spend: false,
        tool_batching: false,
        coverage_token_nudge: false,
        saturation_clean_exit_guard: false,
        checks_enabled: true,
        min_display_confidence: None,
        draft_pull_requests: false,
        rerun_command: "/caduceus review".to_string(),
        fork_policy: Some(ForkPolicy {
            allow_fork_prs: vec!["owner/r".to_string()],
        }),
        publication_mode: PublicationMode::Update,
        engine: caduceus::config::ReviewEngine::Oci,
        gate_mode: caduceus::config::GateMode::SeverityVerdict,
        require_ci_pass: true,
        cancel_if_merged: true,
        merge_poll_interval_seconds: 30,
        token_ceiling: 6_000_000,
        max_changed_files: caduceus::infra::config::DEFAULT_MAX_CHANGED_FILES,
        budget_preset: caduceus::config::BudgetPreset::Recommended,
        limits: caduceus::config::ExpertLimits::default(),
        usd_ceiling_micro: None,
        usd_pricing_lookup: false,
        usd_rates: Default::default(),
        usd_rate_sources: Default::default(),
    });
    h.mount_pulls(vec![fork_pr_row(7, &h.tip_sha, &h.base_sha)])
        .await;
    let (st, ck) = failed_ci();
    h.mount_ci(&h.tip_sha, st, ck).await;

    let remote = h.remote_url();
    let fork_remote = h.remote_url();
    let stats = poll_review_step_for_tests(
        &["owner/r".to_string()],
        &h.client(),
        &cfg,
        &h.store,
        &GitRunner::new(&cfg),
        &move |_o, _r| Ok(remote.clone()),
        &move |_repository: &RepositoryId, _head_repo: &str| {
            let url = fork_remote.clone();
            Box::pin(async move { Some(url) })
                as Pin<Box<dyn Future<Output = Option<String>> + Send + 'static>>
        },
    )
    .await
    .expect("ok");
    assert_eq!(stats.skipped_ci_failed, 1);
    assert_eq!(stats.discovered, 0);
    assert_eq!(stats.admitted, 0);
    assert!(h.store.review_queue_snapshot().unwrap().entries.is_empty());
    assert!(
        !fork_quarantine_root(&cfg.state_dir).exists(),
        "CI failure must not create a quarantine directory"
    );
}

#[tokio::test]
async fn pending_admission_consumes_budget() {
    let h = GateHarness::start("ci-budget").await;
    let mut cfg = h.cfg.clone();
    cfg.max_reviews_per_tick = 1;
    // A pending-CI head admits immediately (fast-merge coverage),
    // so it consumes the tick budget like any other admission:
    // the sibling candidate is budget-blocked this tick and
    // re-discovered next tick.
    h.mount_pulls(vec![
        pr_row(1, &h.tip_sha, &h.base_sha),
        pr_row(2, &h.tip2_sha, &h.base_sha),
    ])
    .await;
    let (st, ck) = pending_ci();
    h.mount_ci(&h.tip_sha, st, ck).await;
    let (st2, ck2) = empty_ci();
    h.mount_ci(&h.tip2_sha, st2, ck2).await;

    let remote = h.remote_url();
    let stats = poll_review_step_for_tests(
        &["owner/r".to_string()],
        &h.client(),
        &cfg,
        &h.store,
        &GitRunner::new(&cfg),
        &move |_o, _r| Ok(remote.clone()),
        &|_repository: &RepositoryId, _head_repo: &str| {
            Box::pin(async { None })
                as Pin<Box<dyn Future<Output = Option<String>> + Send + 'static>>
        },
    )
    .await
    .expect("ok");
    assert_eq!(stats.admitted, 1);
    assert!(
        stats.budget_exhausted,
        "the pending admission must spend the single budget slot"
    );
    // Identity, not just aggregates: the queued entry must be the
    // pending-CI head (PR 1), proving its admission spent the slot
    // rather than the sibling's absent-CI admission.
    let entries = h.store.review_queue_snapshot().unwrap().entries;
    assert_eq!(entries.len(), 1);
    let entry = entries.values().next().expect("one queued entry");
    assert_eq!(entry.target.pull_request, 1);
    assert_eq!(entry.target.head_sha, h.tip_sha);
}

#[tokio::test]
async fn unknown_rollup_defers_without_durable_record() {
    // Fail-closed: an envelope claiming unseen checks (total_count
    // 2, empty runs) rolls up Unknown — admission defers, nothing
    // queues, and no durable CI rejection is recorded (the next
    // poll re-evaluates).
    let h = GateHarness::start("ci-unknown").await;
    h.mount_pulls(vec![pr_row(7, &h.tip_sha, &h.base_sha)])
        .await;
    let st = serde_json::json!({"state": "pending", "total_count": 0, "statuses": []});
    let ck = serde_json::json!({"total_count": 2, "check_runs": []});
    h.mount_ci(&h.tip_sha, st, ck).await;
    let stats = h.poll().await;
    assert_eq!(stats.admitted, 0);
    assert_eq!(stats.ci_lookup_failed, 1);
    assert!(h.store.review_queue_snapshot().unwrap().entries.is_empty());
    let repo = RepositoryId {
        owner: "owner".to_string(),
        repo: "r".to_string(),
    };
    assert!(
        h.store.ci_rejected_head_shas(&repo, 7).unwrap().is_empty(),
        "unknown must not be recorded as a durable CI failure"
    );
}

#[tokio::test]
async fn check_run_500_skips_row_and_admits_sibling() {
    let h = GateHarness::start("ci-500").await;
    // Need two distinct SHAs — tip and mid. Create mid by amending.
    // Simpler: two PRs same tip; first CI 500, second absent.
    // Status for tip: first call 500 on check-runs only after status ok.
    h.mount_pulls(vec![
        pr_row(1, &h.tip_sha, &h.base_sha),
        pr_row(2, &h.base_sha, &h.base_sha),
    ])
    .await;
    // tip: status ok, check-runs 500
    Mock::given(method("GET"))
        .and(path(format!("/repos/owner/r/commits/{}/status", h.tip_sha)))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "state": "pending", "total_count": 0, "statuses": []
        })))
        .mount(&h.server)
        .await;
    Mock::given(method("GET"))
        .and(path_regex(format!(
            r"^/repos/owner/r/commits/{}/check-runs",
            h.tip_sha
        )))
        .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
        .mount(&h.server)
        .await;
    // base_sha used as second head: absent CI
    let (st, ck) = empty_ci();
    h.mount_ci(&h.base_sha, st, ck).await;

    let stats = h.poll().await;
    assert_eq!(stats.ci_lookup_failed, 1);
    assert_eq!(stats.admitted, 1);
}

#[tokio::test]
async fn http_403_aborts_step() {
    let h = GateHarness::start("ci-403").await;
    h.mount_pulls(vec![
        pr_row(1, &h.tip_sha, &h.base_sha),
        pr_row(2, &h.base_sha, &h.base_sha),
    ])
    .await;
    Mock::given(method("GET"))
        .and(path(format!("/repos/owner/r/commits/{}/status", h.tip_sha)))
        .respond_with(ResponseTemplate::new(403).set_body_string("forbidden"))
        .mount(&h.server)
        .await;

    let remote = h.remote_url();
    let err = poll_review_step_for_tests(
        &["owner/r".to_string()],
        &h.client(),
        &h.cfg,
        &h.store,
        &GitRunner::new(&h.cfg),
        &move |_o, _r| Ok(remote.clone()),
        &|_repository: &RepositoryId, _head_repo: &str| {
            Box::pin(async { None })
                as Pin<Box<dyn Future<Output = Option<String>> + Send + 'static>>
        },
    )
    .await
    .expect_err("403 aborts");
    assert!(
        matches!(err, CaduceusError::GitHubApi { status: 403, .. }),
        "got {err:?}"
    );
    assert!(h.store.review_queue_snapshot().unwrap().entries.is_empty());
    let repo = RepositoryId {
        owner: "owner".to_string(),
        repo: "r".to_string(),
    };
    assert!(h.store.ci_rejected_head_shas(&repo, 1).unwrap().is_empty());
}

#[tokio::test]
async fn rate_limit_on_ci_aborts_without_write() {
    let h = GateHarness::start("ci-rl").await;
    h.mount_pulls(vec![pr_row(7, &h.tip_sha, &h.base_sha)])
        .await;
    let reset = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 600;
    Mock::given(method("GET"))
        .and(path(format!("/repos/owner/r/commits/{}/status", h.tip_sha)))
        .respond_with(
            ResponseTemplate::new(403)
                .insert_header("X-RateLimit-Remaining", "0")
                .insert_header("X-RateLimit-Reset", reset.to_string())
                .insert_header("X-RateLimit-Limit", "5000")
                .set_body_string("API rate limit exceeded"),
        )
        .mount(&h.server)
        .await;

    let remote = h.remote_url();
    let err = poll_review_step_for_tests(
        &["owner/r".to_string()],
        &h.client(),
        &h.cfg,
        &h.store,
        &GitRunner::new(&h.cfg),
        &move |_o, _r| Ok(remote.clone()),
        &|_repository: &RepositoryId, _head_repo: &str| {
            Box::pin(async { None })
                as Pin<Box<dyn Future<Output = Option<String>> + Send + 'static>>
        },
    )
    .await
    .expect_err("rate limit");
    assert!(matches!(err, CaduceusError::RateLimited { .. }));
}

#[tokio::test]
async fn w_b11_own_check_failure_only_admits_without_rejection() {
    // Self-exclusion: Caduceus's own failed check run must
    // never reach the gate — admitted, no durable rejection.
    let h = GateHarness::start("ci-own-failure").await;
    h.mount_pulls(vec![pr_row(7, &h.tip_sha, &h.base_sha)])
        .await;
    let (st, _ck) = empty_ci();
    let checks = serde_json::json!({
        "total_count": 1,
        "check_runs": [{
            "status": "completed",
            "conclusion": "failure",
            "name": "caduceus-review",
            "app": {"id": 6214891, "slug": "caduceus-review"}
        }]
    });
    h.mount_ci(&h.tip_sha, st, checks).await;
    let stats = h.poll().await;
    assert_eq!(stats.admitted, 1);
    assert_eq!(stats.skipped_ci_failed, 0);
    let repo = RepositoryId {
        owner: "owner".to_string(),
        repo: "r".to_string(),
    };
    let rejected = h.store.ci_rejected_head_shas(&repo, 7).unwrap();
    assert!(
        rejected.is_empty(),
        "own failure records no durable rejection: {rejected:?}"
    );
}

#[tokio::test]
async fn w_b12_other_app_failure_still_rejects_durably() {
    // Conjunct: another App's run (even named caduceus-review)
    // counts normally — durable rejection recorded.
    let h = GateHarness::start("ci-other-failure").await;
    h.mount_pulls(vec![pr_row(7, &h.tip_sha, &h.base_sha)])
        .await;
    let (st, _ck) = empty_ci();
    let checks = serde_json::json!({
        "total_count": 1,
        "check_runs": [{
            "status": "completed",
            "conclusion": "failure",
            "name": "caduceus-review",
            "app": {"id": 999, "slug": "other-app"}
        }]
    });
    h.mount_ci(&h.tip_sha, st, checks).await;
    let stats = h.poll().await;
    assert_eq!(stats.skipped_ci_failed, 1);
    assert_eq!(stats.admitted, 0);
    let repo = RepositoryId {
        owner: "owner".to_string(),
        repo: "r".to_string(),
    };
    let rejected = h.store.ci_rejected_head_shas(&repo, 7).unwrap();
    assert_eq!(rejected, vec![h.tip_sha.clone()]);
}

#[tokio::test]
#[serial]
async fn rejected_fork_head_green_recheck_clears_and_admits() {
    let h = GateHarness::start("ci-fork-recheck-green").await;
    let mut cfg = h.cfg.clone();
    cfg.review = Some(ReviewConfig {
        instruction: String::new(),
        show_spend: false,
        tool_batching: false,
        coverage_token_nudge: false,
        saturation_clean_exit_guard: false,
        checks_enabled: true,
        min_display_confidence: None,
        draft_pull_requests: false,
        rerun_command: "/caduceus review".to_string(),
        fork_policy: Some(ForkPolicy {
            allow_fork_prs: vec!["owner/r".to_string()],
        }),
        publication_mode: PublicationMode::Update,
        engine: caduceus::config::ReviewEngine::Oci,
        gate_mode: caduceus::config::GateMode::SeverityVerdict,
        require_ci_pass: true,
        cancel_if_merged: true,
        merge_poll_interval_seconds: 30,
        token_ceiling: 6_000_000,
        max_changed_files: caduceus::infra::config::DEFAULT_MAX_CHANGED_FILES,
        budget_preset: caduceus::config::BudgetPreset::Recommended,
        limits: caduceus::config::ExpertLimits::default(),
        usd_ceiling_micro: None,
        usd_pricing_lookup: false,
        usd_rates: Default::default(),
        usd_rate_sources: Default::default(),
    });
    let repo = RepositoryId {
        owner: "owner".to_string(),
        repo: "r".to_string(),
    };
    h.store
        .record_ci_rejection(&repo, 7, &h.tip_sha)
        .expect("seed rejection");
    h.mount_pulls(vec![fork_pr_row(7, &h.tip_sha, &h.base_sha)])
        .await;
    let (st, ck) = green_ci();
    h.mount_ci(&h.tip_sha, st, ck).await;

    let remote = h.remote_url();
    let fork_remote = h.remote_url();
    let log = tempfile::NamedTempFile::new().expect("event log");
    let writer = std::sync::Mutex::new(log.reopen().expect("event writer"));
    let _guard = tracing::subscriber::set_default(build_test_subscriber(writer));
    tracing::callsite::rebuild_interest_cache();
    let stats = poll_review_step_for_tests(
        &["owner/r".to_string()],
        &h.client(),
        &cfg,
        &h.store,
        &GitRunner::new(&cfg),
        &move |_o, _r| Ok(remote.clone()),
        &move |_repository: &RepositoryId, _head_repo: &str| {
            let url = fork_remote.clone();
            Box::pin(async move { Some(url) })
                as Pin<Box<dyn Future<Output = Option<String>> + Send + 'static>>
        },
    )
    .await
    .expect("ok");
    assert_eq!(stats.admitted, 1, "green fork recheck admits");
    assert!(
        h.store.ci_rejected_head_shas(&repo, 7).unwrap().is_empty(),
        "fork durable rejection cleared when rollup is no longer failing"
    );

    let body = std::fs::read_to_string(log.path()).expect("read events");
    let events: Vec<_> = body
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("JSON log"))
        .filter(|line| {
            line["fields"]["event"]
                .as_str()
                .is_some_and(|name| name.starts_with("review_"))
        })
        .collect();
    let names: Vec<_> = events
        .iter()
        .map(|line| line["fields"]["event"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [DISCOVERED_EVENT, ADMITTED_EVENT],
        "fork event sequence"
    );
    for line in events {
        let fields = &line["fields"];
        assert_eq!(line["level"], "INFO");
        assert_eq!(fields["repo"], "owner/r");
        assert_eq!(fields["pr"], 7);
        assert_eq!(fields["head_sha"], h.tip_sha);
    }
}
