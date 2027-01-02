//! Review dispatch through the real tick and the individual claim seam.
//! All remotes and provider responses are local to each test.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use caduceus::config::Config;
use caduceus::daemon::tick::per_review::{
    loop_budgets_for_prep, REVIEW_EXECUTION_FAILED_EVENT, REVIEW_FAILED_VERDICT_EVENT,
    REVIEW_PASSED_EVENT, REVIEW_RETRY_SCHEDULED_EVENT, REVIEW_STARTED_EVENT,
    REVIEW_WORKER_COMPLETED_EVENT,
};
use caduceus::error::CaduceusResult;
use caduceus::executor::SupervisorOutcome;
use caduceus::executor::{Executor, ExecutorOutcome, ExecutorSpec};
use caduceus::github::{Client, HttpCache};
use caduceus::infra::logging::build_test_subscriber;
use caduceus::meta::TickOutcome;
use caduceus::orchestration::{ReviewRunGuard, Services, SystemClock};
use caduceus::repo::{BareMirror, ForkQuarantine};
use caduceus::review::engine::prep::{parse_added_lines, ChangedFile, PrepBundle};
use caduceus::review::{RepositoryId, ReviewTarget};
use caduceus::scheduler::circuit::{CircuitConfig, CircuitState, CircuitStore};
use caduceus::scheduler::{DrainConfig, Pool, PoolState};
use caduceus::state::review::{
    ClaimedReview, EnqueueReason, ReviewEnqueueOutcome, ReviewHistoryRow, ReviewPhase,
    ReviewQueueEntry, ReviewStore,
};
use caduceus::worker::prompt::PROMPT_FILENAME;
use caduceus::worktree::GitRunner;
use serde_json::json;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[path = "../fixtures/mod.rs"]
mod fixtures;
#[path = "../fixtures/git_remote.rs"]
pub mod git_remote;
#[path = "../fixtures/review_support.rs"]
pub mod review_support;

use fixtures::tempdir;
use git_remote::init_bare_remote_with_feature;

// ---------------------------------------------------------------------------
// Git fixtures
// ---------------------------------------------------------------------------

/// Add a child commit of `parent` whose tree carries one file of
/// `bytes` bytes, and point `refs/heads/feature` at it. Returns the
/// new OID. The resulting `git diff <merge_base> <head>` exceeds
/// `MAX_REVIEW_DIFF_BYTES` (1 MiB), so the prompt builder skips it.
fn add_big_blob_commit(path: &Path, parent: &str, bytes: usize) -> String {
    let run = |cmd: &mut Command| {
        let output = cmd.output().expect("spawn command");
        assert!(
            output.status.success(),
            "command failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let blob_file = tempdir("bigblob").join("blob");
    let content = "a".repeat(bytes);
    std::fs::write(&blob_file, &content).expect("write big blob file");
    let blob = {
        let output = Command::new("git")
            .current_dir(path)
            .args([
                "hash-object",
                "-w",
                "-t",
                "blob",
                blob_file.to_str().expect("blob path is utf8"),
            ])
            .output()
            .expect("hash-object blob");
        assert!(
            output.status.success(),
            "hash-object blob failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };
    let _ = std::fs::remove_file(&blob_file);
    let tree_input = format!("100644 blob {blob}\tbig.txt\n");
    let tree = {
        use std::io::Write as _;
        let mut child = Command::new("git")
            .current_dir(path)
            .arg("mktree")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("mktree spawn");
        child
            .stdin
            .as_mut()
            .expect("mktree stdin")
            .write_all(tree_input.as_bytes())
            .expect("write mktree input");
        let output = child.wait_with_output().expect("mktree output");
        assert!(
            output.status.success(),
            "mktree failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };
    let commit = {
        let output = Command::new("git")
            .current_dir(path)
            .args(["commit-tree", &tree, "-p", parent, "-m", "big blob commit"])
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .expect("commit-tree big");
        assert!(
            output.status.success(),
            "commit-tree big failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };
    run(Command::new("git")
        .current_dir(path)
        .args(["update-ref", "refs/heads/feature", &commit]));
    commit
}

/// Tier-A static trigger line (private-key rule fires on any
/// added line), mirroring the lanes_test deadline cells. Split
/// literal: header text only, no key material.
const STATIC_TRIGGER_LINE: &str = concat!(
    "const KEY: &str = \"-----BEGIN RSA PRIVATE ",
    "KEY-----\";\n",
);

/// Add a child commit of `parent` whose tree carries one text
/// file `name` with `content`, pointed at by `refs/heads/feature`.
/// Returns the new OID.
fn add_text_file_commit(path: &Path, parent: &str, name: &str, content: &str) -> String {
    let run = |cmd: &mut Command| {
        let output = cmd.output().expect("spawn command");
        assert!(
            output.status.success(),
            "command failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let blob = {
        use std::io::Write as _;
        let mut child = Command::new("git")
            .current_dir(path)
            .args(["hash-object", "-w", "-t", "blob", "--stdin"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("hash-object spawn");
        child
            .stdin
            .as_mut()
            .expect("hash-object stdin")
            .write_all(content.as_bytes())
            .expect("hash-object write");
        let output = child.wait_with_output().expect("hash-object output");
        assert!(
            output.status.success(),
            "hash-object failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };
    let tree_input = format!("100644 blob {blob}\t{name}\n");
    let tree = {
        use std::io::Write as _;
        let mut child = Command::new("git")
            .current_dir(path)
            .arg("mktree")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("mktree spawn");
        child
            .stdin
            .as_mut()
            .expect("mktree stdin")
            .write_all(tree_input.as_bytes())
            .expect("mktree write");
        let output = child.wait_with_output().expect("mktree output");
        assert!(
            output.status.success(),
            "mktree failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };
    let commit = {
        let output = Command::new("git")
            .current_dir(path)
            .args(["commit-tree", &tree, "-p", parent, "-m", "text file commit"])
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .expect("commit-tree text");
        assert!(
            output.status.success(),
            "commit-tree text failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };
    run(Command::new("git")
        .current_dir(path)
        .args(["update-ref", "refs/heads/feature", &commit]));
    commit
}

/// Remote whose feature diff adds a tier-A trigger line, so a
/// review mints a static finding even when every finder lane
/// fails (L4 S5 static-only guard pin).
fn fresh_remote_static_trigger(label: &str) -> (PathBuf, String, String) {
    let root = tempdir(label);
    let remote_dir = root.join("remote.git");
    let (base_sha, _mid, tip_sha) = init_bare_remote_with_feature(&remote_dir);
    let head_sha = add_text_file_commit(&remote_dir, &tip_sha, "main.rs", STATIC_TRIGGER_LINE);
    (remote_dir, base_sha, head_sha)
}

// ---------------------------------------------------------------------------
// Mock executor (closure-driven, `Services::for_tests` seam)
// ---------------------------------------------------------------------------

struct MockExecutor<F> {
    f: F,
}

impl<F> Executor for MockExecutor<F>
where
    F: Fn(&ExecutorSpec) -> ExecutorOutcome + Send + Sync,
{
    fn run<'a>(
        &'a self,
        spec: &'a ExecutorSpec,
    ) -> Pin<Box<dyn Future<Output = CaduceusResult<ExecutorOutcome>> + Send + 'a>> {
        let outcome = (self.f)(spec);
        Box::pin(async move { Ok(outcome) })
    }
}

/// Async executor that waits for `spec.cancellation` (or a timeout)
/// and returns a cancelled executor outcome. Used for in-flight
/// merge-kill tests.
struct AwaitCancelExecutor {
    started: Arc<AtomicBool>,
}

impl Executor for AwaitCancelExecutor {
    fn run<'a>(
        &'a self,
        spec: &'a ExecutorSpec,
    ) -> Pin<Box<dyn Future<Output = CaduceusResult<ExecutorOutcome>> + Send + 'a>> {
        let started = Arc::clone(&self.started);
        let cancel = spec.cancellation.clone();
        let result_path = spec.worktree.join("worker-result.json");
        Box::pin(async move {
            started.store(true, Ordering::Release);
            let _ = tokio::time::timeout(Duration::from_secs(5), cancel.cancelled()).await;
            Ok(ExecutorOutcome {
                outcome: SupervisorOutcome {
                    status: 130,
                    signaled: true,
                    timed_out: false,
                    cancelled: true,
                    disk_pressure: false,
                },
                result_path,
                image_digest: None,
                image_repo_digest: None,
                image_pin_digest: None,
            })
        })
    }
}

fn ok_outcome(result_path: PathBuf) -> ExecutorOutcome {
    ExecutorOutcome {
        outcome: SupervisorOutcome {
            status: 0,
            signaled: false,
            timed_out: false,
            cancelled: false,
            disk_pressure: false,
        },
        result_path,
        image_digest: None,
        image_repo_digest: None,
        image_pin_digest: None,
    }
}

// ---------------------------------------------------------------------------
// Claim fixture: real local remote + mirror + seeded review entry
// ---------------------------------------------------------------------------

struct ClaimFixture {
    server: MockServer,
    cfg: Config,
    llm_retry_base_delay: Option<Duration>,
    client: Arc<Client>,
    store: Arc<ReviewStore>,
    claimed: ClaimedReview,
    runner: GitRunner,
    pool: Arc<Pool>,
    remote_dir: PathBuf,
}

impl ClaimFixture {
    fn new_guard(&self) -> ReviewRunGuard {
        ReviewRunGuard::new(
            self.claimed.claim.clone(),
            Arc::clone(&self.store),
            self.cfg.state_dir.join("processor.log"),
            self.claimed.entry.target.clone(),
            self.runner.clone(),
        )
    }

    fn resolve_remote(&self) -> caduceus::daemon::tick::per_review::RemoteResolver {
        let url = format!("file://{}", self.remote_dir.display());
        Arc::new(move |_owner: &str, _repo: &str| Ok(url.clone()))
    }
}

fn claim_config(root: &Path, server: &MockServer) -> Config {
    let mut cfg = Config::test_defaults(root);
    cfg.api_base = server.uri();
    cfg.watched_repos = vec!["owner/r".to_string()];
    cfg.review = Some(review_support::oci_without_ci());
    cfg.git_timeout_seconds = 30;
    cfg
}

async fn claim_fixture(
    label: &str,
    remote_dir: PathBuf,
    base_sha: String,
    head_sha: String,
    pr_row: serde_json::Value,
) -> ClaimFixture {
    let root = tempdir(label);
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/r/pulls/7"))
        .respond_with(ResponseTemplate::new(200).set_body_json(pr_row))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/r/issues/7/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;

    let cfg = claim_config(&root, &server);

    let cache = HttpCache::open(&cfg.state_dir).expect("http cache opens");
    let client = Arc::new(Client::with_cache(&cfg, cache).expect("client builds"));

    let store = Arc::new(ReviewStore::open(&cfg.state_dir).expect("review store opens"));
    store
        .enqueue_review(&ReviewTarget {
            repository: repo_id(),
            pull_request: 7,
            head_sha: head_sha.clone(),
            base_sha: base_sha.clone(),
            base_ref: "main".to_string(),
            merge_base: base_sha.clone(),
        })
        .expect("enqueue review target");
    let claimed = store
        .acquire_next_review("RUN-1", std::process::id(), chrono::Utc::now())
        .expect("acquire")
        .expect("eligible review entry");

    let runner = GitRunner::new(&cfg);
    let pool = Arc::new(
        Pool::new(
            cfg.worker_parallelism,
            DrainConfig::from_seconds_and_ms(cfg.drain_timeout_seconds, cfg.backpressure_budget_ms),
        )
        .with_lease_store_dir(
            cfg.state_dir.clone(),
            std::time::Duration::from_secs(cfg.worker_lease_ttl_seconds),
        ),
    );

    ClaimFixture {
        server,
        cfg,
        llm_retry_base_delay: None,
        client,
        store,
        claimed,
        runner,
        pool,
        remote_dir,
    }
}

fn repo_id() -> RepositoryId {
    RepositoryId {
        owner: "owner".to_string(),
        repo: "r".to_string(),
    }
}

fn pr_row_open(head_sha: &str) -> serde_json::Value {
    json!({
        "number": 7,
        "title": "Feature",
        "state": "open",
        "merged": false,
        "draft": false,
        "user": {"login": "author"},
        "base": {"ref": "main", "sha": "a", "repo": {"full_name": "owner/r"}},
        "head": {"ref": "feature", "sha": head_sha, "repo": {"full_name": "owner/r"}}
    })
}

fn pr_row_merged(head_sha: &str) -> serde_json::Value {
    json!({
        "number": 7,
        "title": "Feature",
        "state": "closed",
        "merged": true,
        "merged_at": "2026-09-07T12:00:00Z",
        "merge_commit_sha": "ff00ff",
        "draft": false,
        "user": {"login": "author"},
        "base": {"ref": "main", "sha": "a", "repo": {"full_name": "owner/r"}},
        "head": {"ref": "feature", "sha": head_sha, "repo": {"full_name": "owner/r"}}
    })
}

fn pr_row_closed_unmerged(head_sha: &str) -> serde_json::Value {
    json!({
        "number": 7,
        "title": "Feature",
        "state": "closed",
        "merged": false,
        "draft": false,
        "user": {"login": "author"},
        "base": {"ref": "main", "sha": "a", "repo": {"full_name": "owner/r"}},
        "head": {"ref": "feature", "sha": head_sha, "repo": {"full_name": "owner/r"}}
    })
}

fn queue_entry(store: &ReviewStore) -> ReviewQueueEntry {
    store
        .review_queue_snapshot()
        .expect("review queue snapshot")
        .entries
        .values()
        .find(|e| e.target.pull_request == 7)
        .expect("review entry for PR 7")
        .clone()
}

fn history_rows(store: &ReviewStore) -> Vec<ReviewHistoryRow> {
    store
        .history_for_pull_request(&repo_id(), 7)
        .expect("history rows")
}

fn result_json_pass() -> serde_json::Value {
    json!({
        "schema_version": 1,
        "status": "success",
        "review": {
            "verdict": "pass",
            "summary": "Looks good",
            "findings": []
        }
    })
}

fn result_json_fail() -> serde_json::Value {
    json!({
        "schema_version": 1,
        "status": "success",
        "review": {
            "verdict": "fail",
            "summary": "Blocking issue",
            "findings": [
                {
                    "severity": "blocking",
                    "title": "t",
                    "body": "b",
                    "path": null,
                    "line": null,
                    "remediation": null
                }
            ]
        }
    })
}

/// Run the claim seam against the fixture with the given executor,
/// claimed review, and remote resolver.
async fn run_claim_for_claimed(
    fixture: &ClaimFixture,
    claimed: &ClaimedReview,
    guard: &mut ReviewRunGuard,
    executor: Arc<dyn Executor>,
    resolve_remote: caduceus::daemon::tick::per_review::RemoteResolver,
) -> CaduceusResult<TickOutcome> {
    let services = Services::for_tests(
        Arc::new(SystemClock),
        Arc::clone(&fixture.client),
        fixture.runner.clone(),
        executor,
        Arc::clone(&fixture.pool),
    );
    let admit = fixture
        .pool
        .admit("repo:owner/r", "owner/r")
        .await
        .expect("pool admits under cap");
    caduceus::daemon::tick::per_review::run_review_claim_for_tests(
        fixture.cfg.clone(),
        &services,
        Arc::clone(&fixture.client),
        fixture.store.as_ref(),
        claimed.clone(),
        guard,
        CancellationToken::new(),
        &mut None,
        admit,
        resolve_remote,
    )
    .await
}

/// Run the claim seam against the fixture's first claim with the
/// fixture's default resolver.
async fn run_claim_for(
    fixture: &ClaimFixture,
    guard: &mut ReviewRunGuard,
    executor: Arc<dyn Executor>,
) -> CaduceusResult<TickOutcome> {
    run_claim_for_claimed(
        fixture,
        &fixture.claimed,
        guard,
        executor,
        fixture.resolve_remote(),
    )
    .await
}

/// Build a fresh local remote and return its dir + `(base, mid, tip)`.
fn fresh_remote(label: &str) -> (PathBuf, String, String, String) {
    let root = tempdir(label);
    let remote_dir = root.join("remote.git");
    let (a, b, c) = init_bare_remote_with_feature(&remote_dir);
    (remote_dir, a, b, c)
}

struct BlockingExecutor {
    starts: mpsc::UnboundedSender<(u64, oneshot::Sender<()>)>,
    active: AtomicUsize,
    peak: AtomicUsize,
}

impl Executor for BlockingExecutor {
    fn run<'a>(
        &'a self,
        spec: &'a ExecutorSpec,
    ) -> Pin<Box<dyn Future<Output = CaduceusResult<ExecutorOutcome>> + Send + 'a>> {
        Box::pin(async move {
            let caduceus::executor::WorkTarget::PullRequest(target) = &spec.target else {
                panic!("unexpected issue worker");
            };
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(active, Ordering::SeqCst);
            let (release, wait) = oneshot::channel();
            self.starts.send((target.pull_request, release)).unwrap();
            wait.await.expect("worker released by test");
            let path = spec.worktree.join("worker-result.json");
            std::fs::write(&path, result_json_pass().to_string())?;
            self.active.fetch_sub(1, Ordering::SeqCst);
            Ok(ok_outcome(path))
        })
    }
}

async fn seed_tick_reviews(cfg: &Config, server: &MockServer, runner: &GitRunner) -> ReviewStore {
    let (remote, base, _, head) = fresh_remote("tick-overlap-git");
    let local = format!("file://{}", remote.display());
    // Only this mirror rewrites the tick's derived HTTPS URL. Warm it before concurrent fetches.
    let mirror = BareMirror::ensure(runner, cfg, "owner", "r", &local, "main")
        .await
        .unwrap();
    mirror.fetch_sha(runner, &head).await.unwrap();
    let https = caduceus::worktree::git_https_remote(&cfg.api_base, "owner", "r").unwrap();
    fixtures::git_in(
        &mirror.path,
        &[
            "config",
            "--local",
            &format!("url.{local}.insteadOf"),
            &https,
        ],
    );

    for route in ["issues", "pulls"] {
        Mock::given(method("GET"))
            .and(path(format!("/repos/owner/r/{route}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(server)
            .await;
    }
    let store = ReviewStore::open(&cfg.state_dir).unwrap();
    for pr in 1..=3 {
        store
            .enqueue_review(&ReviewTarget {
                repository: repo_id(),
                pull_request: pr,
                head_sha: head.clone(),
                base_sha: base.clone(),
                base_ref: "main".to_string(),
                merge_base: base.clone(),
            })
            .unwrap();
        let mut row = pr_row_open(&head);
        row["number"] = json!(pr);
        row["base"]["sha"] = json!(base);
        Mock::given(method("GET"))
            .and(path(format!("/repos/owner/r/pulls/{pr}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(row))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/repos/owner/r/issues/{pr}/comments")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(server)
            .await;
    }
    store
}

#[tokio::test]
#[serial_test::serial]
async fn tick_overlaps_two_reviews_and_waits_for_a_join_before_the_third() {
    let server = MockServer::start().await;
    let mut cfg = claim_config(&tempdir("tick-overlap"), &server);
    cfg.sandbox = None;
    cfg.worker_parallelism = 2;
    cfg.per_repo_parallelism = 2;
    cfg.max_reviews_per_tick = 3;
    cfg.review_mut().unwrap().cancel_if_merged = false;
    let runner = GitRunner::new(&cfg);
    let store = seed_tick_reviews(&cfg, &server, &runner).await;
    let pool = caduceus::tick::build_worker_pool(&cfg);
    let (starts, mut started) = mpsc::unbounded_channel();
    let executor = Arc::new(BlockingExecutor {
        starts,
        active: AtomicUsize::new(0),
        peak: AtomicUsize::new(0),
    });
    let cache = HttpCache::open(&cfg.state_dir).unwrap();
    let services = Services::for_tests(
        Arc::new(SystemClock),
        Arc::new(Client::with_cache(&cfg, cache).unwrap()),
        runner,
        executor.clone(),
        pool.clone(),
    );
    let leases = caduceus::state::store::open_in(&cfg.state_dir).unwrap();
    let check_workers = |running: &[u64], done: &[u64]| {
        let queue = store.review_queue_snapshot().unwrap();
        assert_eq!(queue.entries.len(), 3);
        for (key, entry) in queue.entries {
            let pr = entry.target.pull_request;
            let lease = leases.query_row(
                "SELECT state FROM leases WHERE issue_key = ?1",
                [format!("repo:{key}")],
                |row| row.get::<_, String>(0),
            );
            if running.contains(&pr) {
                assert_eq!(entry.phase, ReviewPhase::InProgress);
                assert_eq!(lease.unwrap(), "held");
            } else if done.contains(&pr) {
                assert_eq!(entry.phase, ReviewPhase::Done);
                assert_eq!(lease.unwrap(), "released");
                assert_eq!(
                    store
                        .history_for_pull_request(&repo_id(), pr)
                        .unwrap()
                        .len(),
                    1
                );
            } else {
                assert_eq!(entry.phase, ReviewPhase::Queued);
                assert_eq!(entry.next_attempt_at, None, "cap must wait without requeue");
                assert!(matches!(lease, Err(rusqlite::Error::QueryReturnedNoRows)));
            }
            assert_eq!(entry.attempts, 0);
        }
        assert_eq!(executor.active.load(Ordering::SeqCst), running.len());
    };

    let tick = caduceus::tick::tick(
        cfg.clone(),
        services,
        pool.clone(),
        CancellationToken::new(),
    );
    let drive = async {
        let (first, release_first) = started.recv().await.unwrap();
        let (second, release_second) = started.recv().await.unwrap();
        assert_ne!(first, second);
        assert_eq!(pool.state(), PoolState::Saturated);
        check_workers(&[first, second], &[]);
        release_first.send(()).unwrap();
        let (third, release_third) = started.recv().await.unwrap();
        assert!(![first, second].contains(&third));
        check_workers(&[second, third], &[first]);
        release_second.send(()).unwrap();
        release_third.send(()).unwrap();
    };
    let (outcome, ()) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(async { tick.await.expect("dispatch tick") }, drive)
    })
    .await
    .unwrap_or_else(|_| panic!("tick stalled: {:?}", store.review_queue_snapshot()));
    assert_eq!(outcome, TickOutcome::Processed);
    assert_eq!(executor.peak.load(Ordering::SeqCst), 2);
    assert_eq!(pool.state(), PoolState::Idle);
    check_workers(&[], &[1, 2, 3]);
    assert_eq!(
        std::fs::read_dir(cfg.state_dir.join("review-claims"))
            .unwrap()
            .count(),
        0
    );
}

// ---------------------------------------------------------------------------
// Happy paths
// ---------------------------------------------------------------------------

#[tokio::test]
#[serial_test::serial]
async fn happy_pass_completes_done_with_history() {
    let (remote_dir, base_sha, _mid, head_sha) = fresh_remote("claim-pass-git");
    let mock: Arc<dyn Executor> = Arc::new(MockExecutor {
        f: move |spec: &ExecutorSpec| {
            // TrustedHost result path: `<worktree>/worker-result.json`.
            let result_path = spec.worktree.join("worker-result.json");
            std::fs::write(&result_path, result_json_pass().to_string()).expect("write result");
            ok_outcome(result_path)
        },
    });
    let fixture = claim_fixture(
        "claim-pass",
        remote_dir,
        base_sha,
        head_sha.clone(),
        pr_row_open(&head_sha),
    )
    .await;
    let mut guard = fixture.new_guard();

    let outcome = run_claim_for(&fixture, &mut guard, mock)
        .await
        .expect("claim runs");
    assert_eq!(outcome, TickOutcome::Processed);

    let entry = queue_entry(&fixture.store);
    assert_eq!(entry.phase, ReviewPhase::Done);
    assert_eq!(entry.attempts, 0);

    let rows = history_rows(&fixture.store);
    assert_eq!(
        rows.len(),
        1,
        "exactly one history row for the completed run"
    );
    let row = &rows[0];
    assert_eq!(row.head_sha, head_sha);
    assert_eq!(row.pull_request, 7);
    let doc: serde_json::Value = serde_json::from_str(&row.result_json).expect("result json");
    assert_eq!(doc["review"]["verdict"], "pass");
}

#[tokio::test]
#[serial_test::serial]
async fn happy_fail_verdict_completes_done_with_history() {
    let (remote_dir, base_sha, _mid, head_sha) = fresh_remote("claim-fail-git");
    let mock: Arc<dyn Executor> = Arc::new(MockExecutor {
        f: move |spec: &ExecutorSpec| {
            let result_path = spec.worktree.join("worker-result.json");
            std::fs::write(&result_path, result_json_fail().to_string()).expect("write result");
            ok_outcome(result_path)
        },
    });
    let fixture = claim_fixture(
        "claim-fail",
        remote_dir,
        base_sha,
        head_sha.clone(),
        pr_row_open(&head_sha),
    )
    .await;
    let mut guard = fixture.new_guard();

    let outcome = run_claim_for(&fixture, &mut guard, mock)
        .await
        .expect("claim runs");
    assert_eq!(outcome, TickOutcome::Processed);

    let entry = queue_entry(&fixture.store);
    assert_eq!(
        entry.phase,
        ReviewPhase::Done,
        "fail verdict is still Done (execution succeeded)"
    );

    let rows = history_rows(&fixture.store);
    assert_eq!(rows.len(), 1);
    let doc: serde_json::Value = serde_json::from_str(&rows[0].result_json).expect("result json");
    assert_eq!(doc["review"]["verdict"], "fail");
}

#[tokio::test]
#[serial_test::serial]
async fn oci_result_path_variant_reads_mode_correct_path() {
    let (remote_dir, base_sha, _mid, head_sha) = fresh_remote("claim-oci-git");
    let state_dir = tempdir("oci-result");
    let mock: Arc<dyn Executor> = Arc::new(MockExecutor {
        f: move |spec: &ExecutorSpec| {
            // OCI result path: `<state_dir>/oci-runs/<run_id>/output/...`.
            let result_path = state_dir
                .join("oci-runs")
                .join(&spec.run_id)
                .join("output")
                .join("worker-result.json");
            if let Some(parent) = result_path.parent() {
                std::fs::create_dir_all(parent).expect("create oci output dir");
            }
            std::fs::write(&result_path, result_json_pass().to_string()).expect("write result");
            ok_outcome(result_path)
        },
    });
    let fixture = claim_fixture(
        "claim-oci",
        remote_dir,
        base_sha,
        head_sha.clone(),
        pr_row_open(&head_sha),
    )
    .await;
    let mut guard = fixture.new_guard();

    let outcome = run_claim_for(&fixture, &mut guard, mock)
        .await
        .expect("claim runs");
    assert_eq!(outcome, TickOutcome::Processed);

    let entry = queue_entry(&fixture.store);
    assert_eq!(entry.phase, ReviewPhase::Done);
    assert_eq!(history_rows(&fixture.store).len(), 1);
}

// Retry paths (Worker row)

#[tokio::test]
#[serial_test::serial]
async fn missing_result_retries_with_budget() {
    let (remote_dir, base_sha, _mid, head_sha) = fresh_remote("claim-missing-git");
    let mock: Arc<dyn Executor> = Arc::new(MockExecutor {
        f: move |_spec: &ExecutorSpec| {
            // No result file is written: the daemon must treat a
            // missing result as an execution failure.
            ok_outcome(PathBuf::from("/dev/null/does-not-exist.result.json"))
        },
    });
    let fixture = claim_fixture(
        "claim-missing",
        remote_dir,
        base_sha,
        head_sha.clone(),
        pr_row_open(&head_sha),
    )
    .await;
    let mut guard = fixture.new_guard();

    let outcome = run_claim_for(&fixture, &mut guard, mock)
        .await
        .expect("claim runs");
    assert_eq!(outcome, TickOutcome::Processed);

    let entry = queue_entry(&fixture.store);
    assert_eq!(entry.phase, ReviewPhase::Queued);
    assert_eq!(entry.attempts, 1);
    assert!(entry.next_attempt_at.is_some());
    assert!(entry
        .last_error
        .as_deref()
        .unwrap_or_default()
        .contains("result"));
    assert_eq!(
        history_rows(&fixture.store).len(),
        0,
        "no history for a failed execution"
    );
}

/// A worker that exits non-zero without writing its result must
/// surface the exit status and the retained engine log in the
/// recorded error — not a bare read failure mislabeled as a
/// configuration error.
#[tokio::test]
#[serial_test::serial]
async fn nonzero_exit_without_result_reports_status_and_engine_log() {
    let (remote_dir, base_sha, _mid, head_sha) = fresh_remote("claim-nonzero-exit-git");
    let fixture = claim_fixture(
        "claim-nonzero-exit",
        remote_dir,
        base_sha,
        head_sha.clone(),
        pr_row_open(&head_sha),
    )
    .await;
    let state_dir = fixture.cfg.state_dir.clone();
    let seen_result_path = Arc::new(std::sync::Mutex::new(None::<PathBuf>));
    let seen = Arc::clone(&seen_result_path);
    let mock: Arc<dyn Executor> = Arc::new(MockExecutor {
        f: move |spec: &ExecutorSpec| {
            // The engine log survives for diagnosis; the worker
            // result file is never written.
            let run_dir = state_dir.join("oci-runs").join(&spec.run_id);
            std::fs::create_dir_all(&run_dir).expect("create run dir");
            std::fs::write(run_dir.join("engine.log"), "worker boom\n").expect("engine log");
            let result_path = spec.worktree.join("worker-result.json");
            *seen.lock().expect("result path lock") = Some(result_path.clone());
            ExecutorOutcome {
                outcome: SupervisorOutcome {
                    status: 1,
                    signaled: false,
                    timed_out: false,
                    cancelled: false,
                    disk_pressure: false,
                },
                result_path,
                image_digest: None,
                image_repo_digest: None,
                image_pin_digest: None,
            }
        },
    });
    let mut guard = fixture.new_guard();
    let engine_log = fixture
        .cfg
        .state_dir
        .join("oci-runs")
        .join(guard.run_id())
        .join("engine.log");

    let outcome = run_claim_for(&fixture, &mut guard, mock)
        .await
        .expect("claim runs");
    assert_eq!(outcome, TickOutcome::Processed);

    let entry = queue_entry(&fixture.store);
    assert_eq!(entry.phase, ReviewPhase::Queued);
    assert_eq!(entry.attempts, 1);
    let last_error = entry.last_error.as_deref().unwrap_or_default();
    assert!(last_error.contains("status 1"), "got: {last_error}");
    assert!(
        last_error.contains("worker-result.json"),
        "got: {last_error}"
    );
    assert!(
        last_error.contains(&engine_log.display().to_string()),
        "engine log path missing: {last_error}"
    );
    assert!(
        !last_error.contains("configuration error"),
        "got: {last_error}"
    );
    let result_path = seen_result_path
        .lock()
        .expect("result path lock")
        .clone()
        .expect("mock ran");
    assert_eq!(
        last_error
            .matches(&result_path.display().to_string())
            .count(),
        1,
        "result path must appear exactly once: {last_error}"
    );
    assert_eq!(history_rows(&fixture.store).len(), 0);
}

#[tokio::test]
#[serial_test::serial]
async fn invalid_result_retries_with_budget() {
    let (remote_dir, base_sha, _mid, head_sha) = fresh_remote("claim-invalid-git");
    let mock: Arc<dyn Executor> = Arc::new(MockExecutor {
        f: move |spec: &ExecutorSpec| {
            let result_path = spec.worktree.join("worker-result.json");
            std::fs::write(&result_path, "not valid json").expect("write garbage result");
            ok_outcome(result_path)
        },
    });
    let fixture = claim_fixture(
        "claim-invalid",
        remote_dir,
        base_sha,
        head_sha.clone(),
        pr_row_open(&head_sha),
    )
    .await;
    let mut guard = fixture.new_guard();

    let outcome = run_claim_for(&fixture, &mut guard, mock)
        .await
        .expect("claim runs");
    assert_eq!(outcome, TickOutcome::Processed);

    let entry = queue_entry(&fixture.store);
    assert_eq!(entry.phase, ReviewPhase::Queued);
    assert_eq!(entry.attempts, 1);
    assert_eq!(history_rows(&fixture.store).len(), 0);
}

// Terminal mutation path

#[tokio::test]
#[serial_test::serial]
async fn mutation_is_terminal_and_worktree_kept() {
    let (remote_dir, base_sha, _mid, head_sha) = fresh_remote("claim-mutation-git");
    let mock: Arc<dyn Executor> = Arc::new(MockExecutor {
        f: move |spec: &ExecutorSpec| {
            // The worker tampers with a daemon control file: the
            // pre-run digest no longer matches.
            let prompt_path = spec.worktree.join(PROMPT_FILENAME);
            std::fs::write(&prompt_path, "tampered prompt").expect("tamper with prompt");
            ok_outcome(PathBuf::from("/dev/null/none"))
        },
    });
    let fixture = claim_fixture(
        "claim-mutation",
        remote_dir,
        base_sha,
        head_sha.clone(),
        pr_row_open(&head_sha),
    )
    .await;
    let mut guard = fixture.new_guard();

    let outcome = run_claim_for(&fixture, &mut guard, mock)
        .await
        .expect("claim runs");
    assert_eq!(outcome, TickOutcome::Failed);

    let entry = queue_entry(&fixture.store);
    assert_eq!(entry.phase, ReviewPhase::NeedsAttention);
    assert_eq!(entry.attempts, 0);
    assert_eq!(
        entry.blocked_source.as_deref(),
        Some("review/mutation_violation")
    );

    // Forensic evidence: the worktree survives (Terminal
    // row). Its path is `<storage>/worktrees/review/owner/r/<run_id>`.
    let storage = fixture
        .cfg
        .repo_storage_root
        .join("worktrees/review/owner/r");
    let survivors: Vec<PathBuf> = std::fs::read_dir(&storage)
        .expect("review worktree storage readable")
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir())
        .collect();
    assert_eq!(
        survivors.len(),
        1,
        "exactly one preserved forensic worktree"
    );
}

// Quiet-skip paths (fourth route)

#[tokio::test]
#[serial_test::serial]
async fn head_sha_unavailable_is_quiet_skip() {
    // The PR row is open and reachable, but the seeded head SHA is
    // NOT in the mirror/remote (force-push + GC): the SHA-anchored
    // fetch inside `create_review` fails.
    let (remote_dir, base_sha, _mid, _tip) = fresh_remote("claim-head-sha-git");
    let fake_sha = "d".repeat(40);
    let mock: Arc<dyn Executor> = Arc::new(MockExecutor {
        f: move |_spec: &ExecutorSpec| unreachable!("executor must never run on a head-SHA skip"),
    });
    let fixture = claim_fixture(
        "claim-head-sha",
        remote_dir,
        base_sha,
        fake_sha.clone(),
        pr_row_open(&fake_sha),
    )
    .await;
    let mut guard = fixture.new_guard();

    let outcome = run_claim_for(&fixture, &mut guard, mock)
        .await
        .expect("claim runs");
    assert_eq!(outcome, TickOutcome::Processed);

    let entry = queue_entry(&fixture.store);
    assert_eq!(entry.phase, ReviewPhase::Skipped);
    assert_eq!(entry.attempts, 0, "skip must not burn the retry budget");
}

#[tokio::test]
#[serial_test::serial]
async fn pr_merged_is_quiet_skip_before_executor() {
    let (remote_dir, base_sha, _mid, head_sha) = fresh_remote("claim-merged-git");
    let mock: Arc<dyn Executor> = Arc::new(MockExecutor {
        f: move |_spec: &ExecutorSpec| unreachable!("executor must never run on a merged skip"),
    });
    let fixture = claim_fixture(
        "claim-merged",
        remote_dir,
        base_sha,
        head_sha.clone(),
        pr_row_merged(&head_sha),
    )
    .await;
    let mut guard = fixture.new_guard();

    let outcome = run_claim_for(&fixture, &mut guard, mock)
        .await
        .expect("claim runs");
    assert_eq!(outcome, TickOutcome::Processed);

    let entry = queue_entry(&fixture.store);
    assert_eq!(entry.phase, ReviewPhase::Skipped);
    assert_eq!(entry.attempts, 0, "skip must not burn the retry budget");
    assert!(
        entry
            .last_error
            .as_deref()
            .unwrap_or_default()
            .contains("merged"),
        "skip reason must carry merged"
    );
}

#[tokio::test]
#[serial_test::serial]
async fn closed_unmerged_is_still_quiet_skip() {
    let (remote_dir, base_sha, _mid, head_sha) = fresh_remote("claim-closed-git");
    let mock: Arc<dyn Executor> = Arc::new(MockExecutor {
        f: move |_spec: &ExecutorSpec| {
            unreachable!("executor must never run on a closed-unmerged skip")
        },
    });
    let fixture = claim_fixture(
        "claim-closed",
        remote_dir,
        base_sha,
        head_sha.clone(),
        pr_row_closed_unmerged(&head_sha),
    )
    .await;
    let mut guard = fixture.new_guard();

    let outcome = run_claim_for(&fixture, &mut guard, mock)
        .await
        .expect("claim runs");
    assert_eq!(outcome, TickOutcome::Processed);
    let entry = queue_entry(&fixture.store);
    assert_eq!(entry.phase, ReviewPhase::Skipped);
    assert_eq!(entry.attempts, 0);
    assert!(
        entry
            .last_error
            .as_deref()
            .unwrap_or_default()
            .contains("closed_unmerged"),
        "ordering must keep closed_unmerged distinct from merged"
    );
}

#[tokio::test]
#[serial_test::serial]
async fn pr_merged_dispatches_when_cancel_disabled() {
    let (remote_dir, base_sha, _mid, head_sha) = fresh_remote("claim-merged-off-git");
    let mock: Arc<dyn Executor> = Arc::new(MockExecutor {
        f: move |spec: &ExecutorSpec| {
            let result_path = spec.worktree.join("worker-result.json");
            std::fs::write(&result_path, result_json_pass().to_string()).expect("write result");
            ok_outcome(result_path)
        },
    });
    let mut fixture = claim_fixture(
        "claim-merged-off",
        remote_dir,
        base_sha,
        head_sha.clone(),
        pr_row_merged(&head_sha),
    )
    .await;
    if let Some(ar) = fixture.cfg.review.as_mut() {
        ar.cancel_if_merged = false;
    }
    let mut guard = fixture.new_guard();

    let outcome = run_claim_for(&fixture, &mut guard, mock)
        .await
        .expect("claim runs");
    assert_eq!(outcome, TickOutcome::Processed);
    assert_eq!(queue_entry(&fixture.store).phase, ReviewPhase::Done);
}

/// Wiremock responder that returns an open PR body until `started`
/// is set, then a merged body. Used so pre-dispatch still sees open
/// while the in-flight watcher later sees Merged.
struct FlipOnStart {
    started: Arc<AtomicBool>,
    open: ResponseTemplate,
    merged: ResponseTemplate,
}

impl wiremock::Respond for FlipOnStart {
    fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
        if self.started.load(Ordering::Acquire) {
            self.merged.clone()
        } else {
            self.open.clone()
        }
    }
}

#[tokio::test]
#[serial_test::serial]
async fn in_flight_merge_kills_to_terminal_skip() {
    // Pre-dispatch sees open; after the executor starts, the same
    // high-priority mock flips to merged so the watcher cancels.
    let (remote_dir, base_sha, _mid, head_sha) = fresh_remote("claim-inflight-git");
    let started = Arc::new(AtomicBool::new(false));
    let mock: Arc<dyn Executor> = Arc::new(AwaitCancelExecutor {
        started: Arc::clone(&started),
    });
    let mut fixture = claim_fixture(
        "claim-inflight",
        remote_dir,
        base_sha,
        head_sha.clone(),
        pr_row_open(&head_sha),
    )
    .await;
    if let Some(ar) = fixture.cfg.review.as_mut() {
        ar.merge_poll_interval_seconds = 1;
    }

    Mock::given(method("GET"))
        .and(path("/repos/owner/r/pulls/7"))
        .respond_with(FlipOnStart {
            started: Arc::clone(&started),
            open: ResponseTemplate::new(200).set_body_json(pr_row_open(&head_sha)),
            merged: ResponseTemplate::new(200).set_body_json(pr_row_merged(&head_sha)),
        })
        .with_priority(1)
        .mount(&fixture.server)
        .await;

    let mut guard = fixture.new_guard();
    let outcome = run_claim_for(&fixture, &mut guard, mock)
        .await
        .expect("claim runs");
    assert_eq!(outcome, TickOutcome::Processed);
    let entry = queue_entry(&fixture.store);
    assert_eq!(entry.phase, ReviewPhase::Skipped);
    assert_eq!(entry.attempts, 0);
    assert!(
        entry
            .last_error
            .as_deref()
            .unwrap_or_default()
            .contains("merged"),
        "terminal skip reason: {:?}",
        entry.last_error
    );
}

#[tokio::test]
#[serial_test::serial]
async fn cancelled_without_merge_still_requeues() {
    let (remote_dir, base_sha, _mid, head_sha) = fresh_remote("claim-cancel-requeue-git");
    let started = Arc::new(AtomicBool::new(false));
    let mock: Arc<dyn Executor> = Arc::new(AwaitCancelExecutor {
        started: Arc::clone(&started),
    });
    let fixture = claim_fixture(
        "claim-cancel-requeue",
        remote_dir,
        base_sha,
        head_sha.clone(),
        pr_row_open(&head_sha),
    )
    .await;

    // Cancel the tick-root token after the executor starts — without
    // flipping the PR to merged — so finish_cancelled requeues.
    let cancel = CancellationToken::new();
    let cancel_for_task = cancel.clone();
    let flip = {
        let started = Arc::clone(&started);
        tokio::spawn(async move {
            while !started.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            cancel_for_task.cancel();
        })
    };

    let services = Services::for_tests(
        Arc::new(SystemClock),
        Arc::clone(&fixture.client),
        fixture.runner.clone(),
        mock,
        Arc::clone(&fixture.pool),
    );
    let admit = fixture
        .pool
        .admit("repo:owner/r", "owner/r")
        .await
        .expect("pool admits");
    let mut guard = fixture.new_guard();
    let outcome = caduceus::daemon::tick::per_review::run_review_claim_for_tests(
        fixture.cfg.clone(),
        &services,
        Arc::clone(&fixture.client),
        fixture.store.as_ref(),
        fixture.claimed.clone(),
        &mut guard,
        cancel,
        &mut None,
        admit,
        fixture.resolve_remote(),
    )
    .await
    .expect("claim runs");
    let _ = flip.await;
    assert_eq!(outcome, TickOutcome::Cancelled);
    let entry = queue_entry(&fixture.store);
    assert_eq!(entry.phase, ReviewPhase::Queued);
    assert_eq!(entry.last_error.as_deref(), Some("operator cancellation"));
}

#[tokio::test]
#[serial_test::serial]
async fn cancelled_persist_failure_propagates_instead_of_reporting_cancelled() {
    // The executor corrupts the queue file before returning a
    // cancelled outcome, so `finish_cancelled` cannot persist:
    // the claim must surface Err, never Ok(Cancelled) over an
    // entry left InProgress.
    let (remote_dir, base_sha, _mid, head_sha) = fresh_remote("claim-cancel-persist-git");
    let fixture = claim_fixture(
        "claim-cancel-persist",
        remote_dir,
        base_sha,
        head_sha.clone(),
        pr_row_open(&head_sha),
    )
    .await;
    let queue_path = fixture
        .cfg
        .state_dir
        .join(caduceus::state::review::REVIEW_QUEUE_FILENAME);
    let backup = std::fs::read(&queue_path).expect("queue file exists after claim");
    let queue_path_for_mock = queue_path.clone();
    let mock: Arc<dyn Executor> = Arc::new(MockExecutor {
        f: move |_spec: &ExecutorSpec| {
            std::fs::write(&queue_path_for_mock, b"not json").expect("corrupt queue file");
            ExecutorOutcome {
                outcome: SupervisorOutcome {
                    status: 130,
                    signaled: true,
                    timed_out: false,
                    cancelled: true,
                    disk_pressure: false,
                },
                result_path: PathBuf::from("/dev/null/none"),
                image_digest: None,
                image_repo_digest: None,
                image_pin_digest: None,
            }
        },
    });
    let mut guard = fixture.new_guard();
    let outcome = run_claim_for(&fixture, &mut guard, mock).await;
    assert!(
        outcome.is_err(),
        "failed cancelled persist must propagate, not report Cancelled"
    );

    std::fs::write(&queue_path, &backup).expect("restore queue file");
    assert_eq!(
        queue_entry(&fixture.store).phase,
        ReviewPhase::InProgress,
        "failed finish leaves the entry InProgress for the reaper"
    );
}

#[tokio::test]
#[serial_test::serial]
async fn cancel_disabled_spawns_no_watcher() {
    let (remote_dir, base_sha, _mid, head_sha) = fresh_remote("claim-nowatch-git");
    let mock: Arc<dyn Executor> = Arc::new(MockExecutor {
        f: move |spec: &ExecutorSpec| {
            let result_path = spec.worktree.join("worker-result.json");
            std::fs::write(&result_path, result_json_pass().to_string()).expect("write result");
            ok_outcome(result_path)
        },
    });
    let mut fixture = claim_fixture(
        "claim-nowatch",
        remote_dir,
        base_sha,
        head_sha.clone(),
        pr_row_open(&head_sha),
    )
    .await;
    if let Some(ar) = fixture.cfg.review.as_mut() {
        ar.cancel_if_merged = false;
    }
    let before = fixture
        .server
        .received_requests()
        .await
        .unwrap_or_default()
        .len();
    let mut guard = fixture.new_guard();
    let outcome = run_claim_for(&fixture, &mut guard, mock)
        .await
        .expect("claim runs");
    assert_eq!(outcome, TickOutcome::Processed);
    assert_eq!(queue_entry(&fixture.store).phase, ReviewPhase::Done);
    let after = fixture.server.received_requests().await.unwrap_or_default();
    // Exactly one PR GET (pre-dispatch); no watcher polls.
    let pr_gets = after[before..]
        .iter()
        .filter(|r| r.url.path() == "/repos/owner/r/pulls/7")
        .count();
    assert_eq!(pr_gets, 1, "flag off must not spawn a merge watcher");
}

#[tokio::test]
#[serial_test::serial]
async fn prep_failure_return_stops_merge_watcher_polls() {
    // A claim that fails at remote resolution returns through
    // the infra route before prep — the merge watcher spawned
    // for the run must be stopped there, not leaked polling
    // every interval for the life of the process. Interval
    // fixture-set to 1s; the post-return wait exceeds 2
    // intervals so a leaked watcher would poll at least once
    // (the frozen-count assert is directionally safe: load
    // delays a leak's first poll, it cannot invent one).
    let (remote_dir, base_sha, _mid, head_sha) = fresh_remote("claim-nb2-git");
    let mock: Arc<dyn Executor> = Arc::new(MockExecutor {
        f: move |_spec: &ExecutorSpec| {
            unreachable!("executor must never run when remote resolution fails")
        },
    });
    let mut fixture = claim_fixture(
        "claim-nb2",
        remote_dir,
        base_sha,
        head_sha.clone(),
        pr_row_open(&head_sha),
    )
    .await;
    if let Some(ar) = fixture.cfg.review.as_mut() {
        ar.merge_poll_interval_seconds = 1;
    }
    let failing_resolver: caduceus::daemon::tick::per_review::RemoteResolver =
        Arc::new(|_owner: &str, _repo: &str| -> CaduceusResult<String> {
            Err(caduceus::error::CaduceusError::Git {
                operation: "test-resolver",
                stderr: "injected resolution failure".to_string(),
            })
        });
    let before = fixture
        .server
        .received_requests()
        .await
        .unwrap_or_default()
        .len();
    let mut guard = fixture.new_guard();
    let _outcome = run_claim_for_claimed(
        &fixture,
        &fixture.claimed,
        &mut guard,
        mock,
        failing_resolver,
    )
    .await
    .expect("claim returns through the infra route");
    let pr_polls = |requests: &[wiremock::Request]| {
        requests[before..]
            .iter()
            .filter(|r| r.url.path() == "/repos/owner/r/pulls/7")
            .count()
    };
    let at_return = pr_polls(&fixture.server.received_requests().await.unwrap_or_default());
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let after_wait = pr_polls(&fixture.server.received_requests().await.unwrap_or_default());
    assert_eq!(
        after_wait, at_return,
        "merge watcher must not poll after the prep-failure return \
         (at return: {at_return}, after 2.5s at a 1s interval: {after_wait})"
    );
}

#[tokio::test]
#[serial_test::serial]
async fn oversized_diff_is_direct_skip() {
    // The remote's head commit carries a >1 MiB file, so the
    // merge-base diff exceeds the review budget: deterministically
    // unreviewable → direct skip, never the retry path.
    let (remote_dir, base_sha, _mid, tip) = fresh_remote("claim-oversized-git");
    let big_head = add_big_blob_commit(&remote_dir, &tip, 2 * 1024 * 1024);
    let mock: Arc<dyn Executor> = Arc::new(MockExecutor {
        f: move |_spec: &ExecutorSpec| {
            unreachable!("executor must never run on an oversized-diff skip")
        },
    });
    let fixture = claim_fixture(
        "claim-oversized",
        remote_dir,
        base_sha,
        big_head.clone(),
        pr_row_open(&big_head),
    )
    .await;
    let mut guard = fixture.new_guard();

    let outcome = run_claim_for(&fixture, &mut guard, mock)
        .await
        .expect("claim runs");
    assert_eq!(outcome, TickOutcome::Processed);

    let entry = queue_entry(&fixture.store);
    assert_eq!(entry.phase, ReviewPhase::Skipped);
    assert_eq!(entry.attempts, 0);
    assert!(
        entry
            .last_error
            .as_deref()
            .unwrap_or_default()
            .contains("oversized"),
        "skip reason must record the oversized diff"
    );
}

// Dispatch-event capture (per-transition emission
// tests). AC3's never-interchange is enforced at PATH level here: each
// capture asserts the transition's own event is present AND the other
// verdict/execution event is absent, so a future swap of the two emit
// sites cannot pass silently.
//
// EVERY test in this binary that runs `run_review_claim` is serial
// (the finding): `tracing_core` caches callsite interest
// process-wide, and a sibling running the same event callsites without
// a subscriber installed would register them as never-enabled and
// silently drop the capture (same discipline as
// orchestration_active_run_inline_test.rs:723-735).

#[tokio::test]
#[serial_test::serial]
async fn happy_pass_captures_dispatch_events() {
    let (remote_dir, base_sha, _mid, head_sha) = fresh_remote("claim-pass-event-git");
    let mock: Arc<dyn Executor> = Arc::new(MockExecutor {
        f: move |spec: &ExecutorSpec| {
            let result_path = spec.worktree.join("worker-result.json");
            std::fs::write(&result_path, result_json_pass().to_string()).expect("write result");
            ok_outcome(result_path)
        },
    });
    let fixture = claim_fixture(
        "claim-pass-event",
        remote_dir,
        base_sha,
        head_sha.clone(),
        pr_row_open(&head_sha),
    )
    .await;
    let mut guard = fixture.new_guard();

    let capture = fixture.cfg.state_dir.join("events.log");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&capture)
        .expect("open capture file");
    let (writer, appender_guard) = tracing_appender::non_blocking(file);
    let subscriber = build_test_subscriber(writer);

    let outcome = {
        let _guard = tracing::subscriber::set_default(subscriber);
        run_claim_for(&fixture, &mut guard, mock)
            .await
            .expect("claim runs")
    };
    drop(appender_guard);

    assert_eq!(outcome, TickOutcome::Processed);
    assert_eq!(queue_entry(&fixture.store).phase, ReviewPhase::Done);

    let body = std::fs::read_to_string(&capture).expect("read capture file");
    // The pass transition emits started → worker_completed → passed.
    for expected in [
        REVIEW_STARTED_EVENT,
        REVIEW_WORKER_COMPLETED_EVENT,
        REVIEW_PASSED_EVENT,
    ] {
        assert!(body.contains(expected), "missing {expected}: {body}");
    }
    // AC3: the verdict and execution-failure events never leak into
    // the pass path.
    for absent in [REVIEW_FAILED_VERDICT_EVENT, REVIEW_EXECUTION_FAILED_EVENT] {
        assert!(!body.contains(absent), "unexpected {absent}: {body}");
    }
}

#[tokio::test]
#[serial_test::serial]
async fn happy_fail_verdict_captures_verdict_not_execution_failed() {
    let (remote_dir, base_sha, _mid, head_sha) = fresh_remote("claim-fail-event-git");
    let mock: Arc<dyn Executor> = Arc::new(MockExecutor {
        f: move |spec: &ExecutorSpec| {
            let result_path = spec.worktree.join("worker-result.json");
            std::fs::write(&result_path, result_json_fail().to_string()).expect("write result");
            ok_outcome(result_path)
        },
    });
    let fixture = claim_fixture(
        "claim-fail-event",
        remote_dir,
        base_sha,
        head_sha.clone(),
        pr_row_open(&head_sha),
    )
    .await;
    let mut guard = fixture.new_guard();

    let capture = fixture.cfg.state_dir.join("events.log");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&capture)
        .expect("open capture file");
    let (writer, appender_guard) = tracing_appender::non_blocking(file);
    let subscriber = build_test_subscriber(writer);

    let outcome = {
        let _guard = tracing::subscriber::set_default(subscriber);
        run_claim_for(&fixture, &mut guard, mock)
            .await
            .expect("claim runs")
    };
    drop(appender_guard);

    assert_eq!(outcome, TickOutcome::Processed);
    assert_eq!(queue_entry(&fixture.store).phase, ReviewPhase::Done);

    let body = std::fs::read_to_string(&capture).expect("read capture file");
    // The fail-verdict transition emits started → worker_completed →
    // failed_verdict (execution succeeded; only the verdict is Fail).
    for expected in [
        REVIEW_STARTED_EVENT,
        REVIEW_WORKER_COMPLETED_EVENT,
        REVIEW_FAILED_VERDICT_EVENT,
    ] {
        assert!(body.contains(expected), "missing {expected}: {body}");
    }
    // AC3: `review_failed_verdict` must NEVER be interchangeable with
    // `review_execution_failed` — a valid run that fails the code is
    // not an execution failure.
    assert!(
        !body.contains(REVIEW_EXECUTION_FAILED_EVENT),
        "execution-failed leaked into the fail-verdict path: {body}"
    );
    assert!(
        !body.contains(REVIEW_PASSED_EVENT),
        "pass leaked into the fail-verdict path: {body}"
    );
}

#[tokio::test]
#[serial_test::serial]
async fn execution_failed_and_retry_scheduled_capture_on_retry() {
    let (remote_dir, base_sha, _mid, head_sha) = fresh_remote("claim-retry-event-git");
    let mock: Arc<dyn Executor> = Arc::new(MockExecutor {
        f: move |_spec: &ExecutorSpec| {
            // No result file: an execution failure through the retry
            // budget, NOT a failed verdict.
            ok_outcome(PathBuf::from("/dev/null/does-not-exist.result.json"))
        },
    });
    let fixture = claim_fixture(
        "claim-retry-event",
        remote_dir,
        base_sha,
        head_sha.clone(),
        pr_row_open(&head_sha),
    )
    .await;
    let mut guard = fixture.new_guard();

    let capture = fixture.cfg.state_dir.join("events.log");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&capture)
        .expect("open capture file");
    let (writer, appender_guard) = tracing_appender::non_blocking(file);
    let subscriber = build_test_subscriber(writer);

    let outcome = {
        let _guard = tracing::subscriber::set_default(subscriber);
        run_claim_for(&fixture, &mut guard, mock)
            .await
            .expect("claim runs")
    };
    drop(appender_guard);

    assert_eq!(outcome, TickOutcome::Processed);
    let entry = queue_entry(&fixture.store);
    assert_eq!(entry.phase, ReviewPhase::Queued);
    assert_eq!(entry.attempts, 1);

    let body = std::fs::read_to_string(&capture).expect("read capture file");
    // The retry route emits started → execution_failed →
    // retry_scheduled.
    for expected in [
        REVIEW_STARTED_EVENT,
        REVIEW_EXECUTION_FAILED_EVENT,
        REVIEW_RETRY_SCHEDULED_EVENT,
    ] {
        assert!(body.contains(expected), "missing {expected}: {body}");
    }
    // AC3: an execution failure is NOT a failed verdict, and no
    // terminal verdict was produced.
    assert!(
        !body.contains(REVIEW_FAILED_VERDICT_EVENT),
        "failed-verdict leaked into the execution-failed path: {body}"
    );
    assert!(
        !body.contains(REVIEW_PASSED_EVENT),
        "pass leaked into the execution-failed path: {body}"
    );
    // The execution_failed line carries the failure cause
    // (the unreadable result path from the parse error) —
    // diagnosable from the retained log alone. (The former
    // `executor_mode` log field died with the mode.)
    assert!(
        body.contains("does-not-exist.result.json"),
        "failure cause missing from execution_failed line: {body}"
    );
}

// Fork-quarantine lifecycle (must-fix 1)

/// Build a fresh store + claimed entry + guard with a REAL fork
/// quarantine clone attached under the store's state dir (base
/// objects cloned from `base_url`). Returns the guard and the
/// quarantine directory path.
async fn guarded_fork_run(label: &str, base_url: &str) -> (ReviewRunGuard, PathBuf) {
    let root = tempdir(label);
    let cfg = Config::test_defaults(&root);
    let store = Arc::new(ReviewStore::open(&cfg.state_dir).expect("review store opens"));
    let target = ReviewTarget {
        repository: repo_id(),
        pull_request: 7,
        head_sha: "a".repeat(40),
        base_sha: "b".repeat(40),
        base_ref: "main".to_string(),
        merge_base: "b".repeat(40),
    };
    store.enqueue_review(&target).expect("seed entry");
    let claimed = store
        .acquire_next_review("run-q", std::process::id(), chrono::Utc::now())
        .expect("acquire succeeds")
        .expect("entry claimable");
    let runner = GitRunner::new(&cfg);
    let guard = ReviewRunGuard::new(
        claimed.claim.clone(),
        store,
        cfg.state_dir.join("processor.log"),
        claimed.entry.target.clone(),
        runner.clone(),
    );
    let quarantine = ForkQuarantine::create(
        &runner,
        &cfg.state_dir,
        "owner",
        "r",
        7,
        &target.head_sha,
        &target.base_sha,
        base_url,
        "forkuser/r",
    )
    .await
    .expect("quarantine clone created");
    let dir = quarantine.path().to_path_buf();
    assert!(dir.join("HEAD").exists(), "quarantine clone materialised");
    guard.attach_quarantine(quarantine).await;
    (guard, dir)
}

/// The fork quarantine teardown contract is TERMINAL-ONLY (
/// plan): the requeue routes — retry→Queued,
/// infrastructure, cancellation — keep the clone so a retried fork
/// claim reuses it, while every terminal route (Done, Skipped,
/// NeedsAttention, and the terminal Failed arm of finish_retry)
/// removes it. Regression for must-fix 1: the guard used to
/// tear the quarantine down on non-terminal routes, so a retried
/// fork claim silently fell back to the production-mirror path.
#[tokio::test]
#[serial_test::serial]
async fn fork_quarantine_teardown_is_terminal_only() {
    let (remote_dir, _base, _mid, _tip) = fresh_remote("q-teardown-git");
    let base_url = format!("file://{}", remote_dir.display());

    // Non-terminal requeue routes KEEP the quarantine clone.
    {
        let (mut guard, dir) = guarded_fork_run("q-teardown-retry", &base_url).await;
        let phase = guard
            .finish_retry("worker failure", 3)
            .await
            .expect("retry requeues");
        assert_eq!(phase, ReviewPhase::Queued, "attempts < budget requeues");
        assert!(
            dir.join("HEAD").exists(),
            "retry→Queued must KEEP the quarantine clone"
        );
    }
    {
        let (mut guard, dir) = guarded_fork_run("q-teardown-infra", &base_url).await;
        guard
            .finish_infrastructure("git transport", chrono::Utc::now())
            .await
            .expect("infrastructure requeues");
        assert!(
            dir.join("HEAD").exists(),
            "infrastructure requeue must KEEP the quarantine clone"
        );
    }
    {
        let (mut guard, dir) = guarded_fork_run("q-teardown-cancel", &base_url).await;
        guard
            .finish_cancelled()
            .await
            .expect("cancellation requeues");
        assert!(
            dir.join("HEAD").exists(),
            "cancellation requeue must KEEP the quarantine clone"
        );
    }

    // Terminal routes REMOVE the quarantine clone.
    {
        let (mut guard, dir) = guarded_fork_run("q-teardown-failed", &base_url).await;
        let phase = guard
            .finish_retry("worker failure", 1)
            .await
            .expect("retry fails");
        assert_eq!(phase, ReviewPhase::Failed, "attempts >= budget fails");
        assert!(
            !dir.exists(),
            "the terminal Failed arm must REMOVE the quarantine clone"
        );
    }
    {
        let (mut guard, dir) = guarded_fork_run("q-teardown-done", &base_url).await;
        guard.finish_done().await.expect("done");
        assert!(!dir.exists(), "Done must REMOVE the quarantine clone");
    }
    {
        let (mut guard, dir) = guarded_fork_run("q-teardown-skip", &base_url).await;
        guard
            .finish_skip("head sha unavailable")
            .await
            .expect("skip");
        assert!(!dir.exists(), "Skipped must REMOVE the quarantine clone");
    }
    {
        let (mut guard, dir) = guarded_fork_run("q-teardown-na", &base_url).await;
        guard
            .finish_needs_attention("terminal error", "test", "hint")
            .await
            .expect("needs attention");
        assert!(
            !dir.exists(),
            "NeedsAttention must REMOVE the quarantine clone"
        );
    }
}

/// Claim-level retry-reuse regression (must-fix 1,
/// / plan): a fork run that fails through the retry
/// budget keeps its quarantine clone, and the RETRIED claim finds
/// and reuses the SAME clone — the production-mirror resolver is
/// never consulted (a panicking resolver proves the mirror branch
/// is dead on the fork path). The clone is only removed at the
/// terminal Done transition.
#[tokio::test]
#[serial_test::serial]
async fn fork_retry_reuses_quarantine_production_mirror_never_consulted() {
    let (remote_dir, base_sha, _mid, head_sha) = fresh_remote("claim-fork-retry-git");
    // The fork remote: a bare clone of the base serving the fork PR
    // head SHA (the quarantine fetch story).
    let root = tempdir("claim-fork-retry-fork");
    let fork_dir = root.join("fork.git");
    let clone = Command::new("git")
        .args(["clone", "--bare"])
        .arg(&remote_dir)
        .arg(&fork_dir)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
        .expect("clone fork remote");
    assert!(
        clone.status.success(),
        "fork remote clone failed: {}",
        String::from_utf8_lossy(&clone.stderr)
    );
    let fork_url = format!("file://{}", fork_dir.display());

    let fixture = claim_fixture(
        "claim-fork-retry",
        remote_dir,
        base_sha.clone(),
        head_sha.clone(),
        pr_row_open(&head_sha),
    )
    .await;

    // The quarantine clone exactly as discovery's `admit_fork_target`
    // creates it: base objects from the TRUSTED base URL, the fork
    // head SHA fetched SHA-anchored from the fork URL, merge base
    // computed inside the quarantine.
    let quarantine = ForkQuarantine::create(
        &fixture.runner,
        &fixture.cfg.state_dir,
        "owner",
        "r",
        7,
        &head_sha,
        &base_sha,
        &format!("file://{}", fixture.remote_dir.display()),
        "forkuser/r",
    )
    .await
    .expect("quarantine clone created");
    quarantine
        .fetch_fork_sha(
            &fixture.runner,
            &fork_url,
            &head_sha,
            &caduceus::review::RepositoryId {
                owner: "forkuser".to_string(),
                repo: "r".to_string(),
            },
        )
        .await
        .expect("fork head sha fetched into the quarantine");
    let _merge_base = quarantine
        .merge_base(&fixture.runner, &base_sha, &head_sha)
        .await
        .expect("merge base computed inside the quarantine");
    let quarantine_dir = fixture
        .cfg
        .state_dir
        .join("fork-quarantine")
        .join("owner")
        .join("r")
        .join(format!("7@{head_sha}"));
    assert!(
        quarantine_dir.join("HEAD").exists(),
        "quarantine clone materialised"
    );

    // The production-mirror resolver must NEVER run for a fork run —
    // with the quarantine present, the mirror branch is dead code.
    let never_mirror: caduceus::daemon::tick::per_review::RemoteResolver =
        Arc::new(|_owner: &str, _repo: &str| -> CaduceusResult<String> {
            unreachable!("production-mirror resolver must never run for a fork run")
        });

    // Claim #1: the worker fails to produce a result → execution
    // failure through the retry budget → requeue. The guard must NOT
    // tear down the quarantine on this non-terminal route.
    let failing_executor: Arc<dyn Executor> = Arc::new(MockExecutor {
        f: move |_spec: &ExecutorSpec| {
            ok_outcome(PathBuf::from("/dev/null/does-not-exist.result.json"))
        },
    });
    let mut guard = fixture.new_guard();
    let outcome = run_claim_for_claimed(
        &fixture,
        &fixture.claimed,
        &mut guard,
        failing_executor,
        never_mirror.clone(),
    )
    .await
    .expect("claim 1 runs");
    assert_eq!(outcome, TickOutcome::Processed);
    let entry = queue_entry(&fixture.store);
    assert_eq!(
        entry.phase,
        ReviewPhase::Queued,
        "attempts < budget requeues"
    );
    assert_eq!(entry.attempts, 1);
    assert!(
        quarantine_dir.join("HEAD").exists(),
        "a retried fork claim must KEEP the quarantine clone"
    );

    // Re-arm the entry for the retried claim via the documented
    // same-SHA explicit re-review path (replaces the Queued entry in
    // place; eligibility is immediate, generation is bumped).
    let target = ReviewTarget {
        repository: repo_id(),
        pull_request: 7,
        head_sha: head_sha.clone(),
        base_sha: base_sha.clone(),
        base_ref: "main".to_string(),
        merge_base: base_sha.clone(),
    };
    let outcome = fixture
        .store
        .enqueue_review_with_reason(&target, EnqueueReason::ExplicitUserRequest)
        .expect("re-enqueue the retried claim");
    assert!(matches!(outcome, ReviewEnqueueOutcome::Inserted));
    let claimed2 = fixture
        .store
        .acquire_next_review("RUN-2", std::process::id(), chrono::Utc::now())
        .expect("acquire succeeds")
        .expect("re-armed entry is eligible");

    // Claim #2 (the RETRY): must find and reuse the SAME quarantine
    // clone (find_for_target), complete through the terminal Done
    // transition, and only THEN remove it.
    let passing_executor: Arc<dyn Executor> = Arc::new(MockExecutor {
        f: move |spec: &ExecutorSpec| {
            let result_path = spec.worktree.join("worker-result.json");
            std::fs::write(&result_path, result_json_pass().to_string()).expect("write result");
            ok_outcome(result_path)
        },
    });
    let mut guard2 = ReviewRunGuard::new(
        claimed2.claim.clone(),
        Arc::clone(&fixture.store),
        fixture.cfg.state_dir.join("processor.log"),
        claimed2.entry.target.clone(),
        fixture.runner.clone(),
    );
    let outcome2 = run_claim_for_claimed(
        &fixture,
        &claimed2,
        &mut guard2,
        passing_executor,
        never_mirror,
    )
    .await
    .expect("claim 2 runs");
    assert_eq!(outcome2, TickOutcome::Processed);
    assert_eq!(
        queue_entry(&fixture.store).phase,
        ReviewPhase::Done,
        "the reused-quarantine run completes"
    );
    assert!(
        !quarantine_dir.exists(),
        "terminal Done must REMOVE the quarantine after the reused run"
    );
}

// ---------------------------------------------------------------------------
// In-process engine dispatch
// ---------------------------------------------------------------------------

/// With `engine: in_process` the claim runs the daemon-side
/// engine over the mirror: no worktree, no executor dispatch,
/// and the persisted history row is a native v2 document.
#[tokio::test]
#[serial_test::serial]
async fn in_process_engine_completes_done_with_v2_history() {
    let (remote_dir, base_sha, _mid, head_sha) = fresh_remote("claim-inproc-git");
    let mock: Arc<dyn Executor> = Arc::new(MockExecutor {
        f: move |_spec: &ExecutorSpec| panic!("executor must not run on the in-process path"),
    });
    let mut fixture = claim_fixture(
        "claim-inproc",
        remote_dir,
        base_sha,
        head_sha.clone(),
        pr_row_open(&head_sha),
    )
    .await;
    // LLM gateway on the same mock server (loopback http is the
    // B10-allowed shape); the model answers with no findings.
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "model": "fake-model",
            "choices": [{
                "message": {"role": "assistant", "content": "{\"findings\":[]}"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}
        })))
        .mount(&fixture.server)
        .await;
    fixture.cfg.review.as_mut().expect("review present").engine =
        caduceus::config::ReviewEngine::InProcess;
    fixture.cfg.llm.base_url = Some(format!("{}/v1", fixture.server.uri()));
    fixture.cfg.llm.model = Some("fake-model".to_string());
    fixture.cfg.llm.api_key = None;

    let mut guard = fixture.new_guard();
    let outcome = run_claim_for(&fixture, &mut guard, mock)
        .await
        .expect("in-process claim runs");
    assert_eq!(outcome, TickOutcome::Processed);

    let entry = queue_entry(&fixture.store);
    assert_eq!(entry.phase, ReviewPhase::Done);

    let rows = history_rows(&fixture.store);
    assert_eq!(rows.len(), 1, "exactly one v3 history row");
    let doc: serde_json::Value = serde_json::from_str(&rows[0].result_json).expect("result json");
    assert_eq!(doc["schema_version"], 3, "native v3 row: {doc}");
    assert_eq!(doc["review"]["verdict"], "pass");
    assert_eq!(doc["meta"]["finder_model"], "fake-model");
    // Spec M6: finished_at is stamped at completion, never
    // before the run starts.
    let started = doc["meta"]["started_at"].as_str().expect("started_at");
    let finished = doc["meta"]["finished_at"]
        .as_str()
        .expect("finished_at stamped");
    assert!(
        finished >= started,
        "finished {finished} must not pre-date started {started}"
    );
    // T-M8: the in-process path materialises no worktree.
    let worktree = caduceus::repo::review_worktree::review_worktree_path_from_root(
        &fixture.cfg.repo_storage_root,
        "owner",
        "r",
        "RUN-1",
    );
    assert!(
        !worktree.exists(),
        "in-process claim must not create a worktree: {}",
        worktree.display()
    );
}

/// Missing `CADUCEUS_LLM_MODEL` under `in_process` is an
/// explicit Terminal route (B10): no retry burn, no history.
#[tokio::test]
#[serial_test::serial]
async fn in_process_missing_model_is_terminal() {
    let (remote_dir, base_sha, _mid, head_sha) = fresh_remote("claim-inproc-nomodel-git");
    let mock: Arc<dyn Executor> = Arc::new(MockExecutor {
        f: move |_spec: &ExecutorSpec| panic!("executor must not run on the in-process path"),
    });
    let mut fixture = claim_fixture(
        "claim-inproc-nomodel",
        remote_dir,
        base_sha,
        head_sha.clone(),
        pr_row_open(&head_sha),
    )
    .await;
    fixture.cfg.review.as_mut().expect("review present").engine =
        caduceus::config::ReviewEngine::InProcess;
    // T-m6: isolate the single fault — valid base URL, model
    // unset — so the terminal route is pinned to require_model.
    fixture.cfg.llm.base_url = Some(format!("{}/v1", fixture.server.uri()));
    fixture.cfg.llm.model = None;

    let mut guard = fixture.new_guard();
    // The terminal route must name the fault in the log
    // (event review_model_unavailable) — previously silent.
    let capture_dir = tempfile::tempdir().expect("capture tempdir");
    let capture = capture_dir.path().join("events.log");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&capture)
        .expect("open capture file");
    let subscriber = build_test_subscriber(std::sync::Mutex::new(file));
    let outcome = {
        let _log_guard = tracing::subscriber::set_default(subscriber);
        tracing::callsite::rebuild_interest_cache();
        run_claim_for(&fixture, &mut guard, mock)
            .await
            .expect("claim routes terminally, not as Err")
    };
    tracing::callsite::rebuild_interest_cache();
    assert_eq!(outcome, TickOutcome::Failed);
    let entry = queue_entry(&fixture.store);
    assert_eq!(entry.phase, ReviewPhase::NeedsAttention);
    assert_eq!(entry.attempts, 0, "terminal route burns no retry budget");
    assert!(history_rows(&fixture.store).is_empty());
    let body = std::fs::read_to_string(&capture).expect("read capture");
    assert!(
        body.contains("review_model_unavailable"),
        "terminal route must log review_model_unavailable"
    );
}

fn in_process_llm(fixture: &mut ClaimFixture) {
    fixture.cfg.review.as_mut().expect("review present").engine =
        caduceus::config::ReviewEngine::InProcess;
    fixture.cfg.llm.base_url = Some(format!("{}/v1", fixture.server.uri()));
    fixture.cfg.llm.model = Some("fake-model".to_string());
    fixture.cfg.llm.api_key = None;
}

/// Open the tick's circuit store on the fixture state dir and
/// return it (shared Arc) plus the normalised LLM origin.
fn llm_circuit_parts(fixture: &ClaimFixture) -> (Arc<std::sync::Mutex<CircuitStore>>, String) {
    let conn =
        caduceus::state::store::open_in(&fixture.cfg.state_dir).expect("state connection opens");
    let store = Arc::new(std::sync::Mutex::new(CircuitStore::new(
        conn,
        CircuitConfig::from_config(&fixture.cfg),
    )));
    let origin =
        caduceus::daemon::tick::llm_circuit::scope_id_for(fixture.cfg.llm.base_url.as_deref())
            .expect("fake LLM origin normalises");
    (store, origin)
}

fn seed_llm_failures(store: &Arc<std::sync::Mutex<CircuitStore>>, origin: &str, count: u32) {
    let guard = store.lock().expect("circuit lock");
    for _ in 0..count {
        guard
            .record_failure("provider", origin, &SystemClock)
            .expect("seed LLM failure");
    }
}

fn llm_binding(
    store: &Arc<std::sync::Mutex<CircuitStore>>,
    origin: &str,
    probe_at: Option<i64>,
) -> caduceus::daemon::tick::llm_circuit::LlmProbeBinding {
    caduceus::daemon::tick::llm_circuit::LlmProbeBinding::new(
        Arc::clone(store),
        origin.to_string(),
        probe_at,
    )
}

fn llm_row(
    store: &Arc<std::sync::Mutex<CircuitStore>>,
    origin: &str,
) -> caduceus::scheduler::circuit::CircuitRecord {
    store
        .lock()
        .expect("circuit lock")
        .get_record("provider", origin)
        .expect("read row")
        .expect("row exists")
}

async fn run_claim_with_llm_binding(
    fixture: &ClaimFixture,
    guard: &mut ReviewRunGuard,
    binding: caduceus::daemon::tick::llm_circuit::LlmProbeBinding,
) -> CaduceusResult<TickOutcome> {
    let mock: Arc<dyn Executor> = Arc::new(MockExecutor {
        f: move |_spec: &ExecutorSpec| panic!("executor must not run on the in-process path"),
    });
    run_bound_claim(fixture, guard, binding, mock).await
}

async fn run_bound_claim(
    fixture: &ClaimFixture,
    guard: &mut ReviewRunGuard,
    binding: caduceus::daemon::tick::llm_circuit::LlmProbeBinding,
    executor: Arc<dyn Executor>,
) -> CaduceusResult<TickOutcome> {
    let mut services = Services::for_tests(
        Arc::new(SystemClock),
        Arc::clone(&fixture.client),
        fixture.runner.clone(),
        executor,
        Arc::clone(&fixture.pool),
    );
    services.llm_retry_base_delay = fixture.llm_retry_base_delay;
    let admit = fixture
        .pool
        .admit("repo:owner/r", "owner/r")
        .await
        .expect("pool admits under cap");
    caduceus::daemon::tick::per_review::run_review_claim_for_tests_with_llm_binding(
        fixture.cfg.clone(),
        &services,
        Arc::clone(&fixture.client),
        fixture.store.as_ref(),
        fixture.claimed.clone(),
        guard,
        CancellationToken::new(),
        &mut None,
        admit,
        fixture.resolve_remote(),
        Some(binding),
    )
    .await
}

fn mount_llm_ok(server: &MockServer) -> impl Future<Output = ()> + '_ {
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "model": "fake-model",
            "choices": [{
                "message": {"role": "assistant", "content": "{\"findings\":[]}"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}
        })))
        .mount(server)
}

fn mount_llm_status(server: &MockServer, status: u16) -> impl Future<Output = ()> + '_ {
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(status)
                .insert_header("retry-after", "0")
                .set_body_json(json!({"error": {"message": "upstream unavailable"}})),
        )
        .mount(server)
}

async fn in_process_llm_503(fixture: &mut ClaimFixture) {
    in_process_llm(fixture);
    // Retry-After: 0 still observes the client's exponential backoff floor.
    fixture.llm_retry_base_delay = Some(Duration::from_millis(8));
    mount_llm_status(&fixture.server, 503).await;
}

/// Success pin: a completing in-process engine run
/// resets a seeded failure streak (observe_success at the Ok arm).
#[tokio::test]
#[serial_test::serial]
async fn llm_circuit_success_resets_failure_streak() {
    let (remote_dir, base_sha, _mid, head_sha) = fresh_remote("claim-llmcircuit-ok-git");
    let mut fixture = claim_fixture(
        "claim-llmcircuit-ok",
        remote_dir,
        base_sha,
        head_sha.clone(),
        pr_row_open(&head_sha),
    )
    .await;
    in_process_llm(&mut fixture);
    mount_llm_ok(&fixture.server).await;
    let (store, origin) = llm_circuit_parts(&fixture);
    seed_llm_failures(&store, &origin, 2);

    let mut guard = fixture.new_guard();
    let outcome =
        run_claim_with_llm_binding(&fixture, &mut guard, llm_binding(&store, &origin, None))
            .await
            .expect("claim runs");
    assert_eq!(outcome, TickOutcome::Processed);
    assert_eq!(queue_entry(&fixture.store).phase, ReviewPhase::Done);

    let row = llm_row(&store, &origin);
    assert_eq!(row.state, CircuitState::Closed);
    assert_eq!(
        row.consecutive_failures, 0,
        "engine success resets the streak"
    );
    assert_eq!(row.opened_at, None);
}

fn assert_worker_retry(
    fixture: &ClaimFixture,
    outcome: TickOutcome,
    cause: &str,
    store: &Arc<std::sync::Mutex<CircuitStore>>,
    before: &caduceus::scheduler::circuit::CircuitRecord,
) {
    assert_eq!(outcome, TickOutcome::Processed);
    let entry = queue_entry(&fixture.store);
    assert_eq!(entry.phase, ReviewPhase::Queued);
    assert_eq!(entry.attempts, 1, "worker failure must spend one attempt");
    assert!(entry.next_attempt_at.is_some());
    assert_eq!(entry.last_run_id, None);
    assert!(
        entry
            .last_error
            .as_deref()
            .is_some_and(|error| error.contains(cause)),
        "expected {cause:?}, got {:?}",
        entry.last_error
    );
    let after = llm_row(store, &before.scope_id);
    assert_eq!(before.state, CircuitState::Closed);
    assert_eq!(before.consecutive_failures, 2);
    assert_eq!(
        after.consecutive_failures, 2,
        "worker failure changed the provider streak"
    );
    assert_eq!(after.state, CircuitState::Closed);
    assert_eq!(after.opened_at, None);
    assert_eq!(after.last_failure_at, before.last_failure_at);
    assert_eq!(after.last_probe_at, before.last_probe_at);
}

fn partial_result(store: &ReviewStore) -> caduceus::review::ReviewResult {
    let rows = history_rows(store);
    assert_eq!(rows.len(), 1);
    let result: caduceus::review::ReviewResult =
        serde_json::from_str(&rows[0].result_json).unwrap();
    let review = result.review.as_ref().expect("partial review");
    assert!(review.findings.is_empty());
    assert!(review.summary.starts_with("**Incomplete review:**"));
    result
}

#[tokio::test]
#[serial_test::serial]
async fn llm_circuit_worker_envelope_decode_spends_only_a_worker_attempt() {
    use caduceus::executor::oci_tail::{oci_run_output_dir, PREP_INPUT_FILE_NAME};
    use caduceus::executor::sandbox_spec::WORKER_LLM_API_KEY_ENV;

    let (remote, base, _, head) = fresh_remote("claim-decode-git");
    let mut fixture = claim_fixture(
        "claim-decode",
        remote,
        base,
        head.clone(),
        pr_row_open(&head),
    )
    .await;
    fixture.cfg.llm.base_url = Some(format!("{}/v1", fixture.server.uri()));
    fixture.cfg.llm.model = Some("fake-model".into());
    let sandbox = fixture.cfg.sandbox.as_mut().unwrap();
    sandbox.model = fixture.cfg.llm.model.clone();
    sandbox.pass_env = vec![WORKER_LLM_API_KEY_ENV.into()];
    let (store, origin) = llm_circuit_parts(&fixture);
    seed_llm_failures(&store, &origin, 2);
    let before = llm_row(&store, &origin);

    // An executor error bypasses circuit recording. Successful execution with malformed
    // output reaches the host's binary-worker decoder and the shared classification guard.
    let state_dir = fixture.cfg.state_dir.clone();
    let executor = Arc::new(MockExecutor {
        f: move |spec: &ExecutorSpec| {
            let output = oci_run_output_dir(&state_dir, &spec.run_id);
            assert!(output.join(PREP_INPUT_FILE_NAME).is_file());
            let path = output.join("worker-result.json");
            std::fs::write(&path, b"{").unwrap();
            ok_outcome(path)
        },
    });
    let outcome = run_bound_claim(
        &fixture,
        &mut fixture.new_guard(),
        llm_binding(&store, &origin, None),
        executor,
    )
    .await
    .expect("claim routes a rejected envelope");
    assert_worker_retry(
        &fixture,
        outcome,
        "malformed envelope JSON",
        &store,
        &before,
    );
    assert!(history_rows(&fixture.store).is_empty());
}

/// A signaled binary-worker exit without a result envelope must
/// route as a Worker retry that names the exit status and signal —
/// with no engine log to point at and no configuration-error
/// mislabel — and must leave the LLM circuit untouched.
#[tokio::test]
#[serial_test::serial]
async fn binary_oci_signaled_exit_without_result_reports_status_without_config_error() {
    use caduceus::executor::oci_tail::oci_run_output_dir;
    use caduceus::executor::sandbox_spec::WORKER_LLM_API_KEY_ENV;

    let (remote, base, _, head) = fresh_remote("claim-signaled-exit-git");
    let mut fixture = claim_fixture(
        "claim-signaled-exit",
        remote,
        base,
        head.clone(),
        pr_row_open(&head),
    )
    .await;
    fixture.cfg.llm.base_url = Some(format!("{}/v1", fixture.server.uri()));
    fixture.cfg.llm.model = Some("fake-model".into());
    let sandbox = fixture.cfg.sandbox.as_mut().unwrap();
    sandbox.model = fixture.cfg.llm.model.clone();
    sandbox.pass_env = vec![WORKER_LLM_API_KEY_ENV.into()];
    let (store, origin) = llm_circuit_parts(&fixture);
    seed_llm_failures(&store, &origin, 2);
    let before = llm_row(&store, &origin);

    let state_dir = fixture.cfg.state_dir.clone();
    let seen_result_path = Arc::new(std::sync::Mutex::new(None::<PathBuf>));
    let seen = Arc::clone(&seen_result_path);
    let executor = Arc::new(MockExecutor {
        f: move |spec: &ExecutorSpec| {
            // Killed by signal mid-run: no result envelope, no
            // engine log retained.
            let path = oci_run_output_dir(&state_dir, &spec.run_id).join("worker-result.json");
            *seen.lock().expect("result path lock") = Some(path.clone());
            ExecutorOutcome {
                outcome: SupervisorOutcome {
                    status: 137,
                    signaled: true,
                    timed_out: false,
                    cancelled: false,
                    disk_pressure: false,
                },
                result_path: path,
                image_digest: None,
                image_repo_digest: None,
                image_pin_digest: None,
            }
        },
    });
    let outcome = run_bound_claim(
        &fixture,
        &mut fixture.new_guard(),
        llm_binding(&store, &origin, None),
        executor,
    )
    .await
    .expect("claim routes a missing envelope");
    assert_worker_retry(&fixture, outcome, "status 137", &store, &before);

    let entry = queue_entry(&fixture.store);
    let last_error = entry.last_error.as_deref().unwrap_or_default();
    assert!(last_error.contains("signaled"), "got: {last_error}");
    assert!(
        !last_error.contains("engine.log"),
        "no engine log was retained: {last_error}"
    );
    assert!(
        !last_error.contains("configuration error"),
        "got: {last_error}"
    );
    let result_path = seen_result_path
        .lock()
        .expect("result path lock")
        .clone()
        .expect("mock ran");
    assert_eq!(
        last_error
            .matches(&result_path.display().to_string())
            .count(),
        1,
        "result path must appear exactly once: {last_error}"
    );
    assert!(history_rows(&fixture.store).is_empty());
}

#[tokio::test]
#[serial_test::serial]
async fn llm_circuit_in_process_deadline_spends_only_a_worker_attempt() {
    let (remote, base, _, head) = fresh_remote("claim-deadline-git");
    let mut fixture = claim_fixture(
        "claim-deadline",
        remote,
        base,
        head.clone(),
        pr_row_open(&head),
    )
    .await;
    in_process_llm(&mut fixture);
    // With an expired launch deadline every lane skips. The engine routes this as Worker.
    fixture.cfg.run_timeout_seconds = 0;
    let (store, origin) = llm_circuit_parts(&fixture);
    seed_llm_failures(&store, &origin, 2);
    let before = llm_row(&store, &origin);
    let outcome = run_claim_with_llm_binding(
        &fixture,
        &mut fixture.new_guard(),
        llm_binding(&store, &origin, None),
    )
    .await
    .expect("claim routes a zero-lane partial");
    assert_worker_retry(&fixture, outcome, "skipped_deadline", &store, &before);
    let result = partial_result(&fixture.store);
    assert!(result.meta.lane_failures.is_empty());
    let reason = result.meta.degraded_reason.expect("partial review reason");
    for lane in caduceus::review::engine::lanes::LANES {
        assert!(
            reason.contains(&format!("lane {} skipped (skipped_deadline)", lane.id)),
            "{reason}"
        );
    }
    assert!(fixture
        .server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .all(|request| request.url.path() != "/v1/chat/completions"));
}

#[tokio::test]
#[serial_test::serial]
async fn llm_circuit_infra_failure_counts_and_opens_at_threshold() {
    let (remote_dir, base_sha, _mid, head_sha) = fresh_remote("claim-llmcircuit-503-git");
    let mut fixture = claim_fixture(
        "claim-llmcircuit-503",
        remote_dir,
        base_sha,
        head_sha.clone(),
        pr_row_open(&head_sha),
    )
    .await;
    in_process_llm_503(&mut fixture).await;
    let (store, origin) = llm_circuit_parts(&fixture);
    seed_llm_failures(&store, &origin, 2);
    let before = llm_row(&store, &origin);
    assert_eq!(before.state, CircuitState::Closed);
    assert_eq!(before.consecutive_failures, 2);

    let mut guard = fixture.new_guard();
    let outcome =
        run_claim_with_llm_binding(&fixture, &mut guard, llm_binding(&store, &origin, None))
            .await
            .expect("claim routes, not Err");
    assert_eq!(
        outcome,
        TickOutcome::Failed,
        "infrastructure routing reports Failed for the attempt"
    );
    let entry = queue_entry(&fixture.store);
    assert_eq!(entry.phase, ReviewPhase::Queued, "infra failure requeues");
    assert_eq!(entry.attempts, 0, "run survival: attempts untouched");
    assert!(entry.next_attempt_at.is_some());
    assert_eq!(entry.last_run_id, None);

    let lanes = caduceus::review::engine::lanes::LANES;
    let result = partial_result(&fixture.store);
    assert_eq!(result.meta.lane_failures.len(), lanes.len());
    for (failure, lane) in result.meta.lane_failures.iter().zip(lanes) {
        assert_eq!(failure.lane, lane.id);
        assert_eq!(failure.class, "infrastructure");
        assert!(failure.message.contains("LLM API status 503"));
        assert!(failure.message.contains("retry budget exhausted"));
    }
    // Group identical retries without coupling the test to the wording of lane prompts.
    let mut sends = std::collections::HashMap::new();
    for request in fixture.server.received_requests().await.unwrap() {
        if request.method.as_str() == "POST" && request.url.path() == "/v1/chat/completions" {
            *sends.entry(request.body).or_insert(0usize) += 1;
        }
    }
    assert_eq!(sends.len(), lanes.len());
    for count in sends.values() {
        assert_eq!(*count, 1 + caduceus::llm::client::DEFAULT_MAX_RETRIES);
    }

    let row = llm_row(&store, &origin);
    assert_eq!(row.state, CircuitState::Open, "third failure opens");
    assert_eq!(row.consecutive_failures, 3);
    assert!(row.opened_at.is_some());
}

/// L4 S5 guard pin: a static-only zero-Ok publish (every lane
/// fails infra, but the tier-A static finding is present)
/// keeps the pre-S5 success route — success recorded (streak
/// reset) and phase Done — instead of zero-Ok failure routing.
#[tokio::test]
#[serial_test::serial]
async fn llm_circuit_static_only_zero_ok_keeps_success_route() {
    let (remote_dir, base_sha, head_sha) =
        fresh_remote_static_trigger("claim-llmcircuit-static-git");
    let mut fixture = claim_fixture(
        "claim-llmcircuit-static",
        remote_dir,
        base_sha,
        head_sha.clone(),
        pr_row_open(&head_sha),
    )
    .await;
    in_process_llm_503(&mut fixture).await;
    let (store, origin) = llm_circuit_parts(&fixture);
    seed_llm_failures(&store, &origin, 2);

    let mut guard = fixture.new_guard();
    let outcome =
        run_claim_with_llm_binding(&fixture, &mut guard, llm_binding(&store, &origin, None))
            .await
            .expect("claim routes, not Err");
    assert_eq!(
        outcome,
        TickOutcome::Processed,
        "static-only publish succeeds"
    );
    let entry = queue_entry(&fixture.store);
    assert_eq!(entry.phase, ReviewPhase::Done, "static-only keeps Done");
    assert_eq!(entry.attempts, 0, "no retry burn");

    let row = llm_row(&store, &origin);
    assert_eq!(row.consecutive_failures, 0, "success resets the streak");
    assert_eq!(row.state, CircuitState::Closed);
}

/// Non-recording pin (Terminal): a deterministic 400
/// classifies Terminal at the engine arm and leaves the LLM
/// row untouched.
#[tokio::test]
#[serial_test::serial]
async fn llm_circuit_terminal_error_not_recorded() {
    let (remote_dir, base_sha, _mid, head_sha) = fresh_remote("claim-llmcircuit-400-git");
    let mut fixture = claim_fixture(
        "claim-llmcircuit-400",
        remote_dir,
        base_sha,
        head_sha.clone(),
        pr_row_open(&head_sha),
    )
    .await;
    in_process_llm(&mut fixture);
    mount_llm_status(&fixture.server, 400).await;
    let (store, origin) = llm_circuit_parts(&fixture);
    seed_llm_failures(&store, &origin, 2);
    let before = llm_row(&store, &origin);

    let mut guard = fixture.new_guard();
    let _outcome =
        run_claim_with_llm_binding(&fixture, &mut guard, llm_binding(&store, &origin, None))
            .await
            .expect("claim routes");
    assert_eq!(
        queue_entry(&fixture.store).phase,
        ReviewPhase::NeedsAttention,
        "terminal route"
    );

    let after = llm_row(&store, &origin);
    assert_eq!(after.consecutive_failures, 2, "terminal records nothing");
    assert_eq!(after.state, CircuitState::Closed);
    assert_eq!(after.last_failure_at, before.last_failure_at);
}

/// Non-recording pin (wrong site): a GitHub PR-fetch
/// 500 is Infrastructure-classed by the handler but arises
/// before the engine — the LLM row must stay untouched
/// (site-based attribution).
#[tokio::test]
#[serial_test::serial]
async fn llm_circuit_github_fetch_failure_not_recorded() {
    let (remote_dir, base_sha, _mid, head_sha) = fresh_remote("claim-llmcircuit-gh-git");
    let mut fixture = claim_fixture(
        "claim-llmcircuit-gh",
        remote_dir,
        base_sha,
        head_sha.clone(),
        pr_row_open(&head_sha),
    )
    .await;
    in_process_llm(&mut fixture);
    let (store, origin) = llm_circuit_parts(&fixture);
    seed_llm_failures(&store, &origin, 2);

    Mock::given(method("GET"))
        .and(path("/repos/owner/r/pulls/7"))
        .respond_with(ResponseTemplate::new(500))
        .with_priority(1)
        .mount(&fixture.server)
        .await;

    let mut guard = fixture.new_guard();
    let _outcome =
        run_claim_with_llm_binding(&fixture, &mut guard, llm_binding(&store, &origin, None))
            .await
            .expect("claim routes");
    let entry = queue_entry(&fixture.store);
    assert_eq!(entry.phase, ReviewPhase::Queued, "GitHub infra requeues");
    assert_eq!(entry.attempts, 0);

    let row = llm_row(&store, &origin);
    assert_eq!(
        row.consecutive_failures, 2,
        "pre-engine failure records nothing"
    );
    assert_eq!(row.state, CircuitState::Closed);
}

/// Probe pin: a probing claim's engine failure reopens
/// via the probe path (opened_at refreshed) AND emits the
/// transition audit event even though the row stays Open
/// (Open→Open was silent in the pr-surface precedent).
#[tokio::test]
#[serial_test::serial]
async fn llm_circuit_probe_failure_reopens_and_audit_emits() {
    let (remote_dir, base_sha, _mid, head_sha) = fresh_remote("claim-llmcircuit-probe-git");
    let mut fixture = claim_fixture(
        "claim-llmcircuit-probe",
        remote_dir,
        base_sha,
        head_sha.clone(),
        pr_row_open(&head_sha),
    )
    .await;
    in_process_llm_503(&mut fixture).await;
    let (store, origin) = llm_circuit_parts(&fixture);
    seed_llm_failures(&store, &origin, 3);
    // Age the open row into half-open probe shape.
    let seeded_opened_at = {
        use caduceus::orchestration::Clock as _;
        let now = SystemClock.now_unix();
        let guard = store.lock().expect("circuit lock");
        guard
            .conn()
            .execute(
                "UPDATE circuit_state SET state = 'half_open', opened_at = ?1, last_probe_at = ?2 \
                 WHERE scope = 'provider' AND scope_id = ?3",
                rusqlite::params![now - 2000, now - 1900, origin],
            )
            .expect("seed half-open row");
        now - 2000
    };

    let capture_dir = tempfile::tempdir().expect("capture tempdir");
    let capture = capture_dir.path().join("events.log");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&capture)
        .expect("open capture file");
    let subscriber = build_test_subscriber(std::sync::Mutex::new(file));
    let mut guard = fixture.new_guard();
    let outcome = {
        let _log_guard = tracing::subscriber::set_default(subscriber);
        tracing::callsite::rebuild_interest_cache();
        run_claim_with_llm_binding(
            &fixture,
            &mut guard,
            llm_binding(&store, &origin, Some(seeded_opened_at + 100)),
        )
        .await
        .expect("claim routes")
    };
    tracing::callsite::rebuild_interest_cache();
    assert_eq!(
        outcome,
        TickOutcome::Failed,
        "infrastructure routing reports Failed for the attempt"
    );

    let row = llm_row(&store, &origin);
    assert_eq!(row.state, CircuitState::Open, "failed probe reopens");
    assert_eq!(row.consecutive_failures, 4);
    assert!(
        row.opened_at.expect("opened_at") > seeded_opened_at,
        "probe failure refreshes opened_at"
    );

    let body = std::fs::read_to_string(&capture).expect("read capture");
    assert!(
        body.contains("circuit state transition"),
        "every probe outcome audit-emits, Open→Open included; log: {body}"
    );
}

#[test]
fn loop_budgets_for_prep_uses_churn_not_only_file_count() {
    // Gen-1 seam pin: the production call site must feed
    // (files, churn) in that order — a swap compiles and
    // would select B3 (churn read as file count) for a
    // small-file, high-churn PR instead of B1.
    let mut churn_diff = String::from("@@ -1,200 +1,200 @@\n");
    for _ in 0..200 {
        churn_diff.push_str("-old line\n");
    }
    for _ in 0..200 {
        churn_diff.push_str("+new line\n");
    }
    let file = |path: &str, diff: String| ChangedFile {
        path: path.to_string(),
        orig_path: None,
        status: 'M',
        diff: diff.clone(),
        added_lines: parse_added_lines(&diff),
    };
    let bundle = |files: Vec<ChangedFile>| PrepBundle {
        schema_version: 1,
        target: ReviewTarget {
            repository: RepositoryId {
                owner: "owner".to_string(),
                repo: "r".to_string(),
            },
            pull_request: 7,
            head_sha: "a".repeat(40),
            base_sha: "b".repeat(40),
            base_ref: "main".to_string(),
            merge_base: "b".repeat(40),
        },
        pr_title: String::new(),
        pr_body: String::new(),
        discussion: String::new(),
        changed_files: files,
        skipped_files: vec![],
        prior_findings: vec![],
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(3600);

    // 2 files, 400 churn: churn alone forces B1 over B0.
    let high_churn = bundle(vec![
        file("src/a.rs", churn_diff),
        file("src/b.rs", String::new()),
    ]);
    let budgets = loop_budgets_for_prep(
        &high_churn,
        deadline,
        caduceus::infra::config::BudgetPreset::Recommended,
        &caduceus::infra::config::ExpertLimits::default(),
    );
    assert_eq!(budgets.max_rounds, 56, "churn>250 must promote B0->B1");
    assert_eq!(budgets.max_tokens, 3_100_000);
    assert_eq!(budgets.diet_retain_keys, 8, "B1 diet retention keys");
    assert_eq!(budgets.deadline, Some(deadline));

    // 2 files, small churn: stays B0.
    let low_churn = bundle(vec![
        file("src/a.rs", "@@ -1,1 +1,1 @@\n+x\n".to_string()),
        file("src/b.rs", String::new()),
    ]);
    let budgets = loop_budgets_for_prep(
        &low_churn,
        deadline,
        caduceus::infra::config::BudgetPreset::Recommended,
        &caduceus::infra::config::ExpertLimits::default(),
    );
    assert_eq!(budgets.max_rounds, 40);
    assert_eq!(budgets.max_tokens, 2_200_000);
    assert_eq!(
        budgets.diet_retain_keys, 5,
        "B0 diet retention keys unchanged"
    );

    // 16 files, small churn: file count alone promotes to B2,
    // and the diet key count follows the same bucket.
    let many_files = bundle(
        (0..16)
            .map(|i| file(&format!("src/f{i}.rs"), "@@ -1,1 +1,1 @@\n+x\n".to_string()))
            .collect(),
    );
    let budgets = loop_budgets_for_prep(
        &many_files,
        deadline,
        caduceus::config::BudgetPreset::Recommended,
        &caduceus::config::ExpertLimits::default(),
    );
    assert_eq!(budgets.max_rounds, 72, "16 files must promote B1->B2");
    assert_eq!(budgets.diet_retain_keys, 10, "B2 diet retention keys");
}

fn prep_file(path: &str, diff: String) -> ChangedFile {
    ChangedFile {
        path: path.to_string(),
        orig_path: None,
        status: 'M',
        diff: diff.clone(),
        added_lines: parse_added_lines(&diff),
    }
}

fn prep_bundle(files: Vec<ChangedFile>) -> PrepBundle {
    PrepBundle {
        schema_version: 1,
        target: ReviewTarget {
            repository: RepositoryId {
                owner: "owner".to_string(),
                repo: "r".to_string(),
            },
            pull_request: 7,
            head_sha: "a".repeat(40),
            base_sha: "b".repeat(40),
            base_ref: "main".to_string(),
            merge_base: "b".repeat(40),
        },
        pr_title: String::new(),
        pr_body: String::new(),
        discussion: String::new(),
        changed_files: files,
        skipped_files: vec![],
        prior_findings: vec![],
    }
}

fn load_preset_config(extra_review: &str) -> Config {
    let dir = tempfile::tempdir().expect("config tempdir");
    let path = dir.path().join("config.yaml");
    let body = format!(
        "state_dir: \"{}/state\"\n\
         sandbox:\n  image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n\
         review:\n{}",
        dir.path().display(),
        extra_review
    );
    std::fs::write(&path, body).expect("write config");
    let cfg = Config::load_from(&path).expect("config loads");
    std::mem::forget(dir);
    cfg
}

#[test]
fn frugal_config_threading_scales_loop_budgets_at_seam() {
    let cfg = load_preset_config("  budget_preset: frugal\n");
    let small = prep_bundle(vec![prep_file(
        "src/a.rs",
        "@@ -1,1 +1,1 @@\n+x\n".to_string(),
    )]);
    let budgets = loop_budgets_for_prep(
        &small,
        std::time::Instant::now(),
        caduceus::infra::config::review_budget_preset(&cfg),
        &caduceus::infra::config::review_expert_limits(&cfg),
    );
    assert_eq!(budgets.max_rounds, 30, "frugal B0 rounds (design §6.4)");
    assert_eq!(budgets.max_calls, 120, "frugal B0 calls");
    assert_eq!(budgets.max_tokens, 1_650_000, "frugal B0 token wall");
}

#[test]
fn expert_config_threading_overrides_loop_budgets_at_seam() {
    let cfg = load_preset_config("  budget_preset: expert\n  limits:\n    rounds: 7\n");
    let small = prep_bundle(vec![prep_file(
        "src/a.rs",
        "@@ -1,1 +1,1 @@\n+x\n".to_string(),
    )]);
    let budgets = loop_budgets_for_prep(
        &small,
        std::time::Instant::now(),
        caduceus::infra::config::review_budget_preset(&cfg),
        &caduceus::infra::config::review_expert_limits(&cfg),
    );
    assert_eq!(budgets.max_rounds, 7, "expert limits.rounds override");
    assert_eq!(budgets.max_calls, 160, "recommended B0 calls unchanged");
    assert_eq!(
        budgets.max_tokens, 2_200_000,
        "recommended B0 token wall unchanged"
    );
}
