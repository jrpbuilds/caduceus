//! Subprocess guarantees for `--json`, `--generate-man`, and piped `logs`
//! under `CLICOLOR_FORCE=1` and `--color always`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::tempdir;

fn write_config(dir: &Path) -> PathBuf {
    let yaml = format!(
        "state_dir: \"{}\"\npoll_interval_seconds: 3600\nwatched_repos:\n  - \"owner/repo\"\nreview:\n  engine: in_process\n",
        dir.display()
    );
    let path = dir.join("config.yaml");
    fs::write(&path, yaml).expect("write config");
    path
}

fn bin(config: &Path, args: &[&str], force_color: bool) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_caduceus"));
    cmd.env("CADUCEUS_CONFIG", config)
        .env_remove("RUST_LOG")
        .env_remove("NO_COLOR")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if force_color {
        cmd.env("CLICOLOR_FORCE", "1");
    } else {
        cmd.env_remove("CLICOLOR_FORCE");
    }
    cmd.output().expect("spawn caduceus")
}

fn seed_failed_review(dir: &Path) {
    use caduceus::review::{RepositoryId, ReviewTarget};
    use caduceus::state::review::{ReviewPhase, ReviewStore};

    let store = ReviewStore::open(dir).expect("open review store");
    let target = ReviewTarget {
        repository: RepositoryId {
            owner: "owner".to_string(),
            repo: "repo".to_string(),
        },
        pull_request: 7,
        head_sha: "a".repeat(40),
        base_sha: "b".repeat(40),
        base_ref: "main".to_string(),
        merge_base: "c".repeat(40),
    };
    store.enqueue_review(&target).expect("enqueue review");
    let claimed = store
        .acquire_next_review("RUN-UI", std::process::id(), chrono::Utc::now())
        .expect("acquire")
        .expect("claimed");
    let phase = store
        .retry_or_fail_review(claimed.claim, "boom", 1)
        .expect("fail review");
    assert_eq!(phase, ReviewPhase::Failed);
}

#[test]
fn json_surfaces_stay_clean_under_force_color() {
    let dir = tempdir("ui-json-clean");
    let config = write_config(&dir);
    seed_failed_review(&dir);

    for (args, force_color) in [
        (&["status", "--json"][..], true),
        (&["--color", "always", "status", "--json"][..], false),
        (&["doctor", "--config-check", "--json"][..], true),
        (
            &["--color", "always", "doctor", "--config-check", "--json"][..],
            false,
        ),
        (&["doctor", "--skip-canary", "--json"][..], true),
        (
            &["--color", "always", "doctor", "--skip-canary", "--json"][..],
            false,
        ),
        (&["review", "list", "--json"][..], true),
        (
            &["--color", "always", "review", "list", "--json"][..],
            false,
        ),
        (&["review", "captures", "--json"][..], true),
        (
            &["--color", "always", "review", "captures", "--json"][..],
            false,
        ),
        (&["review", "show", "owner/repo", "7", "--json"][..], true),
        (
            &[
                "--color",
                "always",
                "review",
                "show",
                "owner/repo",
                "7",
                "--json",
            ][..],
            false,
        ),
        (
            &["review", "reset", "owner/repo", "7", "--dry-run", "--json"][..],
            true,
        ),
        (
            &[
                "--color",
                "always",
                "review",
                "reset",
                "owner/repo",
                "7",
                "--dry-run",
                "--json",
            ][..],
            false,
        ),
    ] {
        let out = bin(&config, args, force_color);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            !stdout.contains('\x1b'),
            "ESC leaked on {args:?} (force={force_color}):\n{stdout:?}"
        );
        let parsed: serde_json::Value = serde_json::from_str(&stdout).unwrap_or_else(|err| {
            panic!("invalid JSON on {args:?} (force={force_color}): {err}\n{stdout}")
        });
        assert!(parsed.is_object(), "expected JSON object on {args:?}");
    }
}

#[test]
fn help_and_bare_help_honor_color_flag() {
    let dir = tempdir("ui-help-color");
    let config = write_config(&dir);

    let never_help = bin(&config, &["--color", "never", "--help"], true);
    assert!(never_help.status.success());
    assert!(
        !String::from_utf8_lossy(&never_help.stdout).contains('\x1b'),
        "--color never --help leaked ESC"
    );

    let never_bare = bin(&config, &["--color", "never"], true);
    assert!(never_bare.status.success());
    assert!(
        !String::from_utf8_lossy(&never_bare.stdout).contains('\x1b'),
        "bare --color never leaked ESC"
    );

    let always_help = bin(&config, &["--color", "always", "--help"], false);
    assert!(always_help.status.success());
    assert!(
        String::from_utf8_lossy(&always_help.stdout).contains('\x1b'),
        "--color always --help should emit ANSI"
    );

    let always_bare = bin(&config, &["--color", "always"], false);
    assert!(always_bare.status.success());
    assert!(
        String::from_utf8_lossy(&always_bare.stdout).contains('\x1b'),
        "bare --color always should emit ANSI"
    );

    let bogus = bin(&config, &["--color", "never", "--bogus-flag"], true);
    assert_eq!(bogus.status.code(), Some(2));
    assert!(
        !String::from_utf8_lossy(&bogus.stderr).contains('\x1b'),
        "--color never usage error leaked ESC to stderr"
    );
}

#[test]
fn piped_status_stays_plain_under_clicolor_force_and_rich_under_color_always() {
    let dir = tempdir("ui-status-pipe");
    let config = write_config(&dir);
    let meta = caduceus::meta::MetaStore::open(&dir).expect("open meta store");
    meta.update(|state| state.last_tick_started = Some(chrono::Utc::now()))
        .expect("record tick start");

    let forced = Command::new(env!("CARGO_BIN_EXE_caduceus"))
        .env("CADUCEUS_CONFIG", &config)
        .env("TERM", "xterm-256color")
        .env("CLICOLOR_FORCE", "1")
        .env_remove("RUST_LOG")
        .env_remove("NO_COLOR")
        .arg("status")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("spawn caduceus status with CLICOLOR_FORCE=1");
    assert!(
        forced.status.success(),
        "status failed: {}",
        String::from_utf8_lossy(&forced.stderr)
    );
    let forced_stdout = String::from_utf8_lossy(&forced.stdout);
    assert!(
        !forced_stdout.contains('\x1b'),
        "CLICOLOR_FORCE=1 leaked ESC on piped status:\n{forced_stdout:?}"
    );
    for anchor in [
        "caduceus status",
        "  state dir:",
        "  review phases:",
        "  live workers:",
    ] {
        assert!(
            forced_stdout.contains(anchor),
            "missing plain anchor {anchor:?} in:\n{forced_stdout}"
        );
    }

    let always = bin(&config, &["--color", "always", "status"], false);
    assert!(
        always.status.success(),
        "--color always status failed: {}",
        String::from_utf8_lossy(&always.stderr)
    );
    let always_stdout = String::from_utf8_lossy(&always.stdout);
    assert!(
        always_stdout.contains('\x1b'),
        "explicit --color always should emit ANSI on piped status:\n{always_stdout:?}"
    );
    assert!(always_stdout.contains("Reviews"));
}

#[test]
fn generate_man_stays_clean_under_force_color() {
    let dir = tempdir("ui-man-clean");
    let config = write_config(&dir);

    for (args, force_color) in [
        (&["--generate-man"][..], true),
        (&["--color", "always", "--generate-man"][..], false),
    ] {
        let out = bin(&config, args, force_color);
        assert!(out.status.success());
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains(".TH"), "missing roff header on {args:?}");
        assert!(!stdout.contains('\x1b'), "ESC leaked on {args:?}");
    }
}

#[test]
fn piped_logs_stay_verbatim_ndjson_even_with_clicolor_force() {
    let dir = tempdir("ui-logs-jq");
    let config = write_config(&dir);
    let log_path = dir.join("processor.log");
    let ndjson = concat!(
        r#"{"timestamp":"2026-12-31T10:00:00Z","level":"INFO","target":"caduceus::tick","fields":{"message":"hello"}}"#,
        "\n",
        r#"{"timestamp":"2026-12-31T10:00:05Z","level":"WARN","target":"caduceus::tick","fields":{"message":"retry"}}"#,
        "\n"
    );
    fs::write(&log_path, ndjson).expect("write log");

    for (args, force_color) in [
        (&["logs"][..], false),
        (&["logs"][..], true),
        (&["logs", "--raw"][..], true),
        (&["--color", "always", "logs", "--raw"][..], true),
    ] {
        let out = bin(&config, args, force_color);
        assert!(
            out.status.success(),
            "logs failed on {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            !stdout.contains('\x1b'),
            "ESC leaked on piped {args:?} (force={force_color}): {stdout:?}"
        );
        assert_eq!(
            stdout, ndjson,
            "piped logs altered NDJSON on {args:?} (force={force_color})"
        );
    }
}
