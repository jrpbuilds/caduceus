//! Fork quarantine primitive tests.
//!
//! Proves the per-PR quarantine clone end-to-end against real local
//! remotes:
//!
//! - `create` clones the TRUSTED base repo URL into
//!   `<state_dir>/fork-quarantine/<owner>/<repo>/<pr>@<head_sha>/`
//!   and writes a `QUARANTINE_MARKER` (leaf, head_repo, head_sha,
//!   base_sha, timestamp);
//! - `fetch_fork_sha` fetches the fork's head SHA SHA-anchored from
//!   the fork URL (no tracking ref, no fork remote persisted);
//! - `merge_base` computes the base/head merge base INSIDE the
//!   quarantine clone;
//! - `remove` deletes the quarantine directory and writes a forensic
//!   removal marker under `<root>/.removed/`;
//! - the quarantine clone persists `core.hooksPath=/dev/null` and
//!   carries NO `credential.helper` (the runner's `GIT_ASKPASS`
//!   broker is the only credential surface; nothing persists in the
//!   clone).

use std::path::{Path, PathBuf};
use std::process::Command;

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use caduceus::config::{Config, GitHubAppConfig};
use caduceus::daemon::tick::review_discovery::admit_fork_target_for_tests;
use caduceus::repo::fork_quarantine::{
    fork_quarantine_root, quarantine_leaf, quarantine_queue_key, QuarantineMarker,
    QUARANTINE_MARKER_FILENAME, REMOVED_DIRNAME,
};
use caduceus::repo::ForkQuarantine;
use caduceus::review::RepositoryId;
use caduceus::state::review::ReviewStore;
use caduceus::worktree::GitRunner;
use chrono::{Duration, Utc};

#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::{tempdir, test_private_key_pem};

/// Create a bare repo with a root commit on `main`; returns the root
/// commit SHA.
fn init_bare_with_root(path: &Path) -> String {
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
    let commit = {
        let output = Command::new("git")
            .current_dir(path)
            .args(["commit-tree", &tree, "-m", "root"])
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .expect("commit-tree");
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };
    run(Command::new("git")
        .current_dir(path)
        .args(["update-ref", "refs/heads/main", &commit]));
    commit
}

/// Add a child commit (of `parent`) on `refs/heads/<branch>` and
/// return its SHA.
fn add_commit(path: &Path, branch: &str, parent: &str, message: &str) -> String {
    let run = |cmd: &mut Command| {
        let output = cmd.output().expect("spawn command");
        assert!(
            output.status.success(),
            "command failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let tree = {
        let output = Command::new("git")
            .current_dir(path)
            .args(["hash-object", "-w", "-t", "tree", "/dev/null"])
            .output()
            .expect("hash-object");
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };
    let commit = {
        let output = Command::new("git")
            .current_dir(path)
            .args(["commit-tree", &tree, "-p", parent, "-m", message])
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .expect("commit-tree");
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };
    let ref_name = format!("refs/heads/{branch}");
    run(Command::new("git")
        .current_dir(path)
        .args(["update-ref", &ref_name, &commit]));
    commit
}

fn git_config_get(repo: &Path, key: &str) -> String {
    // Scope to the clone's OWN config (`--local`): the daemon never
    // persists a credential.helper in the quarantine clone, but
    // `git config --get` without a scope reads the merged global /
    // system config — CI runners (e.g. macOS `osxkeychain`) ship a
    // global credential.helper, which would trip the posture assert
    // on a clone that is actually clean.
    let output = Command::new("git")
        .current_dir(repo)
        .args(["config", "--local", "--get", key])
        .output()
        .expect("git config --local --get");
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// A base repo (trusted origin) and a fork repo (shares the base
/// history plus one fork commit), both local bare remotes.
struct ForkRemoteFixture {
    root: PathBuf,
    base_url: String,
    fork_url: String,
    base_sha: String,
    fork_head: String,
}

fn fork_remote_fixture(label: &str) -> ForkRemoteFixture {
    let run = |cmd: &mut Command| {
        let output = cmd.output().expect("spawn command");
        assert!(
            output.status.success(),
            "command failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let root = tempdir(label);
    let base_dir = root.join("base.git");
    let base_sha = init_bare_with_root(&base_dir);
    // The fork is a real fork: a bare clone of the base (same
    // history AND same objects), plus its own commit.
    let fork_dir = root.join("fork.git");
    run(Command::new("git").args([
        "clone",
        "--bare",
        &base_dir.to_string_lossy(),
        &fork_dir.to_string_lossy(),
    ]));
    let fork_head = add_commit(&fork_dir, "fork-branch", &base_sha, "fork work");
    ForkRemoteFixture {
        root,
        base_url: format!("file://{}", base_dir.display()),
        fork_url: format!("file://{}", fork_dir.display()),
        base_sha,
        fork_head,
    }
}

fn runner_cfg(root: &Path) -> Config {
    let mut cfg = Config::test_defaults(root);
    cfg.repo_storage_root = root.join("repos");
    cfg.git_timeout_seconds = 30;
    cfg
}

#[tokio::test]
async fn create_clones_base_and_writes_marker() {
    let f = fork_remote_fixture("q-create");
    let cfg = runner_cfg(&f.root);
    let runner = GitRunner::new(&cfg);

    let q = ForkQuarantine::create(
        &runner,
        &cfg.state_dir,
        "owner",
        "repo",
        7,
        &f.fork_head,
        &f.base_sha,
        &f.base_url,
        "attacker/fork",
    )
    .await
    .expect("create");

    let leaf = quarantine_leaf(7, &f.fork_head);
    let expected = fork_quarantine_root(&cfg.state_dir)
        .join("owner")
        .join("repo")
        .join(&leaf);
    assert_eq!(q.path, expected, "quarantine path shape");
    assert!(q.path.join("HEAD").exists(), "bare clone materialised");

    // The clone's origin is the TRUSTED base URL — no fork remote is
    // ever persisted on the quarantine (and never on the production
    // mirror).
    assert_eq!(
        git_config_get(&q.path, "remote.origin.url"),
        f.base_url,
        "origin must be the trusted base repo, not the fork"
    );

    // Provenance marker.
    let marker_raw =
        std::fs::read_to_string(q.path.join(QUARANTINE_MARKER_FILENAME)).expect("marker exists");
    let marker: serde_json::Value = serde_json::from_str(&marker_raw).expect("marker parses");
    assert_eq!(marker["head_repo"], "attacker/fork");
    assert_eq!(marker["head_sha"], f.fork_head);
    assert_eq!(marker["base_sha"], f.base_sha);
    assert_eq!(marker["schema_version"], 1);

    // Credential + hooks posture: no credential.helper persisted,
    // hooks neutralised in the clone's own config.
    assert!(
        git_config_get(&q.path, "credential.helper").is_empty(),
        "no credential.helper may persist in the quarantine clone"
    );
    assert_eq!(
        git_config_get(&q.path, "core.hooksPath"),
        "/dev/null",
        "hooks neutralised in the clone config"
    );
}

#[tokio::test]
async fn fetch_fork_sha_and_merge_base_compute_inside_quarantine() {
    let f = fork_remote_fixture("q-fetch");
    let cfg = runner_cfg(&f.root);
    let runner = GitRunner::new(&cfg);

    let q = ForkQuarantine::create(
        &runner,
        &cfg.state_dir,
        "owner",
        "repo",
        7,
        &f.fork_head,
        &f.base_sha,
        &f.base_url,
        "attacker/fork",
    )
    .await
    .expect("create");

    q.fetch_fork_sha(
        &runner,
        &f.fork_url,
        &f.fork_head,
        &RepositoryId {
            owner: "attacker".to_string(),
            repo: "fork".to_string(),
        },
    )
    .await
    .expect("fork head fetch");

    // The fork HEAD is now present in the quarantine object store.
    let present = Command::new("git")
        .current_dir(&q.path)
        .args(["cat-file", "-e", &format!("{}^{{commit}}", f.fork_head)])
        .status()
        .expect("cat-file");
    assert!(present.success(), "fork head SHA must be present");

    // Merge base computed inside the quarantine clone: the shared
    // root commit.
    let merge_base = q
        .merge_base(&runner, &f.base_sha, &f.fork_head)
        .await
        .expect("merge-base");
    assert_eq!(merge_base, f.base_sha, "fork shares the base root");

    // No tracking ref was created by the SHA-anchored fetch: the
    // fork commit is reachable only via its SHA.
    let refs = Command::new("git")
        .current_dir(&q.path)
        .args(["for-each-ref", "--format=%(refname)"])
        .output()
        .expect("for-each-ref");
    let refs = String::from_utf8_lossy(&refs.stdout);
    assert!(
        !refs.contains("refs/remotes/"),
        "SHA-anchored fetch must not create tracking refs: {refs}"
    );
}

#[tokio::test]
async fn unavailable_fork_sha_surfaces_head_sha_unavailable() {
    let f = fork_remote_fixture("q-unavailable");
    let cfg = runner_cfg(&f.root);
    let runner = GitRunner::new(&cfg);

    let q = ForkQuarantine::create(
        &runner,
        &cfg.state_dir,
        "owner",
        "repo",
        7,
        &f.fork_head,
        &f.base_sha,
        &f.base_url,
        "attacker/fork",
    )
    .await
    .expect("create");

    let ghost = "1111111111111111111111111111111111111111";
    let err = q
        .fetch_fork_sha(
            &runner,
            &f.fork_url,
            ghost,
            &RepositoryId {
                owner: "attacker".to_string(),
                repo: "fork".to_string(),
            },
        )
        .await
        .expect_err("ghost SHA must not fetch");
    assert!(
        matches!(
            err,
            caduceus::error::CaduceusError::HeadShaUnavailable { .. }
        ),
        "expected HeadShaUnavailable, got: {err:?}"
    );
}

#[tokio::test]
async fn find_for_target_locates_the_same_quarantine() {
    let f = fork_remote_fixture("q-find");
    let cfg = runner_cfg(&f.root);
    let runner = GitRunner::new(&cfg);

    ForkQuarantine::create(
        &runner,
        &cfg.state_dir,
        "owner",
        "repo",
        7,
        &f.fork_head,
        &f.base_sha,
        &f.base_url,
        "attacker/fork",
    )
    .await
    .expect("create");

    let target = caduceus::review::ReviewTarget {
        repository: caduceus::review::RepositoryId {
            owner: "owner".to_string(),
            repo: "repo".to_string(),
        },
        pull_request: 7,
        head_sha: f.fork_head.clone(),
        base_sha: f.base_sha.clone(),
        base_ref: "main".to_string(),
        merge_base: f.base_sha.clone(),
    };
    let found = ForkQuarantine::find_for_target(&cfg.state_dir, &target)
        .expect("quarantine found for the target");
    assert!(found.path.join("HEAD").exists());
    assert_eq!(
        found.marker.as_ref().map(|m| m.head_repo.as_str()),
        Some("attacker/fork")
    );

    // A same-repo target (no quarantine) is None.
    let same_repo = caduceus::review::ReviewTarget {
        repository: caduceus::review::RepositoryId {
            owner: "owner".to_string(),
            repo: "repo".to_string(),
        },
        pull_request: 8,
        head_sha: f.fork_head.clone(),
        base_sha: f.base_sha.clone(),
        base_ref: "main".to_string(),
        merge_base: f.base_sha.clone(),
    };
    assert!(
        ForkQuarantine::find_for_target(&cfg.state_dir, &same_repo).is_none(),
        "no quarantine for a target that never created one"
    );
}

#[tokio::test]
async fn remove_deletes_clone_and_writes_forensic_marker() {
    let f = fork_remote_fixture("q-remove");
    let cfg = runner_cfg(&f.root);
    let runner = GitRunner::new(&cfg);

    let q = ForkQuarantine::create(
        &runner,
        &cfg.state_dir,
        "owner",
        "repo",
        7,
        &f.fork_head,
        &f.base_sha,
        &f.base_url,
        "attacker/fork",
    )
    .await
    .expect("create");
    assert!(q.path.exists());

    q.remove(&runner).await.expect("remove");

    assert!(!q.path.exists(), "quarantine directory removed");
    let removed_dir = fork_quarantine_root(&cfg.state_dir).join(REMOVED_DIRNAME);
    assert!(removed_dir.is_dir(), "removal-marker dir exists");
    let markers: Vec<_> = std::fs::read_dir(&removed_dir)
        .expect("read removed dir")
        .filter_map(|e| e.ok())
        .collect();
    assert_eq!(markers.len(), 1, "exactly one removal marker");
    let body = std::fs::read_to_string(markers[0].path()).expect("marker body");
    assert!(body.contains("attacker/fork"), "marker records head_repo");
    assert!(body.contains(&f.fork_head), "marker records head_sha");

    // Idempotent: removing an already-removed clone is a no-op.
    q.remove(&runner).await.expect("second remove is a no-op");
}

/// Age a quarantine clone past the sweep grace window by
/// rewriting its marker `created_at` into the past.
fn backdate_marker(quarantine_path: &Path) {
    let marker_path = quarantine_path.join(QUARANTINE_MARKER_FILENAME);
    let raw = std::fs::read_to_string(&marker_path).expect("marker readable");
    let mut marker: QuarantineMarker = serde_json::from_str(&raw).expect("marker parses");
    marker.created_at = Utc::now() - Duration::hours(2);
    std::fs::write(
        &marker_path,
        serde_json::to_vec_pretty(&marker).expect("marker serializes"),
    )
    .expect("marker rewritable");
}

#[tokio::test]
async fn sweep_removes_orphans_and_keeps_active() {
    let f = fork_remote_fixture("q-sweep");
    let cfg = runner_cfg(&f.root);
    let runner = GitRunner::new(&cfg);

    // Two quarantine clones: one whose queue key is active, one
    // orphaned.
    ForkQuarantine::create(
        &runner,
        &cfg.state_dir,
        "owner",
        "repo",
        7,
        &f.fork_head,
        &f.base_sha,
        &f.base_url,
        "attacker/fork",
    )
    .await
    .expect("create active");
    ForkQuarantine::create(
        &runner,
        &cfg.state_dir,
        "owner",
        "repo",
        99,
        &f.fork_head,
        &f.base_sha,
        &f.base_url,
        "attacker/orphan",
    )
    .await
    .expect("create orphan");

    // Age both clones past the sweep grace window so the sweep
    // decides on active-key membership alone.
    for pr in [7, 99] {
        backdate_marker(
            &fork_quarantine_root(&cfg.state_dir)
                .join("owner")
                .join("repo")
                .join(quarantine_leaf(pr, &f.fork_head)),
        );
    }

    let active_key = quarantine_queue_key("owner", "repo", &quarantine_leaf(7, &f.fork_head));
    let removed = ForkQuarantine::sweep(&cfg.state_dir, &runner, &[active_key])
        .await
        .expect("sweep");

    assert_eq!(removed, 1, "orphan removed, active kept");
    assert!(
        fork_quarantine_root(&cfg.state_dir)
            .join("owner")
            .join("repo")
            .join(quarantine_leaf(7, &f.fork_head))
            .exists(),
        "active clone kept"
    );
    assert!(
        !fork_quarantine_root(&cfg.state_dir)
            .join("owner")
            .join("repo")
            .join(quarantine_leaf(99, &f.fork_head))
            .exists(),
        "orphan clone removed"
    );

    // Empty active set removes everything.
    let removed_all = ForkQuarantine::sweep(&cfg.state_dir, &runner, &[])
        .await
        .expect("sweep all");
    assert_eq!(removed_all, 1, "the remaining clone swept");
}

#[tokio::test]
async fn sweep_on_absent_root_is_noop() {
    let root = tempdir("q-sweep-absent");
    let cfg = runner_cfg(&root);
    let runner = GitRunner::new(&cfg);
    let removed = ForkQuarantine::sweep(&cfg.state_dir, &runner, &[])
        .await
        .expect("sweep");
    assert_eq!(removed, 0, "no quarantine root yet");
}

// ---------------------------------------------------------------------------
// CAD-152 credential pins: quarantine clone/fetch resolve per-repo
// App credentials through the git-transport pipe (same fail-closed
// semantics as `BareMirror` fetch, #674); without an App block the
// seeded broker is unchanged. Wire shape mirrors the #674 git-pipe
// pins in tests/github/app_provider_test.rs: real git against a
// 401 git-http mock; recorded Basic headers prove carriage/denial.
// ---------------------------------------------------------------------------

const CRED_APP_ID: u64 = 1234567;
const BASE_INSTALLATION: u64 = 111;
const FORK_INSTALLATION: u64 = 222;
const BASE_TOKEN: &str = "ghs_base_installation_token";
const FORK_TOKEN: &str = "ghs_fork_installation_token";
const SEEDED_TOKEN: &str = "static-seeded-token-value";
const GHOST_SHA: &str = "1111111111111111111111111111111111111111";

async fn mock_installation_id(server: &MockServer, owner: &str, repo: &str, id: u64) {
    Mock::given(method("GET"))
        .and(path(format!("/repos/{owner}/{repo}/installation")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": id,
        })))
        .mount(server)
        .await;
}

async fn mock_exchange_ok(server: &MockServer, installation_id: u64, token: &str) {
    Mock::given(method("POST"))
        .and(path(format!(
            "/app/installations/{installation_id}/access_tokens"
        )))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
            "token": token,
            "expires_at": "2030-01-01T00:00:00Z",
        })))
        .mount(server)
        .await;
}

async fn mock_exchange_500(server: &MockServer, installation_id: u64) {
    Mock::given(method("POST"))
        .and(path(format!(
            "/app/installations/{installation_id}/access_tokens"
        )))
        .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
        .mount(server)
        .await;
}

async fn mock_git_401(server: &MockServer, info_refs_path: &str) {
    Mock::given(method("GET"))
        .and(path(info_refs_path))
        .respond_with(
            ResponseTemplate::new(401)
                .insert_header("WWW-Authenticate", "Basic realm=\"git\"")
                .set_body_string("authentication required"),
        )
        .mount(server)
        .await;
}

async fn recorded_basic_auth(server: &MockServer) -> Vec<String> {
    server
        .received_requests()
        .await
        .expect("recorded requests")
        .iter()
        .filter_map(|r| r.headers.get("authorization"))
        .map(|v| v.to_str().expect("authorization is text").to_string())
        .filter(|v| v.starts_with("Basic "))
        .collect()
}

fn basic_auth(username: &str, token: &str) -> String {
    format!("Basic {}", STANDARD.encode(format!("{username}:{token}")))
}

fn cred_runner_cfg(root: &Path, api_base: &str, seeded: bool, app: bool) -> Config {
    let mut cfg = runner_cfg(root);
    cfg.api_base = api_base.to_string();
    if seeded {
        cfg.github_token = Some(SEEDED_TOKEN.to_string());
    }
    if app {
        cfg.github_app = Some(GitHubAppConfig {
            app_id: CRED_APP_ID,
            private_key_path: None,
            private_key_env: Some("CADUCEUS_GITHUB_APP_PRIVATE_KEY".to_string()),
            installation_id: None,
        });
    }
    cfg
}

fn app_runner(cfg: &Config) -> GitRunner {
    temp_env::with_var(
        "CADUCEUS_GITHUB_APP_PRIVATE_KEY",
        Some(test_private_key_pem()),
        || GitRunner::new(cfg),
    )
}

#[tokio::test]
async fn clone_carries_base_installation_token_unpinned() {
    let server = MockServer::start().await;
    mock_installation_id(&server, "Barkway", "app", BASE_INSTALLATION).await;
    mock_exchange_ok(&server, BASE_INSTALLATION, BASE_TOKEN).await;
    mock_git_401(&server, "/repo.git/info/refs").await;

    let root = tempdir("q-cred-clone-app");
    let cfg = cred_runner_cfg(&root, &server.uri(), false, true);
    let runner = app_runner(&cfg);
    let err = ForkQuarantine::create(
        &runner,
        &cfg.state_dir,
        "Barkway",
        "app",
        7,
        GHOST_SHA,
        GHOST_SHA,
        &format!("{}/repo.git", server.uri()),
        "forkowner/fork-repo",
    )
    .await
    .expect_err("401 clone must fail against the mock");
    assert!(
        err.to_string().contains("fork-quarantine-clone"),
        "clone failure surfaces as the clone operation: {err}"
    );
    let auths = recorded_basic_auth(&server).await;
    assert!(
        auths.contains(&basic_auth("x-access-token", BASE_TOKEN)),
        "clone carried the resolved base installation token: {auths:?}"
    );
    let requests = server.received_requests().await.expect("recorded requests");
    assert_eq!(
        requests
            .iter()
            .filter(|r| r.url.path() == "/repos/Barkway/app/installation")
            .count(),
        1,
        "base installation resolved per-repo (unpinned)"
    );
}

#[tokio::test]
async fn fetch_carries_fork_installation_token_unpinned() {
    let f = fork_remote_fixture("q-cred-fetch");
    let server = MockServer::start().await;
    mock_installation_id(&server, "Barkway", "app", BASE_INSTALLATION).await;
    mock_exchange_ok(&server, BASE_INSTALLATION, BASE_TOKEN).await;
    mock_installation_id(&server, "forkowner", "fork-repo", FORK_INSTALLATION).await;
    mock_exchange_ok(&server, FORK_INSTALLATION, FORK_TOKEN).await;
    mock_git_401(&server, "/fork.git/info/refs").await;

    let cfg = cred_runner_cfg(&f.root, &server.uri(), false, true);
    let runner = app_runner(&cfg);
    let q = ForkQuarantine::create(
        &runner,
        &cfg.state_dir,
        "Barkway",
        "app",
        7,
        GHOST_SHA,
        &f.base_sha,
        &f.base_url,
        "forkowner/fork-repo",
    )
    .await
    .expect("local base clone succeeds");
    let err = q
        .fetch_fork_sha(
            &runner,
            &format!("{}/fork.git", server.uri()),
            GHOST_SHA,
            &RepositoryId {
                owner: "forkowner".to_string(),
                repo: "fork-repo".to_string(),
            },
        )
        .await
        .expect_err("401 fork fetch must fail");
    assert!(
        matches!(
            err,
            caduceus::error::CaduceusError::HeadShaUnavailable { .. }
        ),
        "expected HeadShaUnavailable, got: {err:?}"
    );
    let auths = recorded_basic_auth(&server).await;
    assert!(
        !auths.is_empty()
            && auths
                .iter()
                .all(|a| a == &basic_auth("x-access-token", FORK_TOKEN)),
        "fetch carried the FORK installation token (never the base one): {auths:?}"
    );
}

#[tokio::test]
async fn clone_denied_never_seeded_on_exchange_failure() {
    let server = MockServer::start().await;
    mock_installation_id(&server, "Barkway", "app", BASE_INSTALLATION).await;
    mock_exchange_500(&server, BASE_INSTALLATION).await;
    mock_git_401(&server, "/repo.git/info/refs").await;

    let root = tempdir("q-cred-clone-denied");
    let cfg = cred_runner_cfg(&root, &server.uri(), true, true);
    let runner = app_runner(&cfg);
    ForkQuarantine::create(
        &runner,
        &cfg.state_dir,
        "Barkway",
        "app",
        7,
        GHOST_SHA,
        GHOST_SHA,
        &format!("{}/repo.git", server.uri()),
        "forkowner/fork-repo",
    )
    .await
    .expect_err("401 clone must fail against the mock");
    let auths = recorded_basic_auth(&server).await;
    assert!(
        auths.is_empty(),
        "failed exchange under App auth sends NO credential (never the seeded token): {auths:?}"
    );
}

#[tokio::test]
async fn fetch_denied_never_seeded_on_exchange_failure() {
    let f = fork_remote_fixture("q-cred-fetch-denied");
    let server = MockServer::start().await;
    mock_installation_id(&server, "Barkway", "app", BASE_INSTALLATION).await;
    mock_exchange_ok(&server, BASE_INSTALLATION, BASE_TOKEN).await;
    mock_installation_id(&server, "forkowner", "fork-repo", FORK_INSTALLATION).await;
    mock_exchange_500(&server, FORK_INSTALLATION).await;
    mock_git_401(&server, "/fork.git/info/refs").await;

    let cfg = cred_runner_cfg(&f.root, &server.uri(), true, true);
    let runner = app_runner(&cfg);
    let q = ForkQuarantine::create(
        &runner,
        &cfg.state_dir,
        "Barkway",
        "app",
        7,
        GHOST_SHA,
        &f.base_sha,
        &f.base_url,
        "forkowner/fork-repo",
    )
    .await
    .expect("local base clone succeeds");
    q.fetch_fork_sha(
        &runner,
        &format!("{}/fork.git", server.uri()),
        GHOST_SHA,
        &RepositoryId {
            owner: "forkowner".to_string(),
            repo: "fork-repo".to_string(),
        },
    )
    .await
    .expect_err("denied fork fetch must fail");
    let auths = recorded_basic_auth(&server).await;
    assert!(
        auths.is_empty(),
        "failed fork exchange sends NO credential (never the seeded token): {auths:?}"
    );
}

#[tokio::test]
async fn no_app_clone_uses_seeded_token() {
    let server = MockServer::start().await;
    mock_git_401(&server, "/repo.git/info/refs").await;

    let root = tempdir("q-cred-clone-seeded");
    let cfg = cred_runner_cfg(&root, &server.uri(), true, false);
    let runner = GitRunner::new(&cfg);
    ForkQuarantine::create(
        &runner,
        &cfg.state_dir,
        "Barkway",
        "app",
        7,
        GHOST_SHA,
        GHOST_SHA,
        &format!("{}/repo.git", server.uri()),
        "forkowner/fork-repo",
    )
    .await
    .expect_err("401 clone must fail against the mock");
    let auths = recorded_basic_auth(&server).await;
    assert!(
        auths.contains(&basic_auth("token", SEEDED_TOKEN)),
        "without an App block the seeded broker is unchanged: {auths:?}"
    );
}

#[tokio::test]
async fn no_app_fetch_uses_seeded_token() {
    let f = fork_remote_fixture("q-cred-fetch-seeded");
    let server = MockServer::start().await;
    mock_git_401(&server, "/fork.git/info/refs").await;

    let cfg = cred_runner_cfg(&f.root, &server.uri(), true, false);
    let runner = GitRunner::new(&cfg);
    let q = ForkQuarantine::create(
        &runner,
        &cfg.state_dir,
        "Barkway",
        "app",
        7,
        GHOST_SHA,
        &f.base_sha,
        &f.base_url,
        "forkowner/fork-repo",
    )
    .await
    .expect("local base clone succeeds");
    q.fetch_fork_sha(
        &runner,
        &format!("{}/fork.git", server.uri()),
        GHOST_SHA,
        &RepositoryId {
            owner: "forkowner".to_string(),
            repo: "fork-repo".to_string(),
        },
    )
    .await
    .expect_err("401 fork fetch must fail");
    let auths = recorded_basic_auth(&server).await;
    assert!(
        auths.contains(&basic_auth("token", SEEDED_TOKEN)),
        "without an App block the seeded broker is unchanged: {auths:?}"
    );
}

#[tokio::test]
async fn broken_app_config_clone_denied_never_seeded() {
    let server = MockServer::start().await;
    mock_git_401(&server, "/repo.git/info/refs").await;

    let root = tempdir("q-cred-clone-broken");
    let cfg = cred_runner_cfg(&root, &server.uri(), true, true);
    // PEM env deliberately unset at construction: provider cannot
    // be built → deny outright (#674 broken-config contract).
    let runner = temp_env::with_var("CADUCEUS_GITHUB_APP_PRIVATE_KEY", None::<&str>, || {
        GitRunner::new(&cfg)
    });
    ForkQuarantine::create(
        &runner,
        &cfg.state_dir,
        "Barkway",
        "app",
        7,
        GHOST_SHA,
        GHOST_SHA,
        &format!("{}/repo.git", server.uri()),
        "forkowner/fork-repo",
    )
    .await
    .expect_err("401 clone must fail against the mock");
    let auths = recorded_basic_auth(&server).await;
    assert!(
        auths.is_empty(),
        "broken App config denies the credential, never falls back to seeded: {auths:?}"
    );
}

// ---------------------------------------------------------------------------
// Adopted-clone admission safety: base refresh + guarded cleanup
// ---------------------------------------------------------------------------

/// Add an orphan root commit (no parents) on `refs/heads/orphan`
/// to the bare repo at `path`; unrelated to every other history.
fn add_orphan_root(path: &Path) -> String {
    let run = |cmd: &mut Command| {
        let output = cmd.output().expect("spawn command");
        assert!(
            output.status.success(),
            "command failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let tree = {
        let output = Command::new("git")
            .current_dir(path)
            .args(["hash-object", "-w", "-t", "tree", "/dev/null"])
            .output()
            .expect("hash-object");
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };
    let commit = {
        let output = Command::new("git")
            .current_dir(path)
            .args(["commit-tree", &tree, "-m", "orphan root"])
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .expect("commit-tree");
        assert!(
            output.status.success(),
            "commit-tree failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };
    run(Command::new("git")
        .current_dir(path)
        .args(["update-ref", "refs/heads/orphan", &commit]));
    commit
}

#[tokio::test]
async fn adopted_quarantine_survives_failed_readmission_and_refreshes_base() {
    let f = fork_remote_fixture("q-adopted");
    let base_dir = f.root.join("base.git");
    let fork_dir = f.root.join("fork.git");
    let cfg = runner_cfg(&f.root);
    let runner = GitRunner::new(&cfg);
    let store = ReviewStore::open(&cfg.state_dir).expect("review store opens");
    let repo = RepositoryId {
        owner: "owner".to_string(),
        repo: "repo".to_string(),
    };
    let clone_head = |pr: u64, head: &str| {
        fork_quarantine_root(&cfg.state_dir)
            .join("owner")
            .join("repo")
            .join(quarantine_leaf(pr, head))
            .join("HEAD")
    };

    // PR7 admits fresh: clone created by this call, entry queued.
    let inserted = admit_fork_target_for_tests(
        &runner,
        &store,
        &repo,
        7,
        &f.fork_head,
        &f.base_sha,
        "main",
        "attacker/fork",
        &f.fork_url,
        &f.base_url,
    )
    .await
    .expect("fresh fork admission succeeds");
    assert!(inserted, "fresh admission inserts");
    assert!(clone_head(7, &f.fork_head).exists(), "clone materialised");

    // The review is claimed (InProgress): it runs from this clone.
    let claimed = store
        .acquire_next_review("run-adopted", 4242, Utc::now())
        .expect("claim succeeds")
        .expect("entry claimable");

    // PR8 leaves an adopted clone behind with no queue entry (the
    // crashed-admission shape), cloned at the pre-move base.
    ForkQuarantine::create(
        &runner,
        &cfg.state_dir,
        "owner",
        "repo",
        8,
        &f.fork_head,
        &f.base_sha,
        &f.base_url,
        "attacker/fork",
    )
    .await
    .expect("pre-create adopted clone");

    // The base branch moves; neither adopted clone carries the new
    // tip yet.
    let moved_base = add_commit(&base_dir, "main", &f.base_sha, "base moves");
    let orphan = add_orphan_root(&base_dir);

    // Adopted re-admission against an unrelated base fails, but the
    // clone serving the in-flight PR7 review must survive.
    let err = admit_fork_target_for_tests(
        &runner,
        &store,
        &repo,
        7,
        &f.fork_head,
        &orphan,
        "main",
        "attacker/fork",
        &f.fork_url,
        &f.base_url,
    )
    .await
    .expect_err("unrelated base must fail admission");
    assert!(
        clone_head(7, &f.fork_head).exists(),
        "adopted clone held by InProgress entry survives failure: {err:?}"
    );

    // Adopted re-admission against the moved base refreshes the
    // clone and merge-bases cleanly; the InProgress entry dedups.
    let again = admit_fork_target_for_tests(
        &runner,
        &store,
        &repo,
        7,
        &f.fork_head,
        &moved_base,
        "main",
        "attacker/fork",
        &f.fork_url,
        &f.base_url,
    )
    .await
    .expect("moved-base refresh succeeds");
    assert!(!again, "in-flight entry dedups the re-admission");
    assert!(clone_head(7, &f.fork_head).exists(), "clone still intact");
    drop(claimed);

    // The entry-less adopted clone refreshes its missing base tip
    // and admits with the true merge base.
    let inserted8 = admit_fork_target_for_tests(
        &runner,
        &store,
        &repo,
        8,
        &f.fork_head,
        &moved_base,
        "main",
        "attacker/fork",
        &f.fork_url,
        &f.base_url,
    )
    .await
    .expect("adopted admission after base move succeeds");
    assert!(inserted8, "adopted admission inserts");
    let snapshot = store.review_queue_snapshot().expect("snapshot");
    let entry8 = snapshot
        .entries
        .values()
        .find(|entry| entry.target.pull_request == 8)
        .expect("PR8 entry");
    assert_eq!(
        entry8.target.merge_base, f.base_sha,
        "merge base computed after refreshing the moved base"
    );

    // Control: a clone created by THIS call is removed when its
    // admission fails and no active entry holds the target.
    let head2 = add_commit(&fork_dir, "fork-branch-2", &f.base_sha, "second head");
    let _err9 = admit_fork_target_for_tests(
        &runner,
        &store,
        &repo,
        9,
        &head2,
        &orphan,
        "main",
        "attacker/fork",
        &f.fork_url,
        &f.base_url,
    )
    .await
    .expect_err("fresh admission against unrelated base fails");
    assert!(
        !clone_head(9, &head2).exists(),
        "freshly created clone is removed on failure"
    );
}

#[tokio::test]
async fn option_shaped_shas_are_rejected_before_git() {
    let f = fork_remote_fixture("q-sha-reject");
    let cfg = runner_cfg(&f.root);
    let runner = GitRunner::new(&cfg);
    let hostile = "--upload-pack=touch pwned";

    let create_err = ForkQuarantine::create(
        &runner,
        &cfg.state_dir,
        "owner",
        "repo",
        7,
        hostile,
        &f.base_sha,
        &f.base_url,
        "attacker/fork",
    )
    .await
    .expect_err("option-shaped head SHA must be refused");
    let create_msg = format!("{create_err:?}");
    assert!(
        create_msg.contains("rejected sha") || create_msg.contains("hex"),
        "create error names the SHA rejection: {create_msg}"
    );
    assert!(
        !fork_quarantine_root(&cfg.state_dir).exists(),
        "rejected create must not clone"
    );

    let q = ForkQuarantine::create(
        &runner,
        &cfg.state_dir,
        "owner",
        "repo",
        7,
        &f.fork_head,
        &f.base_sha,
        &f.base_url,
        "attacker/fork",
    )
    .await
    .expect("create");

    let fetch_err = q
        .fetch_fork_sha(
            &runner,
            &f.fork_url,
            hostile,
            &RepositoryId {
                owner: "attacker".to_string(),
                repo: "fork".to_string(),
            },
        )
        .await
        .expect_err("option-shaped fetch SHA must be refused");
    let fetch_msg = format!("{fetch_err:?}");
    assert!(
        fetch_msg.contains("rejected sha") || fetch_msg.contains("hex"),
        "fetch error names the SHA rejection: {fetch_msg}"
    );

    let merge_err = q
        .merge_base(&runner, hostile, &f.fork_head)
        .await
        .expect_err("option-shaped merge-base SHA must be refused");
    let merge_msg = format!("{merge_err:?}");
    assert!(
        merge_msg.contains("rejected sha") || merge_msg.contains("hex"),
        "merge-base error names the SHA rejection: {merge_msg}"
    );
}
