//! `caduceus logs` and the standalone default
//! `state_dir`, exercised through the real binary.
//!
//! Hermeticity: each test writes a minimal config pointing
//! `state_dir` (and optionally `log_path`) at a scratch directory
//! and passes it via `CADUCEUS_CONFIG`; no tick runs, no network.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::tempdir;

/// Write a minimal valid config. `state_dir: None` omits the key so
/// the resolved default is observable (L5 pin).
fn write_config(dir: &Path, state_dir: Option<&Path>) -> PathBuf {
    let mut yaml = String::new();
    if let Some(state) = state_dir {
        yaml.push_str(&format!("state_dir: \"{}\"\n", state.display()));
    }
    yaml.push_str(
        "poll_interval_seconds: 3600\nwatched_repos:\n  - \"owner/repo\"\nsandbox:\n  image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n",
    );
    let config_path = dir.join("config.yaml");
    fs::write(&config_path, yaml).expect("write config");
    config_path
}

fn seed_log(dir: &Path, lines: usize) -> PathBuf {
    let log = dir.join("processor.log");
    let mut body = String::new();
    for i in 1..=lines {
        body.push_str(&format!("line-{i:03}\n"));
    }
    fs::write(&log, body).expect("write log");
    log
}

fn run_logs(config: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_caduceus"))
        .env("CADUCEUS_CONFIG", config)
        .env_remove("RUST_LOG")
        .arg("logs")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("spawn caduceus logs")
}

#[test]
fn logs_prints_default_last_100_lines() {
    let dir = tempdir("logs-default");
    let config = write_config(&dir, Some(&dir));
    seed_log(&dir, 150);

    let output = run_logs(&config, &[]);
    assert!(
        output.status.success(),
        "logs must exit 0; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let printed: Vec<&str> = stdout.lines().collect();
    assert_eq!(printed.len(), 100);
    assert_eq!(printed[0], "line-051");
    assert_eq!(printed[99], "line-150");
}

#[test]
fn logs_lines_flag_limits_output() {
    let dir = tempdir("logs-lines");
    let config = write_config(&dir, Some(&dir));
    seed_log(&dir, 20);

    let output = run_logs(&config, &["--lines", "5"]);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let printed: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        printed,
        vec!["line-016", "line-017", "line-018", "line-019", "line-020"]
    );
}

#[test]
fn logs_missing_log_file_is_named_error() {
    let dir = tempdir("logs-missing");
    let config = write_config(&dir, Some(&dir));

    let output = run_logs(&config, &[]);
    assert!(
        !output.status.success(),
        "missing log file must fail, got success with stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("processor.log"),
        "error must name the log file; got: {stderr}"
    );
}

#[test]
fn logs_follow_prints_appended_lines() {
    let dir = tempdir("logs-follow");
    let config = write_config(&dir, Some(&dir));
    let log = seed_log(&dir, 3);

    let out_path = dir.join("follow-out.txt");
    let out_file = fs::File::create(&out_path).expect("create stdout file");
    let mut child = Command::new(env!("CARGO_BIN_EXE_caduceus"))
        .env("CADUCEUS_CONFIG", &config)
        .env_remove("RUST_LOG")
        .args(["logs", "--lines", "2", "--follow"])
        .stdin(Stdio::null())
        .stdout(Stdio::from(out_file))
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn caduceus logs --follow");

    // Give the initial tail a moment to print, then append.
    std::thread::sleep(Duration::from_millis(600));
    {
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(&log)
            .expect("open log for append");
        writeln!(f, "line-004").expect("append log line");
    }

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seen = String::new();
    while Instant::now() < deadline {
        seen = fs::read_to_string(&out_path).unwrap_or_default();
        if seen.contains("line-004") {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = child.kill();
    let _ = child.wait();

    assert!(
        seen.contains("line-002") && seen.contains("line-003") && seen.contains("line-004"),
        "follow output must contain tail + appended line; got: {seen}"
    );
}

#[test]
fn logs_follow_survives_split_and_invalid_utf8() {
    let dir = tempdir("logs-follow-utf8");
    let config = write_config(&dir, Some(&dir));
    let log = seed_log(&dir, 1);

    let out_path = dir.join("follow-utf8-out.txt");
    let out_file = fs::File::create(&out_path).expect("create stdout file");
    let mut child = Command::new(env!("CARGO_BIN_EXE_caduceus"))
        .env("CADUCEUS_CONFIG", &config)
        .env_remove("RUST_LOG")
        .args(["logs", "--lines", "1", "--follow"])
        .stdin(Stdio::null())
        .stdout(Stdio::from(out_file))
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn caduceus logs --follow");

    // Give the initial tail a moment to print, then append the
    // first byte of a multi-byte character (é = 0xC3 0xA9) and
    // let several polls observe the split character.
    std::thread::sleep(Duration::from_millis(600));
    {
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(&log)
            .expect("open log for append");
        f.write_all(b"split-\xC3").expect("append partial char");
        f.flush().expect("flush partial char");
    }
    std::thread::sleep(Duration::from_millis(700));
    {
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(&log)
            .expect("open log for append");
        f.write_all(b"\xA9-done\n").expect("complete split char");
        // A permanently invalid byte must decode lossily, not
        // stall every poll after it.
        f.write_all(b"bad-\xFF-line\n")
            .expect("append invalid line");
        writeln!(f, "after-bad").expect("append line after invalid bytes");
    }

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seen = String::new();
    while Instant::now() < deadline {
        seen = fs::read(&out_path)
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default();
        if seen.contains("split-é-done") && seen.contains("after-bad") {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = child.kill();
    let _ = child.wait();

    assert!(
        seen.contains("split-é-done"),
        "split multi-byte char must complete across polls; got: {seen}"
    );
    assert!(
        seen.contains("after-bad"),
        "lines after invalid bytes must still print; got: {seen}"
    );
}

#[test]
fn default_state_dir_is_standalone_xdg_state() {
    // No explicit state_dir resolves under
    // ~/.local/state/caduceus (XDG), never the legacy
    // ~/.hermes/caduceus-state.
    let dir = tempdir("l5-default-state-dir");
    let home = dir.join("home");
    fs::create_dir_all(&home).expect("create home");
    // Minimal config WITHOUT state_dir (wrapper shape still legal
    // before the state-dir default change).
    let config = write_config(&dir, None);

    let output = Command::new(env!("CARGO_BIN_EXE_caduceus"))
        .env("CADUCEUS_CONFIG", &config)
        .env("HOME", &home)
        .env_remove("RUST_LOG")
        .args(["status", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("spawn caduceus status");

    // No state yet: status exits 2 (no_state) but still prints the
    // JSON envelope carrying the resolved state_dir.
    let stdout = String::from_utf8_lossy(&output.stdout);
    let expected = home.join(".local/state/caduceus");
    assert!(
        stdout.contains(&expected.display().to_string()),
        "resolved default state_dir must be {}; got stdout: {stdout}",
        expected.display()
    );
    assert!(
        !stdout.contains(".hermes/caduceus-state"),
        "default must leave the Hermes tree; got: {stdout}"
    );
}

#[test]
fn logs_rejects_zero_lines() {
    let dir = tempdir("logs-zero");
    let config = write_config(&dir, Some(&dir));
    seed_log(&dir, 5);

    let output = run_logs(&config, &["--lines", "0"]);
    assert!(
        !output.status.success(),
        "--lines 0 must fail; stdout: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--lines"),
        "error should mention --lines; got: {stderr}"
    );
}

#[cfg(unix)]
#[test]
fn logs_follow_detects_rotation_by_file_identity_even_when_larger() {
    let dir = tempdir("logs-follow-rotate-ino");
    let config = write_config(&dir, Some(&dir));
    let log = seed_log(&dir, 2);

    let out_path = dir.join("follow-rotate-out.txt");
    let out_file = fs::File::create(&out_path).expect("create stdout file");
    let mut child = Command::new(env!("CARGO_BIN_EXE_caduceus"))
        .env("CADUCEUS_CONFIG", &config)
        .env_remove("RUST_LOG")
        .args(["logs", "--lines", "2", "--follow"])
        .stdin(Stdio::null())
        .stdout(Stdio::from(out_file))
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn caduceus logs --follow");

    std::thread::sleep(Duration::from_millis(600));
    // Rotate by renaming the old file away and creating a brand-new inode
    // whose size is LARGER than the old file's offset so size-only detection
    // would miss the first lines of the rotated file.
    let archived = dir.join("processor.log.1");
    fs::rename(&log, &archived).expect("rename log");
    let mut new_content = String::from("rotated-first-line\n");
    for i in 1..=20 {
        new_content.push_str(&format!("rotated-pad-{i:03}\n"));
    }
    fs::write(&log, &new_content).expect("write rotated log");

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seen = String::new();
    while Instant::now() < deadline {
        seen = fs::read_to_string(&out_path).unwrap_or_default();
        if seen.contains("rotated-first-line") && seen.contains("rotated-pad-020") {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = child.kill();
    let _ = child.wait();

    assert!(
        seen.contains("rotated-first-line") && seen.contains("rotated-pad-020"),
        "follow must detect inode rotation even when new file is larger; got: {seen}"
    );
}
