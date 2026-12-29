//! Caduceus calls [`init`] exactly once per process. Once tracing's
//! global subscriber is installed it cannot be replaced for the life
//! of the process — that is a property of the `tracing` crate, not a
//! Caduceus constraint. The tests respect this:
//!
//! * A single `#[serial_test::serial]` block drives `init`. The
//!   first test installs the global subscriber (and asserts the
//!   full lifecycle: nested directory, file append, drop-flush, log
//!   path accessor); every subsequent serial test confirms the
//!   fast-fail contract.
//! * Tests that need isolated log captures use [`init_for_test`],
//!   which installs a thread-local subscriber via
//!   `tracing::subscriber::with_default` and never touches the
//!   global default.

use caduceus::logging::{
    archive_path, build_test_subscriber, init, init_for_test, is_initialised, redact,
    rotation_degraded, SizeRotatingWriter,
};
#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::tempdir;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

static INIT_LOCK: Mutex<()> = Mutex::new(());

fn read_file(path: &PathBuf) -> String {
    std::fs::read_to_string(path).expect("read log file")
}

// Scoped test subscriber — independent of the global install.
// These tests may run before or after the serial init() block.

#[test]
fn init_for_test_emits_lines_visible_after_body_returns() {
    let root = tempdir("scoped-test");
    let log_path = root.join("test.log");

    let seen = init_for_test(&log_path, || {
        tracing::info!(target: "caduceus", "scoped-hello");
        "captured"
    })
    .expect("scoped body runs");

    assert_eq!(seen, "captured");
    let body = read_file(&log_path);
    assert!(body.contains("\"scoped-hello\""), "got: {body}");
}

#[test]
fn build_test_subscriber_writes_json_lines() {
    let root = tempdir("json-subscriber");
    let log_path = root.join("json.log");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .unwrap();
    let (writer, _guard) = tracing_appender::non_blocking(file);
    let subscriber = build_test_subscriber(writer);
    tracing::subscriber::with_default(subscriber, || {
        tracing::info!(target: "caduceus", "json-event");
    });
    drop(_guard);
    let body = read_file(&log_path);
    assert!(body.contains("\"json-event\""), "got: {body}");
    // tracing-subscriber emits the JSON layer as
    // ``{"timestamp":..., "level":..., "fields":{"message":"..."}}``.
    assert!(body.contains("\"level\":\"INFO\""), "got: {body}");
}

#[test]
fn init_for_test_creates_parent_directories() {
    let root = tempdir("scoped-nested");
    let log_path = root.join("nested").join("inside").join("test.log");
    let parent = log_path.parent().unwrap();
    assert!(!parent.exists());

    init_for_test(&log_path, || {
        tracing::info!(target: "caduceus", "event");
    })
    .expect("scoped init");

    assert!(parent.is_dir());
    let body = read_file(&log_path);
    assert!(body.contains("\"event\""), "got: {body}");
}

#[test]
fn init_for_test_propagates_body_return_value() {
    let root = tempdir("scoped-return");
    let log_path = root.join("test.log");
    let v: i32 = init_for_test(&log_path, || 42).expect("scoped body runs");
    assert_eq!(v, 42);
}

// Redaction

#[test]
fn redact_replaces_bare_token_assignment() {
    let out = redact("GITHUB_TOKEN=ghp_abc123xyz");
    assert!(out.contains("GITHUB_TOKEN="));
    assert!(out.contains("<redacted>"));
    assert!(!out.contains("ghp_abc123xyz"));
}

#[test]
fn redact_replaces_quoted_token_assignment() {
    let out = redact("GITHUB_TOKEN=\"ghp_secret\"");
    assert!(out.contains("<redacted>"));
    assert!(!out.contains("ghp_secret"));
}

#[test]
fn redact_handles_each_denied_name() {
    for name in ["GITHUB_TOKEN", "CADUCEUS_GITHUB_TOKEN", "GH_TOKEN"] {
        let input = format!("{name}=ghp_leak_value");
        let out = redact(&input);
        assert!(out.contains("<redacted>"), "{name} not redacted: {out}");
        assert!(!out.contains("ghp_leak_value"));
    }
}

#[test]
fn redact_leaves_unrelated_strings_intact() {
    let input = "PATH=/usr/local/bin HOME=/home/user";
    let out = redact(input);
    assert_eq!(out, input);
}

#[test]
fn redact_handles_empty_input() {
    assert_eq!(redact(""), "");
}

#[test]
fn redact_does_not_redact_substring_of_other_identifier() {
    // ``MY_GITHUB_TOKEN`` must NOT be matched — the deny-list is a
    // name match, not a substring match.
    let out = redact("MY_GITHUB_TOKEN=keepme");
    assert!(
        out.contains("keepme"),
        "sub-prefix identifier was redacted: {out}"
    );
}

#[test]
fn redact_handles_multiple_assignments_in_one_line() {
    let input = "GITHUB_TOKEN=ghp_first CADUCEUS_GITHUB_TOKEN=ghp_second PATH=/tmp";
    let out = redact(input);
    assert!(!out.contains("ghp_first"), "got: {out}");
    assert!(!out.contains("ghp_second"), "got: {out}");
    assert!(out.contains("PATH=/tmp"));
    assert_eq!(out.matches("<redacted>").count(), 2);
}

#[test]
fn redact_matches_scrub_for_colon_json_and_token_shapes() {
    use caduceus::error::scrub;
    let cases = [
        "GITHUB_TOKEN: ghp_colonsecretvalue",
        r#""GITHUB_TOKEN": "ghp_jsonsecretvalue""#,
        "CADUCEUS_WORKER_LLM_API_KEY=worker_secret_value",
        "CADUCEUS_GITHUB_APP_PRIVATE_KEY=app_private_key_value",
        "git stderr: remote: ghp_bareforeign token",
        "clone https://user:s3cretpass@github.com/org/repo.git",
        "Authorization: Basic dXNlcjpwYXNzd29yZA==",
    ];
    for input in cases {
        let logged = redact(input);
        let scrubbed = scrub(input);
        assert_eq!(logged, scrubbed, "logging::redact must delegate to scrub");
        assert!(
            logged.contains("<redacted>"),
            "expected redaction for {input:?}, got {logged:?}"
        );
    }
    assert!(!redact("GITHUB_TOKEN: ghp_colonsecretvalue").contains("ghp_colonsecretvalue"));
    assert!(!redact(r#""GITHUB_TOKEN": "ghp_jsonsecretvalue""#).contains("ghp_jsonsecretvalue"));
    assert!(!redact("token ghp_bareforeignxx").contains("ghp_bareforeignxx"));
    assert!(!redact("https://user:s3cretpass@github.com/org/repo.git").contains("s3cretpass"));
}

#[test]
fn scrub_redacts_jwt_pem_bodies_extended_tokens_and_assignments() {
    use caduceus::error::scrub;

    let jwt =
        "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.signature_payload_abc";
    let jwt_out = scrub(&format!("auth header {jwt}"));
    assert!(
        !jwt_out.contains("signature_payload_abc"),
        "JWT leaked: {jwt_out}"
    );
    assert!(jwt_out.contains("<redacted>"));

    // Assemble at runtime so the tree never contains a PEM header or body.
    let pem_kind = "RSA PRIVATE KEY";
    let pem_body = "MIIEowIBAAKCAQEAsecretbody123456";
    let pem = format!("-----BEGIN {pem_kind}-----\n{pem_body}\n-----END {pem_kind}-----");
    let pem_out = scrub(&pem);
    assert!(!pem_out.contains(pem_body), "PEM body leaked: {pem_out}");
    assert!(
        !pem_out.contains(&format!("BEGIN {pem_kind}")),
        "PEM header leaked: {pem_out}"
    );
    assert!(pem_out.contains("<redacted>"));

    let api_val = "my_secret_api_val";
    let api_assign = format!(r#"{} = "{}""#, "api_key", api_val);
    let extra_shapes = [
        ("rk_live_1234567890abcdef", "1234567890abcdef"),
        ("whsec_abcdef1234567890", "abcdef1234567890"),
        ("npm_abcdef1234567890", "abcdef1234567890"),
        ("pypi-abcdef1234567890", "abcdef1234567890"),
        ("hf_abcdef1234567890", "abcdef1234567890"),
        ("AGE-SECRET-KEY-1QQQQQQQQQQQQQQQQ", "QQQQQQQQQQQQQQQQ"),
        ("db_password=supersecretpass99", "supersecretpass99"),
        (api_assign.as_str(), api_val),
        (
            r#"{"token": "tok_secret_value_123"}"#,
            "tok_secret_value_123",
        ),
    ];
    for (input, needle) in extra_shapes {
        let scrubbed = scrub(input);
        let logged = redact(input);
        assert_eq!(scrubbed, logged);
        assert!(
            !scrubbed.contains(needle),
            "leaked {needle} in {scrubbed:?}"
        );
        assert!(
            scrubbed.contains("<redacted>"),
            "missing marker in {scrubbed:?}"
        );
    }
}

// `init()` lifecycle — single global install.
// The first serial test exercises the happy path; subsequent serial
// tests assert the documented fast-fail behaviour.

#[test]
#[serial_test::serial]
fn init_first_install_full_lifecycle() {
    let _guard = INIT_LOCK.lock().unwrap_or_else(|p| p.into_inner());

    // If a previous test already installed the global subscriber,
    // we still want to verify that init() surfaces a clean error.
    // Skip the happy-path assertions in that case; the second-call
    // and unwritable-path serial tests cover the failure surface.
    if is_initialised() {
        let root = tempdir("init-already-installed");
        let log_path = root.join("processor.log");
        let err = init(&log_path).expect_err("init when global is set must fail");
        let msg = format!("{err:?}");
        assert!(msg.contains("already initialised"), "got: {msg}");
        return;
    }

    let root = tempdir("init-first");
    let log_path = root.join("nested").join("inside").join("processor.log");

    // First install succeeds: nested dir creation, file append.
    let log_guard = init(&log_path).expect("first init succeeds");
    assert_eq!(log_guard.log_path(), log_path.as_path());
    assert!(is_initialised());
    assert!(log_path.parent().unwrap().is_dir());

    // Emit events at every level the contract requires.
    caduceus::caduceus_info!(target: "caduceus", "first");
    caduceus::caduceus_warn!(target: "caduceus", "second");
    caduceus::caduceus_error!(target: "caduceus", "third");

    // Dropping the guard flushes pending lines.
    drop(log_guard);

    let body = read_file(&log_path);
    assert!(body.contains("\"first\""), "first event missing: {body}");
    assert!(body.contains("\"second\""), "second event missing: {body}");
    assert!(body.contains("\"third\""), "third event missing: {body}");
    // Every level emitted at least one JSON-shaped line.
    assert!(body.lines().filter(|l| l.contains("\"level\":\"")).count() >= 3);
}

#[test]
#[serial_test::serial]
fn init_second_call_fails_with_clear_message() {
    let _guard = INIT_LOCK.lock().unwrap_or_else(|p| p.into_inner());

    let root = tempdir("init-second");
    let log_path = root.join("processor.log");

    // Ensure the global subscriber is installed in THIS process before
    // asserting that a subsequent call fast-fails. Under libtest the prior
    // serial tests in this module would have installed it; under cargo-nextest
    // each test runs in its own process, so we install it here.
    if !is_initialised() {
        let _log_guard = init(&log_path).expect("first init succeeds");
    }

    let err = init(&log_path).expect_err("second init must fail");
    let msg = format!("{err:?}");
    assert!(msg.contains("already initialised"), "got: {msg}");
    assert!(is_initialised());
}

#[test]
#[serial_test::serial]
fn init_unwritable_path_surfaces_io_or_config_error() {
    let _guard = INIT_LOCK.lock().unwrap_or_else(|p| p.into_inner());

    let root = tempdir("init-unwritable");
    let blocker = root.join("blocker");
    std::fs::write(&blocker, "not a directory").unwrap();
    let bad = blocker.join("processor.log");

    let err = init(&bad).expect_err("init under a file must fail");
    let msg = format!("{err:?}");
    // Either ``Io`` or ``Config`` (already-initialised) is acceptable.
    assert!(
        msg.contains("Io(") || msg.contains("Config(") || msg.contains("already initialised"),
        "got: {msg}"
    );
}

#[test]
#[serial_test::serial]
fn init_creates_existing_parent_directory() {
    let _guard = INIT_LOCK.lock().unwrap_or_else(|p| p.into_inner());

    let root = tempdir("init-existing-parent");
    let log_path = root.join("processor.log");
    assert!(log_path.parent().unwrap().is_dir());

    let _ = init(&log_path);
    // The parent dir is unchanged either way.
    assert!(log_path.parent().unwrap().is_dir());
}

#[cfg(unix)]
#[test]
#[serial_test::serial]
fn init_log_directory_has_mode_0700() {
    use std::os::unix::fs::PermissionsExt;

    let _guard = INIT_LOCK.lock().unwrap_or_else(|p| p.into_inner());

    let root = tempdir("init-mode-0700");
    let log_path = root.join("nested").join("processor.log");

    // Whether the install succeeded or fast-failed, the parent
    // directory creation runs first. Mode 0700 is the contract.
    let _ = init(&log_path);

    let parent = log_path.parent().unwrap();
    if parent.exists() {
        let mode = std::fs::metadata(parent).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }
}

#[test]
fn size_rotating_writer_renames_existing_content_instead_of_truncating() {
    let root = tempdir("rotate-preserve");
    let path = root.join("processor.log");
    std::fs::write(&path, "existing-payload").unwrap();

    let mut writer = SizeRotatingWriter::open(&path, 10, 2).expect("open");
    writer.write_all(b"more").expect("write triggers rotate");
    writer.flush().expect("flush");
    drop(writer);

    let live = std::fs::read_to_string(&path).expect("live");
    let archived = std::fs::read_to_string(archive_path(&path, 1)).expect("archive");
    assert_eq!(archived, "existing-payload");
    assert_eq!(live, "more");
}

#[test]
fn size_rotating_writer_prunes_archives_beyond_keep_files() {
    let root = tempdir("rotate-prune");
    let path = root.join("processor.log");

    for i in 0..4u8 {
        let mut writer = SizeRotatingWriter::open(&path, 4, 2).expect("open");
        // 8-byte records so every subsequent open finds the live file
        // already over the 4-byte cap and rotates before appending.
        writer.write_all(&[b'0' + i; 8]).expect("write");
        writer.flush().expect("flush");
    }

    assert!(path.is_file());
    assert!(archive_path(&path, 1).is_file());
    assert!(archive_path(&path, 2).is_file());
    assert!(
        !archive_path(&path, 3).exists(),
        "keep_files=2 must drop processor.log.3"
    );
}

#[test]
fn size_rotating_writer_zero_max_bytes_never_rotates() {
    let root = tempdir("rotate-unbounded");
    let path = root.join("processor.log");
    let mut writer = SizeRotatingWriter::open(&path, 0, 5).expect("open");
    writer.write_all(&[b'x'; 64]).expect("write");
    writer.flush().expect("flush");
    drop(writer);

    assert!(!archive_path(&path, 1).exists());
    assert_eq!(std::fs::metadata(&path).unwrap().len(), 64);
}

#[test]
fn size_rotating_writer_failed_rotate_keeps_appending() {
    let root = tempdir("rotate-fail");
    let path = root.join("processor.log");
    // Seed past the 1024-byte rotation size so the first write
    // attempts rotation. The degraded bound is twice the size,
    // so the failure WARN plus both records still append (L7:
    // drops only start past the bound).
    std::fs::write(&path, "0123456789".repeat(103)).unwrap();
    // `.2` is a non-empty directory, so shifting `.1` onto it fails
    // and rotation must give up without dropping later appends.
    std::fs::create_dir(archive_path(&path, 1)).unwrap();
    let blocked = archive_path(&path, 2);
    std::fs::create_dir(&blocked).unwrap();
    std::fs::write(blocked.join("keep"), b"x").unwrap();

    let mut writer = SizeRotatingWriter::open(&path, 1024, 2).expect("open");
    writer.write_all(b"AAA").expect("first write still appends");
    writer
        .write_all(b"BBB")
        .expect("later writes do not retry rotation");
    writer.flush().expect("flush");
    drop(writer);

    let live = std::fs::read(&path).expect("live");
    assert!(
        live.windows(3).any(|window| window == b"AAA"),
        "original content must be kept and the new bytes appended: {live:?}"
    );
    assert!(
        live.windows(3).any(|window| window == b"BBB"),
        "a second write must not be dropped after a failed rotate: {live:?}"
    );
    assert!(archive_path(&path, 1).is_dir());
    assert_eq!(
        std::fs::read(archive_path(&path, 2).join("keep")).unwrap(),
        b"x"
    );
    assert!(
        !archive_path(&path, 3).exists(),
        "a failed rotate must not be retried and shift archives twice"
    );
}

#[test]
fn size_rotating_writer_recovers_rotation_after_transient_failure() {
    let root = tempdir("rotate-recover");
    let path = root.join("processor.log");
    std::fs::write(&path, b"0123456789").unwrap();
    // Block rotation the same way the failed-rotate test does:
    // `.1` as a directory with `.2` a non-empty directory.
    std::fs::create_dir(archive_path(&path, 1)).unwrap();
    let blocked = archive_path(&path, 2);
    std::fs::create_dir(&blocked).unwrap();
    std::fs::write(blocked.join("keep"), b"x").unwrap();

    let mut writer = SizeRotatingWriter::open(&path, 8, 2).expect("open");
    writer
        .write_all(b"AAA")
        .expect("append while rotation is failing");

    // Clear the blockage; rotation must recover on a later write
    // instead of staying disabled for the handle's lifetime. The
    // retry is gated: no attempt before the 1024th write after the
    // failure (ROTATION_RETRY_WRITES), recovery on that write.
    std::fs::remove_dir_all(archive_path(&path, 1)).unwrap();
    std::fs::remove_dir_all(&blocked).unwrap();
    for _ in 0..1023 {
        writer.write_all(b"B").expect("write during recovery gate");
    }
    assert!(
        !archive_path(&path, 1).exists(),
        "rotation must not be retried before the retry gate"
    );
    writer.write_all(b"B").expect("write at the retry gate");
    writer.flush().expect("flush");
    let archived = std::fs::read(archive_path(&path, 1)).expect("archive after recovery");
    assert!(
        archived.starts_with(b"0123456789AAA"),
        "recovered rotation must archive prior live content: {archived:?}"
    );
}

#[test]
fn size_rotating_writer_failed_retry_stays_latched_until_next_gate() {
    let root = tempdir("rotate-retry-fail");
    let path = root.join("processor.log");
    std::fs::write(&path, b"0123456789").unwrap();
    // Block rotation the same way the failed-rotate test does:
    // `.1` as a directory with `.2` a non-empty directory.
    std::fs::create_dir(archive_path(&path, 1)).unwrap();
    let blocked = archive_path(&path, 2);
    std::fs::create_dir(&blocked).unwrap();
    std::fs::write(blocked.join("keep"), b"x").unwrap();

    let mut writer = SizeRotatingWriter::open(&path, 8, 2).expect("open");
    writer
        .write_all(b"AAA")
        .expect("append while rotation is failing");
    // Keep the blockage through a full retry cycle: the gated retry
    // fails, rotation stays latched, and the write counter resets.
    for _ in 0..1024 {
        writer.write_all(b"B").expect("write while retry failing");
    }
    assert!(
        !archive_path(&path, 1).is_file(),
        "a failed retry must not archive"
    );

    // Clear the blockage: recovery needs another full gate cycle,
    // proving the failed retry reset the counter instead of
    // retrying on the next write.
    std::fs::remove_dir_all(archive_path(&path, 1)).unwrap();
    std::fs::remove_dir_all(&blocked).unwrap();
    for _ in 0..1023 {
        writer.write_all(b"C").expect("write during second gate");
    }
    assert!(
        !archive_path(&path, 1).exists(),
        "failed retry must reset the gate counter"
    );
    writer.write_all(b"C").expect("write at second gate");
    writer.flush().expect("flush");
    let archived = std::fs::read(archive_path(&path, 1)).expect("archive after recovery");
    assert!(
        archived.starts_with(b"0123456789AAA"),
        "recovery must archive prior live content: {archived:?}"
    );
}

#[test]
fn size_rotating_writer_partial_write_never_splits_record_across_rotation() {
    use std::os::unix::{fs::PermissionsExt, process::CommandExt};

    const CHILD: &str = "caduceus-partial-write-test-child";
    const VERIFIED: &str = "verified partial record across rotation";

    // RLIMIT_FSIZE and SIGXFSZ affect every writer in a parallel libtest process.
    // Only the exact child may change them. An empty libtest selection also exits zero.
    if std::env::args_os().next().as_deref() != Some(std::ffi::OsStr::new(CHILD)) {
        let scratch = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .expect("partial write scratch directory");
        let exe = std::env::current_exe().expect("logging test binary");
        let output = std::process::Command::new(exe)
            .arg0(CHILD)
            .env("TMPDIR", scratch.path())
            .args([
                "--exact",
                "size_rotating_writer_partial_write_never_splits_record_across_rotation",
                "--nocapture",
            ])
            .output()
            .expect("run partial write child");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stderr.lines().any(|line| line == VERIFIED),
            "partial write child failed or did not run ({}):\n{}\n{stderr}",
            output.status,
            String::from_utf8_lossy(&output.stdout)
        );
        return;
    }

    // Tracing-appender's worker drives records through
    // `write_all`, which loops `write` until the buffer is
    // consumed. A partial `write` mid-record must suppress BOTH
    // the rotation check and the live-file resync on the next
    // call, so the record's tail can never land in a different
    // file than its head — whether the boundary move came from
    // this writer's own rotation or from a concurrent process
    // rotating the live file (overlapping ticks are supported).
    //
    // A regular-file `write` only returns short when a limit
    // caps it, so force one with `RLIMIT_FSIZE`: capping the
    // file 10 bytes past the seeded length makes the kernel
    // write the record short (10 of 16 bytes), exactly the
    // partial-write shape `write_all` then retries. A drop
    // guard restores the limit and SIGXFSZ disposition on every
    // exit path.
    struct FileSizeCap {
        saved: libc::rlimit,
        prev_handler: usize,
    }
    impl FileSizeCap {
        fn install(cur: u64) -> Self {
            let mut saved = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            assert_eq!(
                unsafe { libc::getrlimit(libc::RLIMIT_FSIZE, &mut saved) },
                0
            );
            // The default SIGXFSZ action kills the process;
            // ignore it so the capped write returns short.
            let prev_handler = unsafe { libc::signal(libc::SIGXFSZ, libc::SIG_IGN) };
            let capped = libc::rlimit {
                rlim_cur: cur,
                rlim_max: saved.rlim_max,
            };
            assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_FSIZE, &capped) }, 0);
            Self {
                saved,
                prev_handler,
            }
        }
    }
    impl Drop for FileSizeCap {
        fn drop(&mut self) {
            unsafe {
                libc::setrlimit(libc::RLIMIT_FSIZE, &self.saved);
                libc::signal(libc::SIGXFSZ, self.prev_handler);
            }
        }
    }

    let root = tempdir("rotate-partial-record");
    let path = root.join("processor.log");
    let mut writer = SizeRotatingWriter::open(&path, 32, 2).expect("open");
    let rec1 = b"{\"n\":1}\n";
    for _ in 0..3 {
        writer.write_all(rec1).expect("seed record");
    }
    // len = 24 < 32: no rotation yet. Record 2 is driven the way
    // `write_all` drives it: one `write` of the whole buffer,
    // then (after the short return) a retry with the unwritten
    // remainder. The capped first write lands 10 of 16 bytes.
    let rec2 = b"{\"n\":222222222}\n";
    let head_result = {
        let _cap = FileSizeCap::install(34);
        writer.write(rec2)
    };
    assert_eq!(
        head_result.expect("head chunk"),
        10,
        "the rlimit must force a genuinely short write"
    );
    // len = 34 >= 32 and a partial write is in flight. Another
    // process rotates the live file mid-record (rename to `.1`,
    // fresh live created). The remainder retry must finish in
    // the CURRENT handle — now the `.1` inode — without rotating
    // and without resyncing onto the fresh live path. Either
    // guard missing splits the record across the boundary.
    std::fs::rename(&path, archive_path(&path, 1)).unwrap();
    std::fs::write(&path, b"").unwrap();
    assert_eq!(
        writer.write(&rec2[10..]).expect("remainder"),
        rec2.len() - 10
    );
    let archived = std::fs::read_to_string(archive_path(&path, 1)).expect("archive");
    assert_eq!(
        archived, "{\"n\":1}\n{\"n\":1}\n{\"n\":1}\n{\"n\":222222222}\n",
        "the whole record must land in the file its head started in"
    );
    for line in archived.lines() {
        let _: serde_json::Value = serde_json::from_str(line).expect("archive line is intact JSON");
    }
    assert_eq!(
        std::fs::read_to_string(&path).expect("live"),
        "",
        "the remainder must not resync onto the fresh live file mid-record"
    );
    // Record complete: the next write resyncs onto the fresh
    // live path and appends there.
    writer
        .write_all(b"{\"n\":3}\n")
        .expect("next record resyncs");
    writer.flush().expect("flush");
    drop(writer);
    assert_eq!(std::fs::read_to_string(&path).expect("live"), "{\"n\":3}\n");
    eprintln!("{VERIFIED}");
}

#[test]
fn size_rotating_writer_failed_rotation_emits_warn_into_log() {
    // A failed rotation must leave a structured WARN
    // in processor.log itself (visible via `caduceus logs`), not
    // only the stderr line. The WARN is queued by the writer and
    // flushed after the triggering record, once per episode.
    let root = tempdir("rotate-fail-warn");
    let path = root.join("processor.log");
    // Seed past the 1024-byte rotation size so the first record
    // attempts rotation; the degraded bound (2x size) stays
    // above seed + records + WARN so both records append (L7:
    // past the bound records drop instead).
    let seed = format!("{{\"seed\":1,\"pad\":\"{}\"}}\n", "x".repeat(1024));
    std::fs::write(&path, seed.as_bytes()).unwrap();
    // Block rotation the same way the failed-rotate test does:
    // `.1` as a directory with `.2` a non-empty directory.
    std::fs::create_dir(archive_path(&path, 1)).unwrap();
    let blocked = archive_path(&path, 2);
    std::fs::create_dir(&blocked).unwrap();
    std::fs::write(blocked.join("keep"), b"x").unwrap();

    let mut writer = SizeRotatingWriter::open(&path, 1024, 2).expect("open");
    writer
        .write_all(b"{\"n\":2}\n")
        .expect("triggering record appends");
    writer
        .write_all(b"{\"n\":3}\n")
        .expect("later record appends");
    writer.flush().expect("flush");
    drop(writer);

    let live = std::fs::read_to_string(&path).expect("live");
    let lines: Vec<&str> = live.lines().collect();
    assert_eq!(lines.len(), 4, "seed + 2 records + 1 WARN: {live}");
    let parsed: Vec<serde_json::Value> = lines
        .iter()
        .map(|l| serde_json::from_str(l).expect("line is intact JSON"))
        .collect();
    assert_eq!(parsed[2]["level"], "WARN");
    assert_eq!(parsed[2]["fields"]["event"], "log_rotation_failed");
    assert!(parsed[2]["fields"]["message"]
        .as_str()
        .expect("message field")
        .contains("rotation"));
    assert_eq!(
        parsed.iter().filter(|v| v["level"] == "WARN").count(),
        1,
        "exactly one WARN per failure episode: {live}"
    );
}

#[test]
fn size_rotating_writer_open_drops_archives_above_keep_files() {
    let root = tempdir("rotate-prune-open");
    let path = root.join("processor.log");
    std::fs::write(&path, b"live").unwrap();
    for n in 1..=4 {
        std::fs::write(archive_path(&path, n), format!("a{n}")).unwrap();
    }

    let _writer = SizeRotatingWriter::open(&path, 1024, 2).expect("open");

    assert_eq!(std::fs::read(&path).unwrap(), b"live");
    assert!(archive_path(&path, 1).is_file());
    assert!(archive_path(&path, 2).is_file());
    assert!(!archive_path(&path, 3).exists());
    assert!(!archive_path(&path, 4).exists());
}

#[test]
fn size_rotating_writer_open_prunes_archives_above_gap() {
    let root = tempdir("rotate-prune-gap");
    let path = root.join("processor.log");
    std::fs::write(&path, b"live").unwrap();
    // keep=2: `.3` and `.5` exist but `.4` is missing. Pruning must
    // skip the gap instead of stopping at it and stranding `.5`.
    for n in [1, 2, 3, 5] {
        std::fs::write(archive_path(&path, n), format!("a{n}")).unwrap();
    }

    let _writer = SizeRotatingWriter::open(&path, 1024, 2).expect("open");

    assert!(archive_path(&path, 1).is_file());
    assert!(archive_path(&path, 2).is_file());
    assert!(!archive_path(&path, 3).exists());
    assert!(
        !archive_path(&path, 5).exists(),
        "archives above a missing index must still be pruned"
    );
}

#[test]
fn size_rotating_writer_disabled_keeps_existing_archives() {
    let root = tempdir("rotate-keep-when-disabled");
    let path = root.join("processor.log");
    std::fs::write(archive_path(&path, 1), b"old").unwrap();

    let _writer = SizeRotatingWriter::open(&path, 0, 0).expect("open");

    assert_eq!(std::fs::read(archive_path(&path, 1)).unwrap(), b"old");
}

#[cfg(unix)]
#[test]
fn size_rotating_writer_reopens_after_another_process_rotates() {
    let root = tempdir("rotate-stolen");
    let path = root.join("processor.log");
    let mut writer = SizeRotatingWriter::open(&path, 1024, 2).expect("open");
    writer.write_all(b"aaa").expect("seed");
    writer.flush().expect("flush");

    std::fs::rename(&path, archive_path(&path, 1)).expect("steal live file");
    std::fs::write(&path, b"").expect("new live file");

    writer
        .write_all(b"bbb")
        .expect("write follows the live path");
    writer.flush().expect("flush");
    drop(writer);

    assert_eq!(std::fs::read(&path).unwrap(), b"bbb");
    assert_eq!(std::fs::read(archive_path(&path, 1)).unwrap(), b"aaa");
}

#[test]
fn rotation_failure_bounds_writes_and_recovers() {
    let root = tempdir("rotate-degraded");
    let path = root.join("processor.log");
    // Induce rotation failure the same way the failed-rotate
    // test does: `.1` as a directory with `.2` a non-empty
    // directory, so shifting archives onto `.2` always fails.
    let blocker1 = archive_path(&path, 1);
    std::fs::create_dir(&blocker1).unwrap();
    let blocker2 = archive_path(&path, 2);
    std::fs::create_dir(&blocker2).unwrap();
    std::fs::write(blocker2.join("keep"), b"x").unwrap();

    let record = [b'x'; 100];
    let mut writer = SizeRotatingWriter::open(&path, 4096, 2).expect("open");
    // 300 records = 30,000 bytes attempted against a 4096 cap.
    for _ in 0..300 {
        writer.write_all(&record).expect("write while degraded");
    }
    writer.flush().expect("flush");
    let degraded_len = std::fs::metadata(&path).unwrap().len();
    assert!(
        degraded_len < 9000,
        "degraded writes must stay bounded near 2*4096, got {degraded_len}"
    );
    assert!(
        rotation_degraded(&path),
        "doctor-facing degraded state must read from the failed marker"
    );

    // Recovery: clear the blockers; writes past the retry gate
    // rotate successfully and restore normal operation.
    std::fs::remove_dir_all(&blocker1).unwrap();
    std::fs::remove_dir_all(&blocker2).unwrap();
    // 1-byte records: the retry gate counts writes, not bytes,
    // and small records keep the post-recovery live file under
    // the rotation size so no second rotation carries the
    // recovered marker into the archive.
    for _ in 0..1200 {
        writer.write_all(b"x").expect("write during recovery");
    }
    writer.flush().expect("flush");
    drop(writer);

    assert!(
        !rotation_degraded(&path),
        "recovered state must supersede the failed marker"
    );
    let archived = std::fs::read(archive_path(&path, 1)).expect("rotated archive");
    assert!(
        archived.len() > 4096,
        "the oversized degraded file was rotated into .1, got {} bytes",
        archived.len()
    );
    let live = std::fs::read_to_string(&path).expect("live log");
    assert!(
        live.contains("log_rotation_recovered"),
        "recovery line landed in the fresh live file: {live}"
    );
}

#[test]
fn rotation_failure_marker_lands_when_log_opens_oversized() {
    let root = tempdir("rotate-degraded-oversized");
    let path = root.join("processor.log");
    // A restarted daemon can open a live file already beyond
    // the degraded bound (2 * max_bytes): the first failing
    // rotation queues the failure marker, but every record is
    // dropped by the degraded bound. The marker must still
    // land, or doctor reads the log as healthy while records
    // are being dropped.
    std::fs::write(&path, vec![b'x'; 3000]).unwrap();
    let blocker1 = archive_path(&path, 1);
    std::fs::create_dir(&blocker1).unwrap();
    let blocker2 = archive_path(&path, 2);
    std::fs::create_dir(&blocker2).unwrap();
    std::fs::write(blocker2.join("keep"), b"x").unwrap();

    let record = [b'x'; 100];
    let mut writer = SizeRotatingWriter::open(&path, 1024, 2).expect("open");
    for _ in 0..5 {
        writer.write_all(&record).expect("write while degraded");
    }
    writer.flush().expect("flush");
    assert!(
        rotation_degraded(&path),
        "failure marker must land even when all records are dropped"
    );

    // Recovery: no stale failure marker may replay after the
    // recovered marker.
    std::fs::remove_dir_all(&blocker1).unwrap();
    std::fs::remove_dir_all(&blocker2).unwrap();
    for _ in 0..1200 {
        writer.write_all(b"x").expect("write during recovery");
    }
    writer.flush().expect("flush");
    drop(writer);
    assert!(
        !rotation_degraded(&path),
        "recovered marker must stay the newest after recovery"
    );
}

#[test]
fn rotation_degraded_tail_scan_reads_newest_marker() {
    let root = tempdir("rotate-degraded-scan");
    let path = root.join("processor.log");

    assert!(!rotation_degraded(&path), "missing log is not degraded");

    let failed = "{\"event\":\"log_rotation_failed\"}\n";
    let recovered = "{\"event\":\"log_rotation_recovered\",\"dropped_records\":3}\n";
    std::fs::write(&path, failed).unwrap();
    assert!(rotation_degraded(&path), "failed marker alone is degraded");

    std::fs::write(&path, recovered).unwrap();
    assert!(
        !rotation_degraded(&path),
        "recovered marker clears degraded"
    );

    // Markers separated by more than one scan chunk: the newest
    // marker (at the end) decides, whichever it is.
    let filler = "x".repeat(200 * 1024);
    std::fs::write(&path, format!("{recovered}{filler}{failed}")).unwrap();
    assert!(
        rotation_degraded(&path),
        "trailing failed marker after a chunk of filler is degraded"
    );

    std::fs::write(&path, format!("{failed}{filler}{recovered}")).unwrap();
    assert!(
        !rotation_degraded(&path),
        "trailing recovered marker supersedes an old failure"
    );
}
