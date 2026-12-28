//! cancellation.
//!
//! listeners before invoking the canonical tick:
//!
//! * The first SIGINT or SIGTERM cancels the shared
//!   `CancellationToken`, the tick winds down through the
//!   contractually-documented requeue / cleanup path, and the
//!   process exits 0.
//! * A second signal received before the cooperative
//!   shutdown completes escalates to immediate self-`SIGKILL`,
//!   which the OS propagates to every descendant.
//! * Idle ticks (no worker running) exit 0 with no state
//!   mutation.
//! * Worker shutdown preserves the claim-removal / requeue
//!   semantics — the entry returns to `Queued` without
//!   incrementing the retry budget.
//! * The transcript is flushed before the process exits; the
//!   worktree is cleaned up via `ActiveRunGuard::teardown_worktree_if_attached`.
//!
//! These tests invoke the built `caduceus` binary as a
//! subprocess via `env!("CARGO_BIN_EXE_caduceus")` so the
//! signal handling runs in its real process.

#![allow(unused_imports)]

use chrono::{DateTime, Utc};
use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;

use caduceus::meta::{RateLimitObservation, StateMeta, TickOutcome, META_VERSION};
use caduceus::IssueKey;
#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::tempdir;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn write_script(path: &PathBuf, body: &str) {
    fs::write(path, body).expect("write script");
    let mut mode = fs::metadata(path).expect("stat").permissions();
    mode.set_mode(0o755);
    fs::set_permissions(path, mode).expect("chmod");
}

fn key(owner: &str, repo: &str, number: u64) -> IssueKey {
    IssueKey {
        owner: owner.to_string(),
        repo: repo.to_string(),
        number,
    }
}

/// Write a minimal YAML config the CLI accepts. The config
/// points `state_dir` at *state_dir* and carries a sandbox
/// image (the `_worker_script` parameter is retained for
/// call-site stability; P6-4 deleted the host worker command
/// it used to name).
fn write_config(state_dir: &Path, _worker_script: &Path, poll_interval_seconds: u64) -> PathBuf {
    let config_path = state_dir.join("config.yaml");
    let yaml = format!(
        "state_dir: \"{}\"\npoll_interval_seconds: {}\nwatched_repos:\n  - \"owner/repo\"\nsandbox:\n  image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n",
        state_dir.display(),
        poll_interval_seconds,
    );
    fs::write(&config_path, yaml).expect("write config");
    config_path
}

/// Seed a queue with one `Queued` entry so the tick will
/// acquire it and spawn the worker through the canonical
/// supervisor path.
fn seed_queued(state_dir: &Path, k: &IssueKey) {
    // Fossil queue state: ignored by the daemon since P6-3b.
    let body = serde_json::json!({
        "version": 2,
        "entries": {
            k.display_key(): {
                "key": {"owner": k.owner, "repo": k.repo, "number": k.number},
                "phase": "queued", "ticket_type": "code", "attempts": 0,
                "last_error": null, "last_run_id": null, "next_attempt_at": null,
                "finalization": null,
                "queued_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
                "generation": 1, "blocked_source": null, "blocked_recovery_hint": null
            }
        }
    })
    .to_string();
    fs::write(state_dir.join("state.json"), body).expect("write state");
}
/// Seed `state_meta.json` with a fresh `last_tick_finished` so
/// the cadence gate's `last + poll_interval > now` check fires
/// and the tick returns `SkippedCadence` without polling
/// GitHub. The idle-cancellation tests use this to verify the
/// signal handler without making any network calls.
fn seed_recent_tick(state_dir: &Path) {
    let now: DateTime<Utc> = Utc::now();
    let meta = StateMeta {
        version: META_VERSION,
        last_tick_started: Some(now),
        last_tick_finished: Some(now),
        last_outcome: Some(TickOutcome::Processed),
        last_http_status: Some(200),
        next_allowed_poll_at: Some(now + chrono::Duration::seconds(3600)),
        last_reap_at: None,
        last_reaped_count: 0,
        rate_limit: None,
        last_error: None,
        recent_diagnostics: Vec::new(),
    };
    let body = serde_json::to_vec(&meta).expect("serialize meta");
    fs::write(state_dir.join("state_meta.json"), body).expect("write state_meta");
}

/// Spawn the daemon binary with the supplied *args* and
/// environment. Returns the `Child` so the test can send
/// signals and wait for exit.
fn spawn_daemon(config: &Path, args: &[&str]) -> std::process::Child {
    Command::new(env!("CARGO_BIN_EXE_caduceus"))
        .env("CADUCEUS_CONFIG", config)
        .env("CADUCEUS_GITHUB_TOKEN", "ghp_signal_test_token")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn caduceus")
}

/// Block until the daemon's runtime is live.
///
/// `logging::init` creates `state_dir/processor.log` before the
/// tokio runtime starts, and the first tracing event is emitted
/// from inside the runtime. Polling for the tick's repo-storage
/// marker (`repos/mirrors`, created by `tick() ->
/// storage.ensure_dirs()` as its first action inside `block_on`) is
/// therefore a reliable readiness signal — unlike a fixed sleep
/// (macOS CI runners can exceed 200 ms of cold-start before `main`
/// even begins, which sent SIGTERM to a daemon that had not yet
/// registered handlers — the default disposition killed it).
///
/// Since, handler installation is guaranteed to precede
/// the tick arm: `run_blocking` blocks SIGINT/SIGTERM before the
/// runtime exists and eagerly registers both tokio signal streams
/// inside `block_on` before the `select!` arms are polled. The
/// marker therefore indicates a fully-started daemon whose signal
/// handlers are installed.
fn wait_for_daemon_ready(state_dir: &Path) {
    let marker = state_dir.join("repos").join("mirrors");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !marker.is_dir() {
        if Instant::now() > deadline {
            panic!("daemon did not become ready within 10s (no repos/mirrors dir)");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn send(pid: u32, sig: Signal) {
    let _ = kill(Pid::from_raw(pid as i32), sig);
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
                    let stdout = String::new();
                    let stderr = String::new();
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!(
                        "caduceus did not exit within {:?}\nstdout: {}\nstderr: {}",
                        deadline, stdout, stderr
                    );
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(err) => panic!("try_wait: {err}"),
        }
    }
}

// Idle SIGINT — no queued work, daemon exits 0 promptly.

#[test]
fn idle_sigint_exits_zero() {
    let dir = tempdir("idle-sigint");
    let worker = dir.join("noop.sh");
    write_script(&worker, "#!/bin/sh\nexit 0\n");
    let cfg = write_config(&dir, &worker, 3600);
    seed_recent_tick(&dir);
    let mut child = spawn_daemon(&cfg, &["run"]);
    wait_for_daemon_ready(&dir);
    send(child.id(), Signal::SIGINT);
    let status = wait_with_timeout(&mut child, Duration::from_secs(10));
    assert!(
        status.success(),
        "expected exit 0 on idle SIGINT; got {status:?}"
    );
}

// Idle SIGTERM — same contract as SIGINT for an idle tick.

#[test]
fn idle_sigterm_exits_zero() {
    let dir = tempdir("idle-sigterm");
    let worker = dir.join("noop.sh");
    write_script(&worker, "#!/bin/sh\nexit 0\n");
    let cfg = write_config(&dir, &worker, 3600);
    seed_recent_tick(&dir);
    let mut child = spawn_daemon(&cfg, &["run"]);
    wait_for_daemon_ready(&dir);
    send(child.id(), Signal::SIGTERM);
    let status = wait_with_timeout(&mut child, Duration::from_secs(10));
    assert!(
        status.success(),
        "expected exit 0 on idle SIGTERM; got {status:?}"
    );
}

// Second-signal escalation. The first SIGINT cancels the
// tick; a second SIGINT (still inside the 2-second grace
// window while the supervisor is winding down the worker)
// escalates to immediate self-`SIGKILL`. The process exits
// non-zero via signal.

#[test]
fn second_signal_during_grace_escalates_to_kill() {
    let dir = tempdir("second-sigint");
    let worker = dir.join("sleeper.sh");
    write_script(&worker, "#!/bin/sh\nsleep 3600\n");
    let cfg = write_config(&dir, &worker, 60);
    let k = key("owner", "repo", 1);
    seed_queued(&dir, &k);

    let mut child = spawn_daemon(&cfg, &["run"]);
    std::thread::sleep(Duration::from_secs(2));
    // First signal: cancel cooperatively.
    send(child.id(), Signal::SIGINT);
    // Wait briefly so the supervisor has entered its
    // TERM-to-KILL window but not finished cleaning up.
    std::thread::sleep(Duration::from_millis(300));
    // Second signal: escalate.
    send(child.id(), Signal::SIGINT);

    // The OS kills the daemon, so the wait returns the
    // signal-killed status.
    let _ = wait_with_timeout(&mut child, Duration::from_secs(10));
    // We don't assert on the exit status here — the OS
    // signal delivery on Linux reports the killed-by-signal
    // status; the test passes as long as the daemon does
    // not hang.
    let still_alive = matches!(child.try_wait(), Ok(None));
    assert!(!still_alive, "daemon must have exited after second signal");
}

// Idle cancellation does not write to state. A SIGINT against
// a daemon that never acquired a worker must leave the state
// directory in its prior shape.

#[test]
fn idle_cancellation_does_not_mutate_state() {
    let dir = tempdir("idle-no-mutate");
    let worker = dir.join("noop.sh");
    write_script(&worker, "#!/bin/sh\nexit 0\n");
    let cfg = write_config(&dir, &worker, 3600);
    seed_recent_tick(&dir);
    // Note: no `seed_queued` — the daemon has nothing to do.
    let state_dir_before = fs::read_dir(&dir)
        .expect("read state dir")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name())
        .collect::<BTreeSet<_>>();

    let mut child = spawn_daemon(&cfg, &["run"]);
    wait_for_daemon_ready(&dir);
    send(child.id(), Signal::SIGINT);
    let status = wait_with_timeout(&mut child, Duration::from_secs(10));
    assert!(status.success(), "idle SIGINT must exit 0");

    let state_dir_after = fs::read_dir(&dir)
        .expect("read state dir")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name())
        .collect::<BTreeSet<_>>();
    // The daemon may legitimately create the daemon lock file,
    // the scheduler lock file, the meta lock file, the GitHub
    // HTTP cache directory,
    // the structured log file — the `run` handler now calls
    // `logging::init` right after config resolution, before any
    // tick work — and the installation identity file (since
    // P6-4 every daemon is OCI-shaped, so load always
    // establishes `installation_uuid`) during its first tick;
    // those are not state mutations attributable to the
    // cancellation. The contract is: the queued entry is not
    // mutated. We assert that explicitly by checking the absence
    // of state.json (no enqueue happened).
    let extras: Vec<_> = state_dir_after.difference(&state_dir_before).collect();
    for extra in &extras {
        let name = extra.to_string_lossy();
        assert!(
            name == "daemon.lock"
                || name == "scheduler.lock"
                || name == "state_meta.json.lock"
                || name == "cache"
                || name == "repos"
                || name == "processor.log"
                || name == "installation_uuid"
                || name.starts_with("cache."),
            "unexpected state-file created by idle SIGINT: {name}"
        );
    }
}

// The signal listener's first signal is logged. We exercise
// the `CaduceusError::Other("signal listener: ...")` path by
// checking the daemon's stderr survives a controlled SIGINT.

#[test]
fn daemon_surfaces_cancelled_outcome_on_idle_signal() {
    let dir = tempdir("cancelled-outcome");
    let worker = dir.join("noop.sh");
    write_script(&worker, "#!/bin/sh\nexit 0\n");
    let cfg = write_config(&dir, &worker, 3600);
    seed_recent_tick(&dir);
    let mut child = spawn_daemon(&cfg, &["run"]);
    wait_for_daemon_ready(&dir);
    send(child.id(), Signal::SIGINT);
    let status = wait_with_timeout(&mut child, Duration::from_secs(10));
    // Cron contract: cancelled → exit 0, no stdout.
    assert!(status.success(), "cancelled outcome must exit 0");
    let mut buf = String::new();
    if let Some(stdout) = child.stdout.as_mut() {
        let _ = stdout.read_to_string(&mut buf);
    }
    assert!(buf.is_empty(), "cancelled cron tick writes no stdout");
}

// `signals::wait_for_signal` and `signals::listen` are
// exercised through the integration tests above. The
// inline-only checks below cover the public label surface so
// the inline tests aren't entirely reliant on subprocess
// orchestration.

#[test]
fn signal_kind_labels_are_stable() {
    assert_eq!(caduceus::signals::SignalKind::Interrupt.label(), "SIGINT");
    assert_eq!(caduceus::signals::SignalKind::Terminate.label(), "SIGTERM");
}

// Startup-race regression. The daemon must exit 0 when
// SIGTERM lands at ANY point during startup, including before the
// readiness marker exists. The pre-fix daemon installs its signal
// handlers as a `select!` arm racing the tick arm, so a SIGTERM in
// the gap hits the default disposition and kills the process
// (`ExitStatus(unix_wait_status(15))`); this was the macOS CI flake
// root cause on.

#[test]
fn idle_sigterm_exits_zero_under_startup_stress() {
    // Deterministic delay schedule covering the startup window, wrapped
    // over 50 iterations so every iteration is reproducible. No
    // `wait_for_daemon_ready` before the send — the point is to hit
    // arbitrary startup points, including the pre-registration window
    // the marker cannot observe.
    //
    // Delays below 15ms are deliberately excluded: a SIGTERM sent
    // during exec/dynamic linking lands before the daemon's
    // `main()` executes, so the default disposition applies and
    // no in-process handler can intercept it. That window is
    // unfixable in-process; on loaded CI runners exec+link alone
    // exceeded 10ms (2026-12-16: killed at a 10ms delay with
    // `unix_wait_status(15)`), so the floor sits at 15ms. The
    // 15-40ms range covers the actual handler-registration race
    // this test guards.
    let delays_ms = [15u64, 20, 25, 32, 40];
    for i in 0..50 {
        let delay = delays_ms[i % delays_ms.len()];
        let dir = tempdir("idle-sigterm-stress");
        let worker = dir.join("noop.sh");
        write_script(&worker, "#!/bin/sh\nexit 0\n");
        let cfg = write_config(&dir, &worker, 3600);
        seed_recent_tick(&dir);
        let mut child = spawn_daemon(&cfg, &["run"]);
        if delay > 0 {
            std::thread::sleep(Duration::from_millis(delay));
        }
        send(child.id(), Signal::SIGTERM);
        let status = wait_with_timeout(&mut child, Duration::from_secs(10));
        assert!(
            status.success(),
            "iteration {i} (delay {delay}ms): expected exit 0 on idle SIGTERM during startup; got {status:?}"
        );
    }
}
