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

#[test]
fn json_surfaces_stay_clean_under_force_color() {
    let dir = tempdir("ui-json-clean");
    let config = write_config(&dir);

    for (args, force_color) in [
        (&["status", "--json"][..], true),
        (&["--color", "always", "status", "--json"][..], false),
        (&["doctor", "--config-check", "--json"][..], true),
        (
            &["--color", "always", "doctor", "--config-check", "--json"][..],
            false,
        ),
        (&["review", "list", "--json"][..], true),
        (
            &["--color", "always", "review", "list", "--json"][..],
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
