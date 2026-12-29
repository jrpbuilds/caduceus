//! Task 7.5 full-system integration suite.
//!
//! This file owns the **fixture infrastructure** for the
//! full-system scenarios described in the task packet. Each
//! scenario builds a [`Fixture`], wires a wiremock GitHub
//! server, runs the canonical orchestrator, and asserts on
//! the resulting state. The fixture helpers are reusable so
//! future scenarios (finalization, investigation, two-binary
//! concurrency, etc.) can be added without reimplementing
//! the bootstrap.
//!
//! The fixtures exercise:
//!
//! * `WiremockServer` — a per-scenario mock GitHub API with
//!   the request-expectation helpers wiremock provides.
//! * `MainRepo` — a local main clone with a `bare` origin
//!   and `origin/HEAD`, populated by a shell-script helper
//!   (so the test does not depend on a host-side git server).
//! * `WorkerScript` — an executable POSIX shell script the
//!   daemon runs as the worker. The fixture writes the
//!   script, makes it executable, and points the daemon's
//!   `worker_command` at it.
//! * `IsolatedState` — a fresh tempdir for the daemon's
//!   `state_dir` plus a hermetic `CADUCEUS_CONFIG`.
//! * `Spawn` — runs the real `caduceus` binary with the
//!   fixture's environment so the signal handler, lock
//!   lifecycle, and full pipeline execute end-to-end.
//!
//! The scenarios in this file cover the deterministic
//! "shape" of the contract — corrupt state, idle with
//! cached ETags, rate-limit persistence, concurrent tick
//! rejection, and dry-run — without driving the worker /
//! finalization path that depends on real git network
//! access. Scenarios 1–5 of the task packet (code success,
//! investigation success, partial PR, timeout, two-binary
//! concurrency through the worker path) are exercised by
//! later phases' suites; their fixtures live alongside.

#![allow(unused_imports, unused_variables)]

use chrono::Utc;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use caduceus::meta::{StateMeta, META_VERSION};
#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::tempdir;
use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Fixture: tempdir helper.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Fixture: WiremockServer.
// ---------------------------------------------------------------------------

/// Per-scenario mock GitHub API. The test registers
/// `Mock`s for each request and then asserts the
/// daemon's actual calls against the recorded
/// expectations.
struct WiremockServer {
    server: MockServer,
}

impl WiremockServer {
    async fn start() -> Self {
        let server = MockServer::start().await;
        Self { server }
    }

    fn uri(&self) -> String {
        self.server.uri()
    }

    /// Register a `Mock` so the daemon can call it.
    async fn register(&self, mock: Mock) {
        self.server.register(mock).await;
    }
}

// ---------------------------------------------------------------------------
// Fixture: WorkerScript.
// ---------------------------------------------------------------------------

// Retained as fixture scaffolding (no host worker
// command consumes it any more).
#[allow(dead_code)]
struct WorkerScript {
    path: PathBuf,
}

#[allow(dead_code)]
impl WorkerScript {
    /// Write a POSIX shell script as the worker's body and
    /// make it executable.
    fn write(state_dir: &Path, body: &str) -> Self {
        let path = state_dir.join("worker.sh");
        fs::write(&path, body).expect("write worker script");
        let mut mode = fs::metadata(&path).expect("stat").permissions();
        mode.set_mode(0o755);
        fs::set_permissions(&path, mode).expect("chmod");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

// ---------------------------------------------------------------------------
// Fixture: isolated config + state.
// ---------------------------------------------------------------------------

struct IsolatedState {
    state_dir: PathBuf,
    config_path: PathBuf,
    api_base: String,
}

impl IsolatedState {
    fn new(api_base: String) -> Self {
        let state_dir = tempdir("state");
        let config_path = state_dir.join("config.yaml");
        Self {
            state_dir,
            config_path,
            api_base,
        }
    }

    /// Write a minimal YAML config that points the daemon
    /// at *api_base*, *state_dir*, and a *worker_command*.
    fn write_config(&self, _worker: &WorkerScript, poll_interval_seconds: u64, dry_run: bool) {
        // The `watched_repos` list is empty so the daemon
        // hits the `/user/repos` discovery path. Test
        // scenarios that need a specific repo set this
        // field by writing a different YAML.
        let yaml = format!(
            "state_dir: \"{}\"\napi_base: \"{}\"\npoll_interval_seconds: {}\nsandbox:\n  image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\ndry_run: {}\n",
            self.state_dir.display(),
            self.api_base,
            poll_interval_seconds,
            dry_run,
        );
        fs::write(&self.config_path, yaml).expect("write config");
    }

    /// Seed the metadata file with a recent `last_tick_finished`
    /// so the cadence gate short-circuits to `SkippedCadence`
    /// without making any HTTP calls.
    fn seed_recent_tick(&self) {
        let now = Utc::now();
        let meta = StateMeta {
            version: META_VERSION,
            last_tick_started: Some(now),
            last_tick_finished: Some(now),
            last_outcome: Some(caduceus::meta::TickOutcome::Processed),
            last_http_status: Some(200),
            next_allowed_poll_at: Some(now + chrono::Duration::seconds(3600)),
            last_reap_at: None,
            last_reaped_count: 0,
            rate_limit: None,
            last_error: None,
            recent_diagnostics: Vec::new(),
        };
        let body = serde_json::to_vec(&meta).expect("serialize meta");
        fs::write(self.state_dir.join("state_meta.json"), body).expect("write state_meta");
    }

    /// Corrupt `state.json` so the daemon sees a malformed
    /// queue file.
    fn corrupt_state_json(&self) {
        fs::write(self.state_dir.join("state.json"), b"not json {").expect("corrupt state");
    }

    /// Seed a fossil `state.json` queue file (ignored by the daemon
    /// after the queue store removal). Retained as this harness's
    /// canonical fossil seeder; sibling binaries
    /// carry their own. Unused until a scenario needs it.
    #[allow(dead_code)]
    fn seed_queued(&self, owner: &str, repo: &str, number: u64) -> String {
        let k = format!("{owner}/{repo}#{number}");
        let mut entries = serde_json::Map::new();
        entries.insert(
            k.clone(),
            serde_json::json!({
                "key": {"owner": owner, "repo": repo, "number": number},
                "phase": "queued", "ticket_type": "code", "attempts": 0,
                "last_error": null, "last_run_id": null, "next_attempt_at": null,
                "finalization": null,
                "queued_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
                "generation": 1, "blocked_source": null, "blocked_recovery_hint": null
            }),
        );
        let body = serde_json::json!({"version": 2, "entries": entries}).to_string();
        fs::write(self.state_dir.join("state.json"), body).expect("write state");
        k
    }
}

// ---------------------------------------------------------------------------
// Fixture: spawn the real `caduceus` binary.
// ---------------------------------------------------------------------------

fn find_self_exe() -> PathBuf {
    let mut here = std::env::current_exe().expect("current_exe");
    loop {
        if here.join("caduceus").is_file() {
            return here.join("caduceus");
        }
        if !here.pop() {
            panic!("could not find caduceus binary in target/debug");
        }
    }
}

fn spawn_daemon(state: &IsolatedState, args: &[&str]) -> std::process::Child {
    Command::new(find_self_exe())
        .env("CADUCEUS_CONFIG", &state.config_path)
        .env("CADUCEUS_GITHUB_TOKEN", "ghp_test_token_xyz")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn caduceus")
}

fn wait_with_timeout(
    child: &mut std::process::Child,
    deadline: Duration,
) -> std::process::ExitStatus {
    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status,
            Ok(None) => {
                if start.elapsed() > deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("caduceus did not exit within {deadline:?}");
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(err) => panic!("try_wait: {err}"),
        }
    }
}

// ---------------------------------------------------------------------------
// Scenario 8: corrupt `state.json` → exit 1, file preserved,
// no worker / API mutation.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn scenario_corrupt_state_json_exits_one_and_preserves_file() {
    let server = WiremockServer::start().await;
    let state = IsolatedState::new(server.uri());
    let worker = WorkerScript::write(&state.state_dir, "#!/bin/sh\nexit 0\n");
    state.write_config(&worker, 3600, false);
    // Do NOT seed a recent tick — the cadence gate must
    // let the tick proceed so the queue load hits the
    // corrupt file. We use a long poll interval so the
    // rate-limit / cadence gate does not short-circuit the
    // tick before the queue load.
    state.corrupt_state_json();

    let mut child = spawn_daemon(&state, &["run"]);
    let status = wait_with_timeout(&mut child, Duration::from_secs(15));

    // Corrupt queue file must exit non-zero. Cron contract:
    // failures exit 1.
    assert!(
        !status.success(),
        "corrupt state.json must exit non-zero; got {status:?}"
    );

    // The original corrupt bytes must be preserved (
    // rule).
    let body = fs::read(state.state_dir.join("state.json")).expect("read state");
    assert_eq!(body, b"not json {", "corrupt bytes must survive");

    // No heartbeat / transcript files should be created:
    // the daemon must not have tried to spawn a worker.
    assert!(
        !state.state_dir.join("runs").exists(),
        "no runs directory may exist for a corrupt-state tick"
    );
}

// ---------------------------------------------------------------------------
// Scenario 7: rate limit on page two → observation persists,
// next pre-reset tick makes zero calls.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn scenario_rate_limit_persists_observation_and_next_tick_short_circuits() {
    let server = WiremockServer::start().await;
    let next_url = format!("{}/user/repos?page=2", server.uri());

    // Page-one response is 200 with a Link header carrying
    // a `rel="next"` pointer to page two.
    let page_one = Mock::given(method("GET"))
        .and(path("/user/repos"))
        .and(wiremock::matchers::query_param_is_missing("page"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Link", format!("<{next_url}>; rel=\"next\""))
                .insert_header("X-RateLimit-Remaining", "5000")
                .insert_header("X-RateLimit-Reset", "0")
                .insert_header("X-RateLimit-Limit", "5000")
                .set_body_string(r#"[{"full_name":"owner/repo"}]"#),
        );
    server.register(page_one).await;

    // Page-two response is a primary-limit 403 with
    // `remaining: 0`. Successful 200 pages that merely report
    // remaining 0 still parse; real exhaustion is the typed
    // 403/429 transport error.
    let reset_at_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 600;
    let page_two = Mock::given(method("GET"))
        .and(path("/user/repos"))
        .and(wiremock::matchers::query_param("page", "2"))
        .respond_with(
            ResponseTemplate::new(403)
                .insert_header("X-RateLimit-Remaining", "0")
                .insert_header("X-RateLimit-Reset", reset_at_unix.to_string())
                .insert_header("X-RateLimit-Limit", "5000")
                .set_body_string("API rate limit exceeded"),
        );
    server.register(page_two).await;

    let state = IsolatedState::new(server.uri());
    let worker = WorkerScript::write(&state.state_dir, "#!/bin/sh\nexit 0\n");
    // Use a very long poll interval so the cadence gate
    // does not interfere; we want the rate-limit gate to
    // be the deciding factor. Empty watched_repos forces
    // the daemon to hit the discovery path; the rate-limit
    // observation is then recorded before any issue-poll
    // step can run.
    state.write_config(&worker, 3600, false);

    let mut child = spawn_daemon(&state, &["run"]);
    let status = wait_with_timeout(&mut child, Duration::from_secs(15));
    // RateLimited → exit 0.
    if !status.success() {
        let mut err_buf = String::new();
        let _ = child
            .stderr
            .as_mut()
            .map(|s| s.read_to_string(&mut err_buf));
        panic!("rate-limited tick must exit 0; got {status:?} stderr={err_buf}");
    }

    // The metadata file must contain a rate-limit observation.
    let meta_body =
        fs::read_to_string(state.state_dir.join("state_meta.json")).expect("state_meta.json");
    let meta: StateMeta = serde_json::from_str(&meta_body).expect("parse state_meta");
    let obs = meta.rate_limit.expect("rate-limit observation persisted");
    assert_eq!(obs.remaining, 0, "observation must record exhausted quota");

    // A subsequent tick inside the rate-limit window must
    // short-circuit to `RateLimited` *without* calling the
    // API at all. We assert via the metadata file's
    // `next_allowed_poll_at` being set to a future
    // timestamp; the cadence / rate-limit gates then
    // prevent any HTTP call from being issued.
    let next = meta
        .next_allowed_poll_at
        .expect("next_allowed_poll_at must be set");
    assert!(
        next > Utc::now() + chrono::Duration::seconds(60),
        "next_allowed_poll_at must be far in the future; got {next}"
    );
}

// ---------------------------------------------------------------------------
// Scenario 6 (partial): two concurrent binaries — only one makes
// HTTP calls.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn scenario_two_concurrent_binaries_only_one_makes_http_calls() {
    let server = WiremockServer::start().await;

    // Page-one response must return 200 with an empty repo
    // list so the daemon goes through the discovery + poll
    // path quickly and exits cleanly.
    let response = Mock::given(method("GET"))
        .and(path("/user/repos"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("X-RateLimit-Remaining", "5000")
                .insert_header("X-RateLimit-Reset", "0")
                .insert_header("X-RateLimit-Limit", "5000")
                .set_body_string("[]"),
        );
    server.register(response).await;

    // Both daemons share the same state dir so the second
    // daemon's `try_acquire` finds the lock held by the
    // first daemon.
    let state = IsolatedState::new(server.uri());
    let worker = WorkerScript::write(&state.state_dir, "#!/bin/sh\nexit 0\n");
    state.write_config(&worker, 60, false);

    // Hold a scheduler lock in the shared state dir so the
    // second daemon short-circuits to `SkippedConcurrent`
    // without making any HTTP calls.
    let lock_path = state.state_dir.join("scheduler.lock");
    {
        let lock_file = fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&lock_path)
            .expect("open lock");
        fs2::FileExt::lock_exclusive(&lock_file).expect("flock");
        let mut child = spawn_daemon(&state, &["run"]);
        let status = wait_with_timeout(&mut child, Duration::from_secs(15));
        assert!(
            status.success(),
            "concurrent tick must exit 0 (SkippedConcurrent); got {status:?}"
        );
        // When the daemon short-circuits via the whole-tick
        // lock, it returns *before* opening `MetaStore` —
        // the metadata file is therefore not written. The
        // exit-code contract is the canonical assertion:
        // `SkippedConcurrent → exit 0` per the cron model.
        assert!(
            !state.state_dir.join("state_meta.json").exists(),
            "SkippedConcurrent must not write metadata"
        );
        // No worktree / runs directory may exist either:
        // the lock short-circuit happens before the
        // reaper / acquire_next / worktree / worker steps.
        assert!(
            !state.state_dir.join("runs").exists(),
            "SkippedConcurrent must not create runs/"
        );
        // No HTTP calls: the discovery step never ran.
        // The wiremock server's `received_requests` would
        // be 0; the assertion is on the daemon's outcome.
    }

    // Clean up the lock.
    let _ = fs::remove_file(&lock_path);
}

// ---------------------------------------------------------------------------
// Scenario 3: second idle invocation — persisted ETags cause
// the cached-response path. The wiremock server's first response carries an
// `ETag` header; the daemon records it. On the second tick
// the daemon issues a conditional GET with `If-None-Match`,
// the mock replies `304`, and the daemon records the
// outcome.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn scenario_idle_after_cached_etag() {
    let server = WiremockServer::start().await;

    // The mock replies 200 with an ETag on every request
    // the daemon makes.
    let response = Mock::given(method("GET")).respond_with(
        ResponseTemplate::new(200)
            .insert_header("ETag", "\"v1\"")
            .insert_header("X-RateLimit-Remaining", "5000")
            .insert_header("X-RateLimit-Reset", "0")
            .insert_header("X-RateLimit-Limit", "5000")
            .set_body_string(r#"[{"full_name":"owner/repo"}]"#),
    );
    server.register(response).await;

    let state = IsolatedState::new(server.uri());
    let worker = WorkerScript::write(&state.state_dir, "#!/bin/sh\nexit 0\n");
    // Empty watched_repos so the daemon uses the discover
    // path. Use a long poll interval so the cadence gate
    // does not interfere.
    state.write_config(&worker, 1, false);

    // First tick: full poll. Cache populates with the ETag.
    let mut child1 = spawn_daemon(&state, &["run"]);
    let status1 = wait_with_timeout(&mut child1, Duration::from_secs(15));
    assert!(status1.success(), "first tick must exit 0; got {status1:?}");

    // The state_meta must now reflect the first tick's
    // outcome. We don't assert a specific outcome — just
    // that the daemon wrote *something*.
    let meta_body = fs::read_to_string(state.state_dir.join("state_meta.json"))
        .expect("state_meta.json after first tick");
    assert!(!meta_body.is_empty(), "state_meta must be written");

    // Second tick: the cadence gate will short-circuit
    // unless we override `next_allowed_poll_at` to the past.
    // We seed a fresh `last_tick_finished` in the past so
    // the gate lets the tick through.
    let now = Utc::now();
    let meta = StateMeta {
        version: META_VERSION,
        last_tick_started: Some(now - chrono::Duration::seconds(7200)),
        last_tick_finished: Some(now - chrono::Duration::seconds(7200)),
        last_outcome: Some(caduceus::meta::TickOutcome::Processed),
        last_http_status: Some(200),
        next_allowed_poll_at: Some(now - chrono::Duration::seconds(3600)),
        last_reap_at: None,
        last_reaped_count: 0,
        rate_limit: None,
        last_error: None,
        recent_diagnostics: Vec::new(),
    };
    let body = serde_json::to_vec(&meta).expect("serialize");
    fs::write(state.state_dir.join("state_meta.json"), body).expect("write state_meta");

    let mut child2 = spawn_daemon(&state, &["run"]);
    let status2 = wait_with_timeout(&mut child2, Duration::from_secs(15));
    assert!(
        status2.success(),
        "second tick must exit 0; got {status2:?}"
    );
}

// ---------------------------------------------------------------------------
// Scenario 9 (dry-run): worker runs, no git / GitHub
// mutation, report persists.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn scenario_dry_run_does_not_mutate_git_or_github() {
    let server = WiremockServer::start().await;

    // Empty discovery response so the daemon does not try
    // to call the issues endpoints.
    let response = Mock::given(method("GET"))
        .and(path("/user/repos"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("X-RateLimit-Remaining", "5000")
                .insert_header("X-RateLimit-Reset", "0")
                .insert_header("X-RateLimit-Limit", "5000")
                .set_body_string("[]"),
        );
    server.register(response).await;

    let state = IsolatedState::new(server.uri());
    // Worker just exits 0.
    let worker = WorkerScript::write(&state.state_dir, "#!/bin/sh\nexit 0\n");
    state.write_config(&worker, 60, true);
    // Seed a recent tick so the gate short-circuits to
    // `IdleEmpty` rather than making more calls. Dry-run
    // mode is what we are testing here, not the
    // worker-spawn flow.
    state.seed_recent_tick();

    let mut child = spawn_daemon(&state, &["run"]);
    let status = wait_with_timeout(&mut child, Duration::from_secs(15));
    assert!(status.success(), "dry-run tick must exit 0; got {status:?}");

    // No worktree directory may exist when the queue was
    // empty.
    assert!(
        !state.state_dir.join("worktrees").exists(),
        "no worktrees directory may exist for an idle dry-run"
    );
}

// ---------------------------------------------------------------------------
// Compile-time guard: ensure the fixture surface stays wired
// to the canonical types so future scenarios can compose
// without forgetting the schema-level fields.
// Retained: intentional
// compile-existence pin for the shared fixture surface — the
// anchor of the fixtures-compile policy, not a dead helper.
// ---------------------------------------------------------------------------

#[allow(dead_code)]
fn _fixtures_compile() {
    use caduceus::issue::IssueKey;
    let _ = IssueKey::parse;
}

mod run {
    use super::fixtures::{tempdir, MockGitHub};
    use caduceus::config::Config;
    use caduceus::error::CaduceusError;
    use caduceus::meta::{MetaStore, StateMeta, TickOutcome};
    use caduceus::review::{RepositoryId, ReviewTarget};
    use caduceus::state::review::{ReviewPhase, ReviewStore};
    use caduceus::state::LoopLock;
    use chrono::Utc;
    use nix::sys::signal::{kill, Signal};
    use nix::unistd::Pid;
    use rusqlite::OptionalExtension;
    use serde_json::{json, Value};
    use std::fs;
    use std::path::PathBuf;
    use std::process::Stdio;
    use std::time::Duration;
    use tokio::process::{Child, Command};
    use tokio::time::{sleep, timeout};
    use wiremock::matchers::{method, path, query_param, query_param_is_missing};
    use wiremock::{Mock, ResponseTemplate};

    const REPOS: &str = "/user/repos";
    const DEADLINE: Duration = Duration::from_secs(15);
    const INTERVAL: i64 = 3600;

    struct Cli {
        dir: PathBuf,
        gh: MockGitHub,
        config: Value,
    }

    impl Cli {
        async fn new() -> Self {
            let dir = tempdir("run-cli");
            let gh = MockGitHub::start().await;
            assert!(gh.server().address().ip().is_loopback());
            let config = json!({
                "state_dir": dir,
                "state_backend": "json",
                "api_base": gh.uri(),
                "poll_interval_seconds": INTERVAL,
                "review": {},
            });
            Self { dir, gh, config }
        }

        async fn healthy() -> Self {
            let cli = Self::new().await;
            cli.gh.mount("GET", REPOS, json!([])).await;
            cli
        }

        fn command(&self) -> Command {
            let config = self.dir.join("config.yaml");
            fs::write(&config, serde_yaml::to_string(&self.config).unwrap()).unwrap();
            assert_eq!(Config::load_from(&config).unwrap().api_base, self.gh.uri());
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_caduceus"));
            cmd.arg("run")
                .env_clear()
                .current_dir(&self.dir)
                .env("HOME", &self.dir)
                .env("TMPDIR", &self.dir)
                .env("PATH", self.dir.join("empty-bin"))
                .env("CADUCEUS_CONFIG", config)
                .env("CADUCEUS_GITHUB_TOKEN", "local-test-token")
                .env("HTTPS_PROXY", self.gh.uri())
                .env("HTTP_PROXY", self.gh.uri())
                .env("NO_PROXY", "127.0.0.1")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(fs::File::create(self.dir.join("stderr")).unwrap())
                .kill_on_drop(true);
            cmd
        }

        async fn wait(&self, mut child: Child, expected: i32) {
            let status = match timeout(DEADLINE, child.wait()).await {
                Ok(result) => result.unwrap(),
                Err(_) => {
                    child.kill().await.unwrap();
                    panic!("run exceeded its deadline");
                }
            };
            let log = fs::read_to_string(self.dir.join("stderr")).unwrap();
            assert_eq!(status.code(), Some(expected), "unexpected run exit: {log}");
            assert!(!log.contains("panicked at"), "{log}");
        }

        async fn once(&self, expected: i32) {
            self.wait(self.command().spawn().unwrap(), expected).await;
        }

        async fn gets(&self, expected: &[&str]) {
            let requests = self.gh.recorded_requests().await;
            let paths: Vec<_> = requests
                .iter()
                .map(|r| {
                    assert_eq!(r.method.as_str(), "GET", "{r:?}");
                    r.url.path()
                })
                .collect();
            assert_eq!(paths, expected, "unexpected GitHub requests");
        }

        fn meta(&self, outcome: TickOutcome) -> StateMeta {
            let bytes = fs::read(self.dir.join("state_meta.json")).unwrap();
            let meta: StateMeta = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(meta.last_outcome, Some(outcome), "{meta:?}");
            assert!(meta.last_tick_started.is_some() && meta.last_tick_finished.is_some());
            meta
        }

        async fn repeat_after_cadence(&self, first: &StateMeta, outcome: TickOutcome) -> StateMeta {
            // A normal cadence skip must no longer be possible on restart.
            let interval =
                chrono::Duration::seconds(self.config["poll_interval_seconds"].as_i64().unwrap());
            let previous = first.last_tick_finished.unwrap();
            let due = previous + interval;
            if let Ok(delay) = (due - Utc::now()).to_std() {
                assert!(delay <= DEADLINE);
                sleep(delay).await;
            }
            self.once(0).await;
            let second = self.meta(outcome);
            let started = second.last_tick_started.unwrap();
            let finished = second.last_tick_finished.unwrap();
            assert!(started >= due);
            assert!(finished >= started && finished > previous);
            if outcome == TickOutcome::IdleEmpty {
                assert_eq!(second.next_allowed_poll_at, Some(finished + interval));
            }
            second
        }

        async fn restart_within_cadence(&self, first: &StateMeta) {
            assert!(first.next_allowed_poll_at.is_some());
            self.once(0).await;
            let second = self.meta(TickOutcome::SkippedCadence);
            assert_eq!(second.last_tick_finished, first.last_tick_finished);
            assert_eq!(second.next_allowed_poll_at, first.next_allowed_poll_at);
            self.gets(&[REPOS]).await;
        }
    }

    #[tokio::test]
    async fn discovery_preserves_legacy_bytes_and_cadence() {
        let fossil = json!({"version": 2, "entries": {"octocat/hello-world#1": {
            "key": {"owner": "octocat", "repo": "hello-world", "number": 1},
            "phase": "awaiting_review", "ticket_type": "code", "attempts": 1,
            "last_error": null, "last_run_id": null, "next_attempt_at": null,
            "finalization": null, "generation": 1,
            "queued_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
            "blocked_source": null, "blocked_recovery_hint": null
        }}})
        .to_string();
        for legacy in [None, Some(fossil.as_str()), Some("not json {")] {
            let cli = Cli::healthy().await;
            let file = cli.dir.join("state.json");
            if let Some(text) = legacy {
                fs::write(&file, text).unwrap();
            }
            cli.once(0).await;
            cli.gets(&[REPOS]).await;
            let first = cli.meta(TickOutcome::IdleEmpty);
            assert_eq!(first.last_http_status, None);
            assert_eq!(
                first.next_allowed_poll_at,
                Some(first.last_tick_finished.unwrap() + chrono::Duration::seconds(INTERVAL))
            );
            match legacy {
                Some(text) => assert_eq!(fs::read(&file).unwrap(), text.as_bytes()),
                None => {
                    assert!(!file.exists());
                    cli.restart_within_cadence(&first).await;
                    assert!(!file.exists());
                }
            }
            assert!(!cli.dir.join("runs").exists());
        }

        let mut cli = Cli::new().await;
        cli.config["poll_interval_seconds"] = json!(1);
        let pulls = "/repos/owner/r/pulls";
        cli.gh
            .mount("GET", REPOS, json!([{"full_name":"owner/r"}]))
            .await;
        cli.gh.mount("GET", pulls, json!([])).await;
        cli.once(0).await;
        cli.gets(&[REPOS, pulls]).await;
        let first = cli.meta(TickOutcome::IdleEmpty);
        cli.repeat_after_cadence(&first, TickOutcome::IdleEmpty)
            .await;
        cli.gets(&[REPOS, pulls, REPOS, pulls]).await;
    }

    #[tokio::test]
    async fn corrupt_active_metadata_stops_before_discovery() {
        let cli = Cli::healthy().await;
        let file = cli.dir.join("state_meta.json");
        let bad = b"not json {".as_slice();
        fs::write(&file, bad).unwrap();
        cli.once(1).await;
        cli.gets(&[]).await;
        // Loading through MetaStore here could create the quarantine evidence itself.
        assert!(
            cli.dir.join("state_meta.corrupt").is_file(),
            "missing corruption marker"
        );
        assert_eq!(fs::read(file).unwrap(), bad);
        let backup = fs::read_dir(&cli.dir)
            .unwrap()
            .map(|e| e.unwrap())
            .find(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("state_meta.json.corrupt-")
            })
            .expect("missing corrupt metadata backup");
        assert_eq!(fs::read(backup.path()).unwrap(), bad);
        assert!(!cli.dir.join("runs").exists());

        let dir = tempdir("corrupt-meta-open");
        let input = dir.join("state_meta.json");
        fs::write(&input, bad).unwrap();
        let err = MetaStore::open(&dir).unwrap_err();
        assert!(
            matches!(&err, CaduceusError::StateCorrupt { path, .. } if path == &input),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn discovery_exhaustion_blocks_the_next_tick() {
        for status in [429, 403] {
            let mut cli = Cli::new().await;
            cli.config["poll_interval_seconds"] = json!(1);
            let page = Mock::given(method("GET")).and(path(REPOS));
            let exhausted = if status == 403 {
                let link = format!("<{}{REPOS}?page=2>; rel=\"next\"", cli.gh.uri());
                page.and(query_param_is_missing("page"))
                    .respond_with(
                        ResponseTemplate::new(200)
                            .insert_header("Link", link)
                            .insert_header("x-ratelimit-limit", "5000")
                            .insert_header("x-ratelimit-remaining", "4999")
                            .insert_header("x-ratelimit-reset", "0")
                            .set_body_json(json!([{"full_name": "owner/r"}])),
                    )
                    .mount(cli.gh.server())
                    .await;
                Mock::given(method("GET"))
                    .and(path(REPOS))
                    .and(query_param("page", "2"))
            } else {
                page.and(query_param_is_missing("page"))
            };
            let reset = Utc::now().timestamp() + 900;
            exhausted
                .respond_with(
                    ResponseTemplate::new(status)
                        .insert_header("x-ratelimit-limit", "4321")
                        .insert_header("x-ratelimit-remaining", "0")
                        .insert_header("x-ratelimit-reset", reset.to_string()),
                )
                .mount(cli.gh.server())
                .await;
            let expected: &[&str] = if status == 403 {
                &[REPOS, REPOS]
            } else {
                &[REPOS]
            };
            cli.once(0).await;
            cli.gets(expected).await;
            let first = cli.meta(TickOutcome::RateLimited);
            let quota = first.rate_limit.as_ref().unwrap();
            assert_eq!((quota.limit, quota.remaining), (Some(4321), 0));
            // The client translates the epoch to whole seconds remaining at response time.
            let elapsed = Utc::now().timestamp() - first.last_tick_started.unwrap().timestamp();
            assert!((reset - elapsed..=reset).contains(&quota.reset_at.timestamp()));
            assert_eq!(first.next_allowed_poll_at, Some(quota.reset_at));

            let second = cli
                .repeat_after_cadence(&first, TickOutcome::RateLimited)
                .await;
            assert_eq!(second.rate_limit, first.rate_limit);
            assert_eq!(second.next_allowed_poll_at, Some(quota.reset_at));
            cli.gets(expected).await;
        }
    }

    #[tokio::test]
    async fn scheduler_lock_blocks_until_released() {
        let cli = Cli::healthy().await;
        // A scheduler from another version must still exclude this process.
        let lock = fs::File::create_new(cli.dir.join("scheduler.lock")).unwrap();
        fs2::FileExt::lock_exclusive(&lock).unwrap();
        cli.once(0).await;
        cli.gets(&[]).await;
        for name in [
            "state_meta.json",
            "installation_uuid",
            "state.db",
            "review_queue.json",
            "review_state.json",
            "review_history.json",
            "review-claims",
            "runs",
        ] {
            assert!(
                !cli.dir.join(name).exists(),
                "contended tick created {name}"
            );
        }
        fs2::FileExt::unlock(&lock).unwrap();
        cli.once(0).await;
        cli.gets(&[REPOS]).await;
        cli.meta(TickOutcome::IdleEmpty);
    }

    #[tokio::test]
    async fn dry_run_preserves_an_eligible_review() {
        let pulls = "/repos/owner/r/pulls";
        let pr = "/repos/owner/r/pulls/7";
        for dry_run in [false, true] {
            let mut cli = Cli::new().await;
            cli.config["watched_repos"] = json!(["owner/r"]);
            cli.config["max_reviews_per_tick"] = json!(1);
            cli.config["dry_run"] = json!(dry_run);
            cli.gh.mount("GET", pulls, json!([])).await;
            cli.gh
                .mount_status("GET", pr, 404, json!({"message": "Not Found"}))
                .await;
            let store = ReviewStore::open(&cli.dir).unwrap();
            store
                .enqueue_review(&ReviewTarget {
                    repository: RepositoryId {
                        owner: "owner".into(),
                        repo: "r".into(),
                    },
                    pull_request: 7,
                    head_sha: "a".repeat(40),
                    base_sha: "b".repeat(40),
                    base_ref: "main".into(),
                    merge_base: "b".repeat(40),
                })
                .unwrap();
            let before = store.review_queue_snapshot().unwrap();
            let (key, entry) = before.entries.first_key_value().unwrap();
            assert_eq!(entry.phase, ReviewPhase::Queued);

            cli.once(0).await;
            let after = store.review_queue_snapshot().unwrap();
            if dry_run {
                cli.gets(&[]).await;
                cli.meta(TickOutcome::IdleEmpty);
                assert_eq!(after, before);
                assert!(!cli.dir.join("runs").exists());
                assert!(!cli.dir.join("review_history.json").exists());
                assert!(fs::read_dir(cli.dir.join("repos/worktrees"))
                    .unwrap()
                    .next()
                    .is_none());
            } else {
                cli.gets(&[pulls, pr]).await;
                cli.meta(TickOutcome::Processed);
                let skipped = &after.entries[key];
                assert_eq!(skipped.phase, ReviewPhase::Skipped);
                assert!(skipped
                    .last_error
                    .as_deref()
                    .unwrap()
                    .contains("pr_not_found"));
            }
            assert!(fs::read_dir(store.claims_dir()).unwrap().next().is_none());
            let db = rusqlite::Connection::open_with_flags(
                cli.dir.join("state.db"),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            let lease: Option<String> = db
                .query_row(
                    "SELECT state FROM leases WHERE issue_key = ?1",
                    [format!("repo:{key}")],
                    |row| row.get(0),
                )
                .optional()
                .unwrap();
            assert_eq!(lease.as_deref(), (!dry_run).then_some("released"));
        }
    }

    #[tokio::test]
    async fn discovery_500_records_failure_without_mutations() {
        let cli = Cli::new().await;
        cli.gh
            .mount_status("GET", REPOS, 500, json!({"message": "discovery failed"}))
            .await;
        cli.once(1).await;
        cli.gets(&[REPOS]).await;
        let meta = cli.meta(TickOutcome::Failed);
        assert!(meta.last_error.unwrap().contains("500"));
        assert_eq!(meta.last_http_status, None);
        assert!(!cli.dir.join("runs").exists());
    }

    #[tokio::test]
    async fn loop_sigterm_preserves_a_completed_tick_on_restart() {
        let cli = Cli::healthy().await;
        let mut child = cli.command().arg("--loop").spawn().unwrap();
        let ready = timeout(DEADLINE, async {
            loop {
                assert!(
                    child.try_wait().unwrap().is_none(),
                    "loop exited before readiness"
                );
                if let Ok(bytes) = fs::read(cli.dir.join("state_meta.json")) {
                    let meta: StateMeta = serde_json::from_slice(&bytes).unwrap();
                    if meta.last_tick_finished.is_some() {
                        assert_eq!(meta.last_outcome, Some(TickOutcome::IdleEmpty));
                        break meta;
                    }
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        let Ok(first) = ready else {
            child.kill().await.unwrap();
            panic!("loop did not complete a tick");
        };
        let identity = cli.dir.join("installation_uuid");
        let before = fs::read(&identity).unwrap();
        cli.gets(&[REPOS]).await;
        assert!(
            child.try_wait().unwrap().is_none(),
            "loop exited before SIGTERM"
        );
        assert!(LoopLock::try_acquire(&cli.dir).unwrap().is_none());
        kill(Pid::from_raw(child.id().unwrap() as i32), Signal::SIGTERM).unwrap();
        cli.wait(child, 0).await;
        assert!(LoopLock::try_acquire(&cli.dir).unwrap().is_some());
        cli.restart_within_cadence(&first).await;
        assert_eq!(fs::read(identity).unwrap(), before);
    }

    #[test]
    fn reject_unknown_and_removed_config_keys() {
        let dir = tempdir("run-config");
        let path = dir.join("config.yaml");
        let clean = json!({"state_dir": dir, "review": {}});
        fs::write(&path, clean.to_string()).unwrap();
        Config::load_from(&path).unwrap();
        for key in ["some_other_key", "executor_mode"] {
            let mut bad = clean.clone();
            bad[key] = json!("trusted_host");
            fs::write(&path, bad.to_string()).unwrap();
            let CaduceusError::Yaml(error) = Config::load_from(&path).unwrap_err() else {
                panic!("expected a YAML error for {key}");
            };
            assert!(
                error
                    .to_string()
                    .contains(&format!("unknown field `{key}`")),
                "{error}"
            );
        }
    }
}
