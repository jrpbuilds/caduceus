//! Shared harness for the E2E PR lifecycle test (
//! "End-to-end" row).
//!
//! No-stub harness: a wiremock fake GitHub API, a real local
//! bare git remote, the real daemon dispatch/finalizer/store
//! code, and an in-process fake executor that replicates the
//! former `review_harness.py` contract: it asserts the rendered
//! `worker-prompt.md` section order and schema version, then
//! writes the scripted result document for the selected kind
//! (`pass`, `fail`, `inconsistent`, `malformed`, `oversized`).
//!
//! The harness previously drove the real
//! `caduceus __worker-supervisor` subprocess through
//! `ReleaseBinary::locate()`; the supervisor and the
//! host worker command setting were deleted, so
//! the transport is now this fake — dispatch, finalizer, store,
//! and publication still run the real production code.

#![allow(dead_code)]

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::Command;
use std::sync::Arc;

use caduceus::config::{Config, PublicationMode, ReviewConfig};
use caduceus::executor::{Executor, ExecutorOutcome, ExecutorSpec, SupervisorOutcome};
use caduceus::github::{Client, HttpCache};
use caduceus::meta::TickOutcome;
use caduceus::orchestration::{ReviewRunGuard, Services, SystemClock};
use caduceus::review::{RepositoryId, ReviewTarget};
use caduceus::scheduler::{DrainConfig, Pool};
use caduceus::state::review::ReviewStore;
use caduceus::worktree::GitRunner;
use tokio_util::sync::CancellationToken;

use crate::fixtures::{tempdir, MockGitHub};

/// The PR number every wire row uses (mirrors the fixtures).
pub const PR: u64 = 7;
/// The sticky comment id the mock returns for a successful create.
pub const STICKY_COMMENT_ID: u64 = 4242;

/// State backend the harness opens.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Backend {
    Json,
    Sqlite,
}

impl Backend {
    fn label(self, name: &str) -> String {
        match self {
            Backend::Json => format!("{name}-json"),
            Backend::Sqlite => format!("{name}-sqlite"),
        }
    }

    fn state_backend(self) -> &'static str {
        match self {
            Backend::Json => "json",
            Backend::Sqlite => "sqlite",
        }
    }
}

/// Bare remote with `main` (A), `feature` (B → C). Returns
/// `(A, B, C)`; commits use empty trees (mirror of
/// `review_discovery_test.rs`). B and C are both reachable from
/// `refs/heads/feature`, so the SHA-anchored fetches inside admission
/// and `ReviewWorktree::create_review` succeed against the `file://`
/// remote.
fn init_bare_remote_with_feature(path: &std::path::Path) -> (String, String, String) {
    let run = |cmd: &mut Command| {
        let output = cmd.output().expect("spawn command");
        assert!(
            output.status.success(),
            "command failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    run(Command::new("git").arg("init").arg("--bare").arg(path));
    run(Command::new("git")
        .current_dir(path)
        .args(["symbolic-ref", "HEAD", "refs/heads/main"]));
    let tree = {
        let output = Command::new("git")
            .current_dir(path)
            .args(["hash-object", "-w", "-t", "tree", "/dev/null"])
            .output()
            .expect("hash-object");
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };
    let commit = |message: &str, parent: Option<&str>| -> String {
        let mut args = vec!["commit-tree".to_string(), tree.clone()];
        if let Some(p) = parent {
            args.push("-p".to_string());
            args.push(p.to_string());
        }
        args.push("-m".to_string());
        args.push(message.to_string());
        let output = Command::new("git")
            .current_dir(path)
            .args(&args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .expect("commit-tree");
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };
    let commit_a = commit("base", None);
    run(Command::new("git")
        .current_dir(path)
        .args(["update-ref", "refs/heads/main", &commit_a]));
    let commit_b = commit("feature", Some(&commit_a));
    let commit_c = commit("feature tip", Some(&commit_b));
    run(Command::new("git").current_dir(path).args([
        "update-ref",
        "refs/heads/feature",
        &commit_c,
    ]));
    (commit_a, commit_b, commit_c)
}

/// The fork remote: a bare clone of the base
/// remote. It can serve the fork PR's head SHA (the fork's objects)
/// while the base repo stays the trusted origin the quarantine
/// clones from.
fn fork_remote_fixture(base_dir: &std::path::Path, fork_dir: &std::path::Path) {
    let output = Command::new("git")
        .args(["clone", "--bare"])
        .arg(base_dir)
        .arg(fork_dir)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
        .expect("git clone fork remote");
    assert!(
        output.status.success(),
        "git clone fork remote failed ({}); stderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A `/pulls` row (also served as the single-PR fetch row) whose
/// SHAs are the REAL commits of the local remote — never the literal
/// fixture SHAs (`bbbb2222…`, `cccc3333…`), which do not exist in the
/// remote (plan R3).
fn pr_wire_row(base_sha: &str, head_sha: &str) -> serde_json::Value {
    serde_json::json!({
        "number": PR,
        "title": "E2E lifecycle PR",
        "body": "Lifecycle fixture for issue #322.",
        "state": "open",
        "draft": false,
        "merged": false,
        "merged_at": null,
        "user": { "login": "octocat" },
        "base": { "ref": "main", "sha": base_sha, "repo": { "full_name": "owner/r" } },
        "head": { "ref": "feature-x", "sha": head_sha, "repo": { "full_name": "owner/r" } }
    })
}

/// A FORK `/pulls` row: the base repo is the
/// trusted `owner/r`; the head repo is the attacker-controlled
/// `forkuser/r` fork carrying the PR head SHA.
fn fork_pr_wire_row(base_sha: &str, head_sha: &str) -> serde_json::Value {
    serde_json::json!({
        "number": PR,
        "title": "fork PR",
        "body": "Fork lifecycle fixture for issue #337.",
        "state": "open",
        "draft": false,
        "merged": false,
        "merged_at": null,
        "user": { "login": "octocat" },
        "base": { "ref": "main", "sha": base_sha, "repo": { "full_name": "owner/r" } },
        "head": { "ref": "feature-x", "sha": head_sha, "repo": { "full_name": "forkuser/r" } }
    })
}

/// In-process fake executor replicating the former
/// `review_harness.py` worker contract (see module docs). The
/// selected result kind is shared with the harness so
/// `worker_cfg(kind)` picks the scripted outcome per claim.
struct FakeExecutor {
    kind: Arc<std::sync::Mutex<String>>,
}

impl Executor for FakeExecutor {
    fn run<'a>(
        &'a self,
        spec: &'a ExecutorSpec,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = caduceus::error::CaduceusResult<ExecutorOutcome>>
                + Send
                + 'a,
        >,
    > {
        let kind = self.kind.lock().expect("kind lock poisons").clone();
        let worktree = spec.worktree.clone();
        Box::pin(async move {
            let prompt_path = worktree.join("worker-prompt.md");
            let prompt = std::fs::read_to_string(&prompt_path).unwrap_or_else(|err| {
                panic!("fake executor reads {}: {err}", prompt_path.display())
            });
            assert_section_order(&prompt);
            let schema_version = schema_version_from_prompt(&prompt);
            let (status, body) = scripted_body(&kind, schema_version);
            let result_path = worktree.join(caduceus::worker::worker_contract::WORKER_RESULT_FILE);
            std::fs::write(&result_path, body).expect("fake executor writes result");
            Ok(ExecutorOutcome {
                outcome: SupervisorOutcome {
                    status,
                    signaled: false,
                    timed_out: false,
                    cancelled: false,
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

/// The six fixed-order prompt section headings, mirroring
/// the former `review_harness.py` assertion.
const SECTION_HEADINGS: &[&str] = &[
    "## 1. Daemon instructions and review policy",
    "## 2. Output schema (ReviewResult v",
    "## 3. Pull request metadata (untrusted)",
    "## 4. Review diff over merge base (untrusted)",
    "## 5. Repository context (untrusted)",
    "## 6. PR discussion (untrusted)",
];

fn assert_section_order(prompt: &str) {
    let mut positions = Vec::new();
    for heading in SECTION_HEADINGS {
        let pos = prompt
            .find(heading)
            .unwrap_or_else(|| panic!("fake executor: missing prompt section {heading:?}"));
        positions.push(pos);
    }
    let mut sorted = positions.clone();
    sorted.sort_unstable();
    assert_eq!(
        positions, sorted,
        "fake executor: prompt section order violated (DAR §7 fixed order required)"
    );
}

fn schema_version_from_prompt(prompt: &str) -> u64 {
    let marker = "## 2. Output schema (ReviewResult v";
    let start = prompt
        .find(marker)
        .expect("fake executor: schema version heading present")
        + marker.len();
    let digits: String = prompt[start..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().expect("schema version parses")
}

/// Scripted `(exit status, result-file bytes)` per kind, mirroring
/// `review_harness.py::write_result`.
fn scripted_body(kind: &str, schema_version: u64) -> (i32, Vec<u8>) {
    match kind {
        "malformed" => (2, b"<not valid json>".to_vec()),
        "oversized" => (
            0,
            vec![
                b'x';
                caduceus::worker::worker_contract::MAX_REVIEW_RESULT_FILE_BYTES as usize + 1
            ],
        ),
        "inconsistent" => (
            0,
            serde_json::to_vec(&serde_json::json!({
                "schema_version": schema_version,
                "status": "success",
                "review": {
                    "verdict": "fail",
                    "summary": "Scripted inconsistent FAIL (no blocking findings).",
                    "findings": [],
                },
            }))
            .expect("inconsistent body serializes"),
        ),
        "pass" | "fail" => {
            let pass = kind == "pass";
            let body = serde_json::json!({
                "schema_version": schema_version,
                "status": "success",
                "review": {
                    "verdict": if pass { "pass" } else { "fail" },
                    "summary": if pass {
                        "Scripted PASS: no blocking findings."
                    } else {
                        "Scripted FAIL: deterministic blocking finding."
                    },
                    "findings": if pass {
                        serde_json::json!([])
                    } else {
                        serde_json::json!([{
                            "severity": "blocking",
                            "title": "Scripted blocking finding",
                            "body": "Deterministic finding from the review harness.",
                            "path": "src/lib.rs",
                            "line": 1,
                            "remediation": "Fix the scripted defect.",
                        }])
                    },
                },
            });
            (
                0,
                serde_json::to_vec(&body).expect("scripted body serializes"),
            )
        }
        other => panic!("fake executor: unknown result kind {other:?}"),
    }
}

/// The E2E lifecycle harness: wiremock GitHub + real local bare
/// remote + real store + real supervisor-backed executor, per
/// backend.
pub struct LifecycleHarness {
    /// Scratch root (tempdir) — kept for the harness lifetime.
    pub _root: PathBuf,
    pub gh: MockGitHub,
    pub cfg: Config,
    pub store: Arc<ReviewStore>,
    pub client: Arc<Client>,
    pub runner: GitRunner,
    pub services: Services,
    pub remote_dir: PathBuf,
    /// The fork remote: a bare clone of the base
    /// remote serving the fork PR head SHA under `forkuser/r`.
    pub fork_dir: PathBuf,
    /// Real fixture SHAs: base (A, on main), mid (B, feature~1 — the
    /// FAIL revision head), tip (C, the feature tip — the PASS
    /// revision head).
    pub base_sha: String,
    pub mid_sha: String,
    pub tip_sha: String,
    kind: Arc<std::sync::Mutex<String>>,
}

impl LifecycleHarness {
    /// Build the harness for one backend.
    pub async fn start(label: &str, backend: Backend) -> Self {
        let root = tempdir(&backend.label(label));
        let gh = MockGitHub::start().await;

        let remote_dir = root.join("origin.git");
        let (base_sha, mid_sha, tip_sha) = init_bare_remote_with_feature(&remote_dir);

        // The fork remote: a bare clone of the
        // base so it can serve the fork PR head SHA, while the base
        // repo stays the trusted origin the quarantine clones from.
        let fork_dir = root.join("fork.git");
        fork_remote_fixture(&remote_dir, &fork_dir);

        let mut cfg = Config::test_defaults(&root);
        cfg.api_base = gh.uri();
        cfg.watched_repos = vec!["owner/r".to_string()];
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
            budget_preset: caduceus::infra::config::BudgetPreset::Recommended,
            limits: caduceus::infra::config::ExpertLimits::default(),
            usd_ceiling_micro: None,
            usd_pricing_lookup: false,
            usd_rates: Default::default(),
            usd_rate_sources: Default::default(),
        });
        cfg.state_backend = backend.state_backend().to_string();
        cfg.repo_storage_root = root.join("repos");
        cfg.git_timeout_seconds = 30;

        let store = Arc::new(match backend {
            Backend::Json => ReviewStore::open(&cfg.state_dir).expect("review store opens (json)"),
            Backend::Sqlite => {
                ReviewStore::open_sqlite(&cfg.state_dir).expect("review store opens (sqlite)")
            }
        });

        let cache = HttpCache::open(&cfg.state_dir).expect("http cache opens");
        let client = Arc::new(Client::with_cache(&cfg, cache).expect("client builds"));

        let runner = GitRunner::new(&cfg);
        let pool = Arc::new(
            Pool::new(
                cfg.worker_parallelism,
                DrainConfig::from_seconds_and_ms(
                    cfg.drain_timeout_seconds,
                    cfg.backpressure_budget_ms,
                ),
            )
            .with_lease_store_dir(
                cfg.state_dir.clone(),
                std::time::Duration::from_secs(cfg.worker_lease_ttl_seconds),
            ),
        );

        let kind = Arc::new(std::sync::Mutex::new("pass".to_string()));
        let executor = Arc::new(FakeExecutor {
            kind: Arc::clone(&kind),
        });
        let services = Services::for_tests(
            Arc::new(SystemClock),
            Arc::clone(&client),
            runner.clone(),
            executor,
            Arc::clone(&pool),
        );

        Self {
            _root: root,
            gh,
            cfg,
            store,
            client,
            runner,
            services,
            remote_dir,
            fork_dir,
            base_sha,
            mid_sha,
            tip_sha,
            kind,
        }
    }

    /// Select the fake executor's scripted result kind for the
    /// next claim and return the harness config clone.
    pub fn worker_cfg(&self, kind: &str) -> Config {
        *self.kind.lock().expect("kind lock poisons") = kind.to_string();
        self.cfg.clone()
    }

    /// The `file://` remote URL every resolver returns.
    pub fn remote_url(&self) -> String {
        format!("file://{}", self.remote_dir.display())
    }

    /// The fork remote's `file://` URL — the
    /// URL the fork-URL resolver returns for `forkuser/r`.
    pub fn fork_url(&self) -> String {
        format!("file://{}", self.fork_dir.display())
    }

    // --- wiremock mounts ---------------------------------------------------

    /// Mount `/repos/owner/r/pulls` to serve one open PR whose head is
    /// `head_sha` (re-mounting with a new head simulates the force
    /// push; wiremock serves the most recently mounted match).
    pub async fn mount_pulls(&self, head_sha: &str) {
        self.gh
            .mount(
                "GET",
                "/repos/owner/r/pulls",
                serde_json::json!([pr_wire_row(&self.base_sha, head_sha)]),
            )
            .await;
    }

    /// Mount `/repos/owner/r/pulls` to serve one open FORK PR (head
    /// repo `forkuser/r`).
    pub async fn mount_pulls_fork(&self, head_sha: &str) {
        self.gh
            .mount(
                "GET",
                "/repos/owner/r/pulls",
                serde_json::json!([fork_pr_wire_row(&self.base_sha, head_sha)]),
            )
            .await;
    }

    /// Mount the fork-URL resolver endpoint (`GET /repos/forkuser/r`)
    /// the tick's quarantine seam uses to map the fork's `full_name`
    /// to its `clone_url`.
    pub async fn mount_fork_remote_lookup(&self, fork_url: &str) {
        self.gh
            .mount(
                "GET",
                "/repos/forkuser/r",
                serde_json::json!({ "clone_url": fork_url }),
            )
            .await;
    }

    /// Re-mount `/pulls` with a NEW head at wiremock priority `1` so
    /// it beats the original default-priority mount (same matcher;
    /// wiremock falls back to insertion order only when priorities
    /// tie).
    pub async fn mount_pulls_revision(&self, head_sha: &str) {
        self.gh
            .mount_status_priority(
                "GET",
                "/repos/owner/r/pulls",
                200,
                1,
                serde_json::json!([pr_wire_row(&self.base_sha, head_sha)]),
            )
            .await;
    }

    /// Mount the single-PR fetch (`GET /pulls/7`) + the PR discussion
    /// page (`GET /issues/7/comments`), both required by
    /// `run_review_claim`.
    pub async fn mount_pr_fetch_and_discussion(&self) {
        self.gh
            .mount(
                "GET",
                &format!("/repos/owner/r/pulls/{PR}"),
                pr_wire_row(&self.base_sha, &self.mid_sha),
            )
            .await;
        self.gh
            .mount_paged(
                &format!("/repos/owner/r/issues/{PR}/comments"),
                vec![serde_json::json!([])],
            )
            .await;
    }

    /// Mount the sticky-comment create endpoint (`POST
    /// /issues/{pr}/comments`) with `status` and the returned comment
    /// id. `500` exercises the publish-failure resume path.
    pub async fn mount_comment_create(&self, status: u16, id: u64) {
        self.gh
            .mount_status(
                "POST",
                &format!("/repos/owner/r/issues/{PR}/comments"),
                status,
                serde_json::json!({ "id": id, "body": "" }),
            )
            .await;
    }

    /// Re-mount the sticky-comment create endpoint at wiremock
    /// priority `1` so a recovering endpoint beats an earlier
    /// default-priority failure mount for the same matcher.
    pub async fn mount_comment_create_resume(&self, id: u64) {
        self.gh
            .mount_status_priority(
                "POST",
                &format!("/repos/owner/r/issues/{PR}/comments"),
                201,
                1,
                serde_json::json!({ "id": id, "body": "" }),
            )
            .await;
    }

    /// Mount the sticky-comment update endpoint (`PATCH
    /// /issues/comments/{id}`).
    pub async fn mount_comment_patch(&self, id: u64) {
        self.gh
            .mount(
                "PATCH",
                &format!("/repos/owner/r/issues/comments/{id}"),
                serde_json::json!({ "id": id, "body": "" }),
            )
            .await;
    }

    /// Mount the idempotency compare (`GET /issues/comments/{id}`)
    /// with a body different from the PASS render so the PASS
    /// revision takes the PATCH path.
    pub async fn mount_comment_get(&self, id: u64) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/user"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "login": "caduceus-test" })),
            )
            .mount(self.gh.server())
            .await;
        self.gh
            .mount(
                "GET",
                &format!("/repos/owner/r/issues/comments/{id}"),
                serde_json::json!({
                    "id": id,
                    "body": "stale fail body",
                    "user": { "login": "caduceus-test" },
                }),
            )
            .await;
    }

    // --- phase drivers (the D2 seams) ---------------------------------------

    /// Step 1/4: discovery + admission via `poll_review_step_for_tests`.
    pub async fn drive_discovery(
        &self,
    ) -> caduceus::daemon::tick::review_discovery::ReviewDiscoveryStats {
        let remote_url = self.remote_url();
        caduceus::daemon::tick::review_discovery::poll_review_step_for_tests(
            &["owner/r".to_string()],
            self.client.as_ref(),
            &self.cfg,
            self.store.as_ref(),
            &self.runner,
            &move |_owner: &str, _repo: &str| Ok(remote_url.clone()),
            &|_repository: &caduceus::review::RepositoryId, _head_repo: &str| {
                Box::pin(async { None })
                    as Pin<Box<dyn Future<Output = Option<String>> + Send + 'static>>
            },
        )
        .await
        .expect("discovery step succeeds")
    }

    /// Fork discovery + admission: the same step
    /// driven with the quarantine resolvers — the base remote for the
    /// trusted-origin clone and the REAL GitHub REST
    /// `repos/{owner}/{repo}` lookup (via the wiremock mount) for the
    /// fork URL — exactly the seam the production tick wires.
    pub async fn drive_discovery_fork(
        &self,
    ) -> caduceus::daemon::tick::review_discovery::ReviewDiscoveryStats {
        let remote_url = self.remote_url();
        let client = Arc::clone(&self.client);
        caduceus::daemon::tick::review_discovery::poll_review_step_for_tests(
            &["owner/r".to_string()],
            self.client.as_ref(),
            &self.cfg,
            self.store.as_ref(),
            &self.runner,
            &move |_owner: &str, _repo: &str| Ok(remote_url.clone()),
            &move |_repository: &caduceus::review::RepositoryId, head_repo: &str| {
                let client = Arc::clone(&client);
                let head_repo = head_repo.to_string();
                Box::pin(async move {
                    let response = client
                        .get(
                            &format!("/repos/{head_repo}"),
                            caduceus::github::ACCEPT_VALUE,
                        )
                        .await
                        .ok()?;
                    let repo: serde_json::Value = serde_json::from_slice(&response.body).ok()?;
                    repo.get("clone_url")?.as_str().map(str::to_string)
                }) as Pin<Box<dyn Future<Output = Option<String>> + Send + 'static>>
            },
        )
        .await
        .expect("fork discovery step succeeds")
    }

    /// Step 2/5: claim + full dispatch through the real supervisor +
    /// `review_harness.py` subprocess. Returns the tick outcome and
    /// the run id used for the history-row assertions.
    pub async fn drive_claim(&self, run_id: &str, kind: &str) -> TickOutcome {
        let claimed = self
            .store
            .acquire_next_review(run_id, std::process::id(), chrono::Utc::now())
            .expect("acquire succeeds")
            .expect("an eligible review entry exists");
        assert_eq!(
            claimed.entry.target.pull_request, PR,
            "the claimed entry is PR {PR}"
        );

        let guard = ReviewRunGuard::new(
            claimed.claim.clone(),
            Arc::clone(&self.store),
            self.cfg.state_dir.join("processor.log"),
            claimed.entry.target.clone(),
            self.runner.clone(),
        );
        let mut guard = guard;

        let admit = self
            .services
            .pool
            .admit("repo:owner/r", "owner/r")
            .await
            .expect("pool admits under cap");

        let remote_url = self.remote_url();
        let resolve_remote: caduceus::daemon::tick::per_review::RemoteResolver =
            Arc::new(move |_owner: &str, _repo: &str| Ok(remote_url.clone()));

        let outcome = caduceus::daemon::tick::per_review::run_review_claim_for_tests(
            self.worker_cfg(kind),
            &self.services,
            Arc::clone(&self.client),
            self.store.as_ref(),
            claimed,
            &mut guard,
            CancellationToken::new(),
            &mut None,
            admit,
            resolve_remote,
        )
        .await
        .expect("claim-side dispatch succeeds");
        outcome
    }

    /// Finalizer poll via `poll_publication_step_for_tests`.
    pub async fn drive_finalize(
        &self,
    ) -> caduceus::daemon::tick::review_finalize_step::PublicationStats {
        caduceus::daemon::tick::review_finalize_step::poll_publication_step_for_tests(
            self.client.as_ref(),
            &self.cfg,
            self.store.as_ref(),
        )
        .await
        .expect("finalizer poll succeeds")
    }

    /// The canonical (repo, pr) identity.
    pub fn repository(&self) -> RepositoryId {
        RepositoryId {
            owner: "owner".to_string(),
            repo: "r".to_string(),
        }
    }
}

/// Convenience re-export for tests that drive the store directly.
pub fn review_target(repository: &RepositoryId, head_sha: &str, base_sha: &str) -> ReviewTarget {
    ReviewTarget {
        repository: repository.clone(),
        pull_request: PR,
        head_sha: head_sha.to_string(),
        base_sha: base_sha.to_string(),
        base_ref: "main".to_string(),
        merge_base: base_sha.to_string(),
    }
}

/// Decode a history row's verdict for assertions.
pub fn verdict_of_row(result_json: &str) -> String {
    let doc: serde_json::Value = serde_json::from_str(result_json).expect("history row parses");
    doc["review"]["verdict"]
        .as_str()
        .expect("verdict present")
        .to_string()
}

/// Assert the store holds exactly the expected history rows
/// `(run_id, generation, head_sha, verdict)` in order.
pub fn assert_history(
    store: &ReviewStore,
    repository: &RepositoryId,
    expected: &[(&str, u64, &str, &str)],
) {
    let rows = store
        .history_for_pull_request(repository, PR)
        .expect("history read");
    assert_eq!(
        rows.len(),
        expected.len(),
        "history row count — got {:?}",
        rows.iter()
            .map(|r| (r.review_run_id.as_str(), r.review_generation))
            .collect::<Vec<_>>()
    );
    for (row, (run_id, generation, head_sha, verdict)) in rows.iter().zip(expected) {
        assert_eq!(row.review_run_id, *run_id, "run id");
        assert_eq!(
            row.review_generation, *generation,
            "generation for {run_id}"
        );
        assert_eq!(row.head_sha, *head_sha, "head sha for {run_id}");
        assert_eq!(
            verdict_of_row(&row.result_json),
            *verdict,
            "verdict for {run_id}"
        );
    }
}

/// A validator-correct fabricated `ReviewResultV1` document for the
/// given verdict (the finalizer is history-driven; the row is the
/// durable result).
pub fn fabricated_row(
    repository: &RepositoryId,
    run_id: &str,
    head_sha: &str,
    generation: u64,
    verdict: &str,
) -> caduceus::state::review::ReviewHistoryRow {
    let verdict_enum = if verdict == "fail" {
        caduceus::review::Verdict::Fail
    } else {
        caduceus::review::Verdict::Pass
    };
    let findings = match verdict_enum {
        caduceus::review::Verdict::Fail => vec![caduceus::review::FindingV1 {
            severity: caduceus::review::Severity::Blocking,
            title: "Blocking finding".to_string(),
            body: "Deterministic FAIL finding.".to_string(),
            path: Some("src/lib.rs".to_string()),
            line: Some(1),
            remediation: Some("Fix it.".to_string()),
        }],
        caduceus::review::Verdict::Pass => vec![],
    };
    let result = caduceus::review::ReviewResultV1 {
        schema_version: caduceus::review::REVIEW_SCHEMA_VERSION_V1,
        status: caduceus::review::ExecutionStatus::Success,
        review: Some(caduceus::review::ReviewV1 {
            verdict: verdict_enum,
            summary: format!("Scripted {verdict} summary."),
            findings,
        }),
    };
    caduceus::state::review::ReviewHistoryRow {
        review_run_id: run_id.to_string(),
        repository: repository.clone(),
        pull_request: PR,
        head_sha: head_sha.to_string(),
        review_generation: generation,
        completed_at: chrono::Utc::now(),
        result_json: serde_json::to_string(&result).expect("result serializes"),
    }
}
