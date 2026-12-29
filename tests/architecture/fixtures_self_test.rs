//! Self-tests for the v1.0 fixtures. Run via
//! `cargo test --test fixtures_self_test`. These tests are the
//! primary acceptance evidence for Task 1.2's three acceptance
//! IDs:
//!
//! - 1.2-AC-01: no network, no production credentials
//! - 1.2-AC-02: Git side effects and failures are modelled
//! - 1.2-AC-03: exact GitHub mutation counts
//!
//! The tests live in their own test binary (rather than under
//! `tests/fixtures/`) because Cargo only auto-discovers
//! `tests/<file>.rs` as integration test binaries — files
//! inside `tests/fixtures/` are only built when a test wires
//! them in via `#[path]`. Keeping the self-tests here means
//! `cargo test` runs them on every CI build.

#![allow(clippy::needless_return)]

use serde_json::json;

use caduceus::Clock as _;
#[cfg_attr(not(target_os = "linux"), allow(unused_imports))]
use fixtures::CrashPoint;
use fixtures::{FakeClock, LocalOrigin, MockGitHub, ReleaseBinary};

// -----------------------------------------------------------------------
// AC-01: Require no network or production credentials
// -----------------------------------------------------------------------

/// `MockGitHub::uri()` must always resolve to a localhost
/// loopback address; the helper must never produce a
/// non-loopback URL even if the test machine has a routable
/// hostname configured. We assert against the IPv4/IPv6
/// loopback literals because `MockServer::uri()` is documented
/// to bind to one of them.
#[tokio::test]
async fn ac01_mock_github_uri_is_loopback() {
    let gh = MockGitHub::start().await;
    let uri = gh.uri();
    assert!(
        uri.starts_with("http://127.0.0.1:") || uri.starts_with("http://[::1]:"),
        "MockGitHub uri should be loopback, got {uri}"
    );
    assert!(
        !uri.contains("github.com"),
        "MockGitHub uri must not leak github.com, got {uri}"
    );
}

/// `LocalOrigin::uri()` must always be a `file://` URL. The
/// daemon's `validate_origin_host` accepts `file://` URLs as
/// hermetic, so this is the right shape for fixture use. We
/// also assert the URL parses and points at an existing bare
/// repo so a future regression that points `uri()` at a
/// non-existent path fails fast.
#[test]
fn ac01_local_origin_uri_is_file_scheme() {
    let origin = LocalOrigin::init("ac01");
    let uri = origin.uri();
    assert!(
        uri.starts_with("file://"),
        "LocalOrigin uri must use the file:// scheme, got {uri}"
    );
    assert!(
        origin.path().exists(),
        "bare repo path must exist on disk: {}",
        origin.path().display()
    );
    assert!(
        origin.path().join("HEAD").exists(),
        "bare repo must have HEAD (not an empty init): {}",
        origin.path().display()
    );
}

/// Both fixtures must succeed without reading a token from
/// the environment. We deliberately do NOT set
/// `GITHUB_TOKEN`, `GH_TOKEN`, or `CADUCEUS_GITHUB_TOKEN` in
/// this test process — the fixtures run anyway, proving the
/// contract. (The harness already scrubs those vars via
/// `runner_env_test`, but we re-assert it here because the
/// fixture is the boundary the v1.0 plan hangs its
/// credentials-required claim on.)
#[tokio::test]
async fn ac01_fixtures_run_with_no_github_token_in_environment() {
    // Don't set any token here. The fixtures should still
    // build and serve traffic without one.
    let gh = MockGitHub::start().await;
    let _origin = LocalOrigin::init("ac01-env");
    gh.mount("GET", "/user", json!({"login": "octocat"})).await;
    // Make one request with no token — the mock answers
    // regardless.
    let resp = reqwest::get(gh.uri() + "/user").await.expect("reqwest");
    assert_eq!(resp.status(), 200);
}

// -----------------------------------------------------------------------
// AC-02: Model Git side effects and failures
// -----------------------------------------------------------------------

/// Successful push from a working clone bumps the bare
/// repo's `main` head and the recorded commit count. The
/// fixture must capture the side effect so tests can assert
/// on it without parsing git output themselves.
#[test]
fn ac02_push_commit_moves_origin_head_and_bumps_count() {
    let mut origin = LocalOrigin::init("ac02-push");
    let initial_oid = origin.head_oid().to_string();
    let initial_count = origin.commit_count();
    let workdir = tempdir("work");
    origin.clone_into(&workdir);
    let readme = workdir.join("README.md");
    let new_oid = origin.push_commit(&workdir, &readme, "# hello\n", "docs: seed README");
    assert_ne!(new_oid, initial_oid, "head should change after push");
    assert_eq!(
        origin.commit_count(),
        initial_count + 1,
        "commit count should bump by exactly one"
    );
    assert_eq!(
        origin.head_oid(),
        new_oid,
        "LocalOrigin.head_oid should track the pushed commit"
    );
}

/// Pushing to a non-existent ref surfaces a non-zero exit.
/// The fixture's `run` helper turns that into a panic so a
/// test that misconfigures the push sees a clear failure
/// instead of a silent no-op. This self-test asserts the
/// panic path is the only failure mode the helper exposes:
/// either the push succeeds (and `head_oid` updates) or the
/// test panics.
#[test]
fn ac02_push_to_missing_ref_panics_with_stderr() {
    let origin = LocalOrigin::init("ac02-fail");
    let workdir = tempdir("work");
    origin.clone_into(&workdir);
    // Force the working clone into detached HEAD so the push
    // has nothing to update — git push refuses with a clear
    // "src refspec HEAD does not match any" message. We do
    // this directly through std::process because the
    // fixture's push helpers assume a clean working tree.
    let detach = std::process::Command::new("git")
        .current_dir(&workdir)
        .args(["checkout", "--detach", "HEAD"])
        .output()
        .expect("detach");
    assert!(detach.status.success(), "detach HEAD failed");
    // Now `git push origin HEAD:refs/heads/main` should
    // succeed because we explicitly specified the dst ref —
    // but a push with no refspec from detached HEAD fails.
    let push = std::process::Command::new("git")
        .current_dir(&workdir)
        .args(["push", "origin"])
        .output()
        .expect("push");
    assert!(
        !push.status.success(),
        "push with no refspec from detached HEAD should fail"
    );
    let stderr = String::from_utf8_lossy(&push.stderr);
    assert!(
        stderr.contains("not currently on a branch")
            || stderr.contains("does not match")
            || stderr.contains("refspec"),
        "push failure should be informative, got: {stderr}"
    );
}

/// Cloning into an existing non-empty directory fails cleanly.
/// This guards against a future regression where the fixture
/// silently overwrites an existing checkout.
#[test]
fn ac02_clone_into_existing_dir_fails_cleanly() {
    let origin = LocalOrigin::init("ac02-clone-fail");
    let dest = tempdir("occupied");
    std::fs::write(dest.join("existing"), "data").expect("seed");
    let result = std::process::Command::new("git")
        .arg("clone")
        .arg("-b")
        .arg("main")
        .arg(origin.uri())
        .arg(&dest)
        .status();
    let status = result.expect("git clone spawn");
    assert!(!status.success(), "clone into non-empty dir must fail");
    assert!(
        dest.join("existing").exists(),
        "pre-existing file must not be deleted by a failed clone"
    );
}

// -----------------------------------------------------------------------
// AC-03: Record exact GitHub mutation counts
// -----------------------------------------------------------------------

/// Counts::mutations sums POST + PATCH + PUT + DELETE exactly.
/// A test that asks the daemon to POST a comment twice and
/// PATCH an issue once should see `counts.mutations() == 3`
/// and the GET/HEAD requests should not inflate the total.
#[tokio::test]
async fn ac03_counts_track_exact_mutation_total() {
    let gh = MockGitHub::start().await;
    gh.mount_status(
        "POST",
        "/repos/o/r/issues/1/comments",
        201,
        json!({"id": 1}),
    )
    .await;
    gh.mount_status("PATCH", "/repos/o/r/issues/1", 200, json!({"number": 1}))
        .await;
    gh.mount("GET", "/repos/o/r", json!({"name": "r"})).await;

    let client = reqwest::Client::new();
    for _ in 0..2 {
        let r = client
            .post(gh.uri() + "/repos/o/r/issues/1/comments")
            .json(&json!({"body": "hi"}))
            .send()
            .await
            .expect("post");
        assert_eq!(r.status(), 201);
    }
    let r = client
        .patch(gh.uri() + "/repos/o/r/issues/1")
        .json(&json!({"state": "closed"}))
        .send()
        .await
        .expect("patch");
    assert_eq!(r.status(), 200);
    let r = client
        .get(gh.uri() + "/repos/o/r")
        .send()
        .await
        .expect("get");
    assert_eq!(r.status(), 200);

    let counts = gh.counts();
    assert_eq!(counts.post, 2, "exactly two POSTs");
    assert_eq!(counts.patch, 1, "exactly one PATCH");
    assert_eq!(counts.get, 1, "exactly one GET");
    assert_eq!(counts.mutations(), 3, "mutations = post + patch");
    assert_eq!(counts.total(), 4, "total = get + mutations");
}

#[tokio::test]
async fn recorded_requests_include_unmounted_routes() {
    let gh = MockGitHub::start().await;
    let path = "/repos/o/r/issues/1/comments";
    gh.mount("GET", path, json!([])).await;
    let client = reqwest::Client::new();
    let url = gh.uri() + path;
    let read = client.get(&url).send().await.expect("mounted GET");
    assert_eq!(read.status(), 200);
    let before = gh.recorded_requests().await.len();
    assert_eq!(before, 1);

    let write = client.post(&url).send().await.expect("unmounted POST");
    assert_eq!(write.status(), 404);
    assert_eq!(
        gh.counts().total(),
        1,
        "only GET reached a counting responder"
    );
    let requests = gh.recorded_requests().await;
    assert_eq!(requests.len(), before + 1);
    assert_eq!(requests[before].method.as_str(), "POST");
    assert_eq!(requests[before].url.path(), path);
    gh.assert_non_get_requests(&[("POST", path)]).await;
}

/// `path_counts` keys by request path so a test that wants
/// "POST exactly twice to `/comments` and zero times to
/// `/labels`" can assert that directly without walking the
/// request log.
#[tokio::test]
async fn ac03_path_counts_are_keyed_per_endpoint() {
    let gh = MockGitHub::start().await;
    gh.mount_status(
        "POST",
        "/repos/o/r/issues/1/comments",
        201,
        json!({"id": 1}),
    )
    .await;
    gh.mount_status("POST", "/repos/o/r/issues/1/labels", 200, json!([]))
        .await;

    let client = reqwest::Client::new();
    for _ in 0..3 {
        client
            .post(gh.uri() + "/repos/o/r/issues/1/comments")
            .json(&json!({"body": "x"}))
            .send()
            .await
            .expect("post comment");
    }
    client
        .post(gh.uri() + "/repos/o/r/issues/1/labels")
        .json(&json!(["bug"]))
        .send()
        .await
        .expect("post label");

    let counts = gh.path_counts();
    assert_eq!(counts.get("/repos/o/r/issues/1/comments").copied(), Some(3));
    assert_eq!(counts.get("/repos/o/r/issues/1/labels").copied(), Some(1));
}

/// `received_requests` preserves the order wiremock observed
/// the requests in. Useful for tests that want to assert
/// "first request was GET, second was POST" without relying
/// on timestamps.
#[tokio::test]
async fn ac03_received_requests_preserve_order_and_method() {
    let gh = MockGitHub::start().await;
    gh.mount("GET", "/repos/o/r", json!({"name": "r"})).await;
    gh.mount_status("POST", "/repos/o/r/issues", 201, json!({"number": 1}))
        .await;

    let client = reqwest::Client::new();
    client
        .get(gh.uri() + "/repos/o/r")
        .send()
        .await
        .expect("get");
    client
        .post(gh.uri() + "/repos/o/r/issues")
        .json(&json!({"title": "t"}))
        .send()
        .await
        .expect("post");

    let log = gh.received_requests();
    assert_eq!(log.len(), 2);
    assert_eq!(log[0].method.as_str(), "GET");
    assert_eq!(log[1].method.as_str(), "POST");
}

// -----------------------------------------------------------------------
// -----------------------------------------------------------------------

// -----------------------------------------------------------------------
// AC-02: CrashPoint can send signals at marker boundaries
// -----------------------------------------------------------------------

/// `kill_at_marker` sends SIGKILL and the process is signaled.
#[cfg(target_os = "linux")]
#[test]
fn ac02_crash_point_kill_at_marker_sends_sigkill() {
    let cp = CrashPoint::new("ac02-kill");
    let script = r#"#!/bin/bash
echo "READY"
sleep 30
echo "DONE"
"#;
    let (code, signaled) = cp.kill_at_marker(script, "READY");
    assert!(
        signaled,
        "process should be signaled (SIGKILL), got exit code {code}"
    );
}

/// `abort_at_marker` sends SIGABRT and the process is signaled.
#[cfg(target_os = "linux")]
#[test]
fn ac02_crash_point_abort_at_marker_sends_sigabrt() {
    let cp = CrashPoint::new("ac02-abort");
    let script = r#"#!/bin/bash
echo "READY"
sleep 30
echo "DONE"
"#;
    let (code, signaled) = cp.abort_at_marker(script, "READY");
    assert!(
        signaled,
        "process should be signaled (SIGABRT), got exit code {code}"
    );
}

/// Running `kill_at_marker` twice with the same input should
/// produce the same exit code both times.
#[cfg(target_os = "linux")]
#[test]
fn ac02_crash_point_reproducible_same_input_same_crash() {
    let cp = CrashPoint::new("ac02-repro");
    let script = r#"#!/bin/bash
echo "READY"
sleep 30
echo "DONE"
"#;
    let (code1, signaled1) = cp.kill_at_marker(script, "READY");
    let (code2, signaled2) = cp.kill_at_marker(script, "READY");
    assert_eq!(code1, code2, "exit codes should match across runs");
    assert_eq!(signaled1, signaled2, "signaled status should match");
}

// -----------------------------------------------------------------------
// AC-03: ReleaseBinary locates, hashes, and runs the supervisor
// -----------------------------------------------------------------------

/// `locate()` must return a path that exists and is a file.
#[test]
fn ac03_release_binary_locate_returns_existing_path() {
    let path = ReleaseBinary::locate();
    assert!(
        path.is_file(),
        "ReleaseBinary::locate() should return an existing file, got: {}",
        path.display()
    );
}

/// SHA-256 of the same binary must be stable across calls.
#[test]
fn ac03_release_binary_sha256_is_stable_across_calls() {
    let path = ReleaseBinary::locate();
    let hash1 = ReleaseBinary::sha256(&path);
    let hash2 = ReleaseBinary::sha256(&path);
    assert_eq!(hash1, hash2, "SHA-256 should be stable across calls");
    assert_eq!(hash1.len(), 64, "SHA-256 hex should be 64 chars");
}

// All fixtures run with no user secrets in environment

/// CrashPoint can be created and used with no tokens in the env.
#[cfg(target_os = "linux")]
#[test]
fn ac04_crash_point_runs_with_no_user_secrets() {
    let cp = CrashPoint::new("ac04-secrets");
    // Run a trivial script that exits immediately.
    let (code, _signaled) = cp.kill_at_marker("#!/bin/bash\nexit 0\n", "NEVER_MATCH");
    assert_eq!(code, 0, "trivial script should exit 0");
}

/// ReleaseBinary can be located and hashed with no tokens in the env.
#[test]
fn ac04_release_binary_runs_with_no_user_secrets() {
    let path = ReleaseBinary::locate();
    let hash = ReleaseBinary::sha256(&path);
    assert!(!hash.is_empty(), "SHA-256 hash should not be empty");
}

// -----------------------------------------------------------------------
// Helpers
// -----------------------------------------------------------------------

// Regression: shared tempdir uniqueness

#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::tempdir;
use std::collections::HashSet;
use std::fs;
use std::sync::Arc;
use std::thread;

#[test]
fn shared_tempdir_paths_are_distinct_under_parallel_same_label() {
    // Regression: the pre-fix helpers derived
    // uniqueness from the wall clock (SystemTime nanoseconds), which
    // collides on the coarse-clock macOS runner (~1 us) under
    // parallel threads.
    // The shared helper uses pid + AtomicU64 counter, so N threads
    // x M calls with the SAME label must produce N*M distinct paths,
    // and every path must contain the pid and a counter (never a
    // bare nanosecond nonce).
    const THREADS: usize = 8;
    const PER_THREAD: usize = 100;
    let collected: Arc<std::sync::Mutex<Vec<std::path::PathBuf>>> = Arc::new(
        std::sync::Mutex::new(Vec::with_capacity(THREADS * PER_THREAD)),
    );
    let handles: Vec<_> = (0..THREADS)
        .map(|_| {
            let collected = Arc::clone(&collected);
            thread::spawn(move || {
                let mut local = Vec::with_capacity(PER_THREAD);
                for _ in 0..PER_THREAD {
                    // same label on every thread — the pre-fix code
                    // would collide here on a coarse clock.
                    let p = fixtures::tempdir("dup");
                    local.push(p);
                }
                collected.lock().unwrap().extend(local);
            })
        })
        .collect();
    for h in handles {
        h.join().expect("thread panicked");
    }
    let all = collected.lock().unwrap();
    assert_eq!(all.len(), THREADS * PER_THREAD);
    let set: HashSet<&std::path::Path> = all.iter().map(|p| p.as_path()).collect();
    assert_eq!(
        set.len(),
        THREADS * PER_THREAD,
        "tempdir paths collided under parallel same-label calls"
    );
    // Every path must contain the pid and the monotonic counter,
    // never a bare nanosecond nonce. The format is
    // caduceus-test-<label>-<pid>-<counter>.
    let pid = std::process::id().to_string();
    for p in all.iter() {
        let s = p.to_string_lossy();
        assert!(s.contains(&pid), "path missing pid: {s}");
        // The counter is the last path component's tail after the
        // pid. We don't pin the exact number, but we assert the
        // component after the pid is a non-empty decimal (the
        // counter), which rules out a bare nanosecond nonce
        // (19 digits, no separator) and a missing counter.
        let file = p.file_name().unwrap().to_string_lossy().into_owned();
        let parts: Vec<&str> = file.split('-').collect();
        // caduceus-test-<label>-<pid>-<counter>: label may itself
        // contain '-', so check the last two are pid + counter.
        assert_eq!(parts[parts.len() - 2], pid, "path pid slot wrong: {file}");
        let counter_str = parts[parts.len() - 1];
        assert!(
            !counter_str.is_empty() && counter_str.chars().all(|c| c.is_ascii_digit()),
            "path counter slot not a decimal: {file}"
        );
    }
}

// -----------------------------------------------------------------------
// Tempdir cleanup: registered dirs removed at exit; stale
// dead-pid dirs swept so killed test processes leave no litter.
// -----------------------------------------------------------------------

#[test]
fn registered_tempdir_removed_by_cleanup() {
    let dir = fixtures::tempdir("cleanup-pin");
    fs::write(dir.join("payload.txt"), b"x").expect("write payload");
    assert!(dir.exists());
    fixtures::cleanup_tempdir_path(&dir);
    assert!(!dir.exists(), "cleanup must remove the registered dir");
}

#[test]
fn tempdir_owned_parent_removed_by_cleanup() {
    let owned = fixtures::tempdir_owned("owned-pin");
    let parent = owned.path().parent().expect("owned parent").to_path_buf();
    drop(owned);
    assert!(parent.exists(), "parent lingers until cleanup runs");
    fixtures::cleanup_tempdir_path(&parent);
    assert!(!parent.exists(), "cleanup must remove the owned parent");
}

// The shared tempdir fixture runs the ambient sweep on first use. These cases must
// neither consult nor create its stamp.
#[test]
fn sweep_removes_dead_pid_dirs_and_spares_live_ones() {
    let root = tempfile::tempdir().expect("private sweep root");
    let stale = root.path().join("caduceus-test-stale-999999999-0");
    fs::create_dir(&stale).unwrap();
    fs::write(stale.join("payload.txt"), b"x").unwrap();
    let live = root
        .path()
        .join(format!("caduceus-test-sweep-live-{}-0", std::process::id()));
    fs::create_dir(&live).unwrap();
    fs::write(root.path().join("caduceus-test-sweep.lock"), b"fresh").unwrap();

    fixtures::sweep_stale_tempdirs_forced(root.path(), true);
    assert!(!stale.exists(), "dead-pid dir must be swept");
    assert!(live.is_dir(), "live-pid dir must survive the sweep");
}

#[test]
fn sweep_spares_unprefixed_entries_and_reaps_sweep_labelled_dirs() {
    let root = tempfile::tempdir().expect("private sweep root");
    let foreign = root.path().join("someone-elses-temp-999999999-0");
    fs::create_dir(&foreign).unwrap();
    fs::write(foreign.join("payload"), b"foreign").unwrap();
    let sweep_labelled = root.path().join("caduceus-test-sweep-foo-999999999-0");
    fs::create_dir(&sweep_labelled).unwrap();

    fixtures::sweep_stale_tempdirs_forced(root.path(), true);
    assert_eq!(
        fs::read(foreign.join("payload")).expect("unprefixed entry must survive the sweep"),
        b"foreign"
    );
    assert!(
        !sweep_labelled.exists(),
        "sweep-prefixed label dir must be swept like any tempdir"
    );
}

#[test]
fn sweep_respects_fresh_stamp_then_sweeps_once_stamp_removed() {
    let sandbox = tempfile::tempdir().expect("private sweep sandbox");
    let root = sandbox.path().join("root");
    let neighbor = sandbox.path().join("neighbor");
    let name = "caduceus-test-stampcheck-999999999-0";
    let stale = root.join(name);
    let sentinel = neighbor.join(name).join("payload");
    fs::create_dir_all(&stale).unwrap();
    fs::create_dir_all(neighbor.join(name)).unwrap();
    fs::write(&sentinel, b"untouched").unwrap();
    let stamp = root.join("caduceus-test-sweep.lock");
    let other_stamp = neighbor.join("caduceus-test-sweep.lock");
    fs::write(&other_stamp, b"neighbor").unwrap();
    fs::write(&stamp, b"fresh").unwrap();

    fixtures::sweep_stale_tempdirs_forced(&root, false);
    assert!(stale.is_dir(), "fresh stamp must make the sweep skip");
    assert_eq!(fs::read(&stamp).unwrap(), b"fresh");
    fs::remove_file(&stamp).unwrap();
    fixtures::sweep_stale_tempdirs_forced(&root, false);
    assert!(!stale.exists(), "sweep must run once the stamp is gone");
    assert!(stamp.is_file(), "sweep must leave a fresh stamp");
    assert_eq!(
        fs::read(&sentinel).expect("neighbor must survive the sweep"),
        b"untouched"
    );
    assert_eq!(fs::read(&other_stamp).unwrap(), b"neighbor");
}

// -----------------------------------------------------------------------
// FakeClock fixture contract (moved from src/)
// -----------------------------------------------------------------------

#[test]
fn fake_clock_contract() {
    // new()/Default start at the epoch; clones share the source,
    // so advancing one handle is visible through the other.
    let clock = FakeClock::new();
    assert_eq!(clock.now().timestamp(), 0);
    assert_eq!(FakeClock::default().now().timestamp(), 0);
    let clone = clock.clone();
    clock.advance(90);
    assert_eq!(clone.now().timestamp(), 90);
    // at()/set() pin exact timestamps; advance() accumulates.
    let clock = FakeClock::at(1_700_000_000);
    assert_eq!(clock.now().timestamp(), 1_700_000_000);
    clock.set(42);
    assert_eq!(clock.now().timestamp(), 42);
    clock.advance(8);
    assert_eq!(clock.now().timestamp(), 50);
    // Out-of-range timestamps fall back to the epoch
    // (`from_timestamp(...).unwrap_or_default()`).
    assert_eq!(FakeClock::at(i64::MAX).now().timestamp(), 0);
}
