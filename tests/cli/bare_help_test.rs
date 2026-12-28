//! Bare `caduceus` prints help and touches no daemon state.
//!
//! Regression: a no-argument invocation used to be rewritten to
//! `caduceus run` and execute a full tick. It must now print the clap
//! help to stdout and exit 0, with no config resolution, no logging
//! initialisation, and no state writes.
//!
//! Hermeticity: the config points `state_dir` at a scratch directory and
//! seeds `state_meta.json` with a future `next_allowed_poll_at`, so that
//! even a broken (tick-running) bare invocation would gate-skip before
//! any network I/O — the same recipe as `tests/cli/run_logging_test.rs`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use caduceus::meta::{StateMeta, TickOutcome, META_VERSION};
use chrono::Utc;

#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::tempdir;

/// Subcommand names clap renders in the top-level help. The assert
/// below keeps them in one place so a rename fails loudly here.
const SUBCOMMANDS: [&str; 9] = [
    "run",
    "status",
    "doctor",
    "worktree-gc",
    "queue",
    "review",
    "migrate-state",
    "setup",
    "logs",
];

/// Write a minimal valid config pointing `state_dir` at *dir*
/// with a sandbox image (YAML shape mirrors
/// `tests/cli/run_logging_test.rs` / `signal_test.rs`).
fn write_config(state_dir: &Path) -> PathBuf {
    let yaml = format!(
        "state_dir: \"{}\"\npoll_interval_seconds: 3600\n\
         watched_repos:\n  - \"owner/repo\"\nsandbox:\n  image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n",
        state_dir.display()
    );
    let config_path = state_dir.join("config.yaml");
    fs::write(&config_path, yaml).expect("write config");
    config_path
}

/// Seed `state_meta.json` with a fresh `last_tick_finished` and a future
/// `next_allowed_poll_at` so a tick would take the cadence gate-skip
/// path (exit 0, no GitHub poll) rather than hitting the network.
fn seed_recent_tick(state_dir: &Path) {
    let now = Utc::now();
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
    fs::write(state_dir.join("state_meta.json"), body).expect("write state_meta.json");
}

/// Spawn the built `caduceus` binary with *args*. `RUST_LOG` and GitHub
/// token env vars are cleared so help invocations stay hermetic without
/// credentials regardless of the host.
fn run_binary(config: &Path, args: &[&str]) -> std::process::Output {
    run_binary_with_token(config, args, None)
}

fn run_binary_with_token(
    config: &Path,
    args: &[&str],
    github_token: Option<&str>,
) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_caduceus"));
    cmd.env("CADUCEUS_CONFIG", config)
        .env_remove("RUST_LOG")
        .env_remove("CADUCEUS_GITHUB_TOKEN")
        .env_remove("GITHUB_TOKEN");
    if let Some(token) = github_token {
        cmd.env("CADUCEUS_GITHUB_TOKEN", token);
    }
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("spawn caduceus")
}

/// Sorted names of every entry in the state directory.
fn state_entries(state_dir: &Path) -> Vec<std::ffi::OsString> {
    let mut names: Vec<_> = fs::read_dir(state_dir)
        .expect("read state dir")
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name())
        .collect();
    names.sort();
    names
}

#[test]
fn bare_invocation_prints_help_and_exits_zero() {
    let dir = tempdir("bare-help");
    let config = write_config(&dir);
    seed_recent_tick(&dir);

    let before_entries = state_entries(&dir);
    let before_meta = fs::read(dir.join("state_meta.json")).expect("read seeded state_meta.json");

    let output = run_binary(&config, &[]);

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "bare `caduceus` must exit 0 (help); got {:?}\nstdout: {stdout}\nstderr: {stderr}",
        output.status,
    );
    assert!(
        stdout.contains("Usage:"),
        "bare `caduceus` must print the clap help to stdout; got: {stdout:?}"
    );
    for name in SUBCOMMANDS {
        assert!(
            stdout.contains(name),
            "help output must list the `{name}` subcommand; got: {stdout:?}"
        );
    }
    assert!(
        stderr.is_empty(),
        "bare `caduceus` must write nothing to stderr; got: {stderr:?}"
    );

    // No tick evidence: the state directory gained no entries, the seeded
    // meta was not rewritten (a tick persists `last_tick_started` /
    // `last_tick_finished`), and the earliest tick artifact is absent.
    assert_eq!(
        state_entries(&dir),
        before_entries,
        "bare `caduceus` must not create state-dir entries"
    );
    assert_eq!(
        fs::read(dir.join("state_meta.json")).expect("read state_meta.json"),
        before_meta,
        "bare `caduceus` must not rewrite state_meta.json"
    );
    for artifact in [
        "processor.log",
        "state.json",
        "state.db",
        "queue",
        "claims",
        "repos",
        "runs",
    ] {
        assert!(
            !dir.join(artifact).exists(),
            "bare `caduceus` must not create `{artifact}` in the state dir"
        );
    }
}

#[test]
fn bare_invocation_help_shape_matches_help_flag() {
    let dir = tempdir("bare-help-shape");
    let config = write_config(&dir);

    let bare = run_binary(&config, &[]);
    let help = run_binary(&config, &["--help"]);

    for (label, output) in [("bare", &bare), ("--help", &help)] {
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "`caduceus {label}` must exit 0; got {:?}\nstderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr),
        );
        for name in SUBCOMMANDS {
            assert!(
                stdout.contains(name),
                "`{label}` help output must list the `{name}` subcommand; got: {stdout:?}"
            );
        }
    }
}

#[test]
fn explicit_run_still_takes_tick_path() {
    let dir = tempdir("bare-help-run");
    let config = write_config(&dir);
    seed_recent_tick(&dir);

    // Dummy token keeps `Config::load()` hermetic when `gh` is unauthenticated.
    let output = run_binary_with_token(&config, &["run"], Some("ghp_bare_help_test_token"));
    assert!(
        output.status.success(),
        "`caduceus run` must exit 0 on a gate-skipped tick; got {:?}\nstdout: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(
        dir.join("processor.log").is_file(),
        "`caduceus run` must still initialise logging (issue #386)",
    );
}

#[test]
fn setup_help_describes_standalone_generator() {
    // `caduceus setup` is the standalone config generator. Its long
    // help names the standalone target path; the subcommand list
    // keeps the one-line `about`.
    let dir = tempdir("setup-help");
    let config = write_config(&dir);

    let setup_help = run_binary(&config, &["setup", "--help"]);
    assert!(
        setup_help.status.success(),
        "`caduceus setup --help` must exit 0; got {:?}\nstderr: {}",
        setup_help.status,
        String::from_utf8_lossy(&setup_help.stderr),
    );
    let stdout = String::from_utf8_lossy(&setup_help.stdout);
    assert!(
        stdout.contains("standalone config under ~/.config/caduceus"),
        "setup --help must name the standalone target path; got: {stdout:?}"
    );

    let top_help = run_binary(&config, &["--help"]);
    let top_stdout = String::from_utf8_lossy(&top_help.stdout);
    assert!(
        top_stdout.contains("Generate minimal non-secret configuration"),
        "the subcommand list must keep setup's one-line about; got: {top_stdout:?}"
    );
    assert!(
        !top_stdout.contains("standalone config under"),
        "the long about must not leak into the subcommand list; got: {top_stdout:?}"
    );
}
