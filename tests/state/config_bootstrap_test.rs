//! These tests use `Config::load_with_context()` for deterministic control
//! over the environment, and serial_test for the few tests that need
//! the real `Config::load()` path.
//!

use caduceus::config::{Config, RawEnv, SetupAction};
#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::tempdir;
use std::sync::Mutex;

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn write(path: &std::path::Path, body: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("mkdir parent");
    }
    std::fs::write(path, body).expect("write config");
}

/// Run *f* with CADUCEUS_CONFIG and CADUCEUS_DRY_RUN set for the
/// duration of the call. The original env state is restored on exit.
fn with_env<F, R>(vars: &[(&str, Option<&str>)], f: F) -> R
where
    F: FnOnce() -> R,
{
    let _guard = ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let prior: Vec<(String, Option<std::ffi::OsString>)> = vars
        .iter()
        .map(|(k, _)| (k.to_string(), std::env::var_os(k)))
        .collect();
    for (k, v) in vars {
        match v {
            Some(val) => std::env::set_var(k, val),
            None => std::env::remove_var(k),
        }
    }
    let result = f();
    for (k, v) in prior {
        match v {
            Some(val) => std::env::set_var(&k, val),
            None => std::env::remove_var(&k),
        }
    }
    result
}

#[test]
fn load_with_context_explicit_env_authoritative() {
    let root = tempdir("ac01-explicit");
    let explicit = root.join("config.yaml");
    write(
        &explicit,
        r#"
        worker_command: ["python3", "/from/explicit.py"]
        reduced_containment_acknowledged: true
        "#,
    );
    let env = RawEnv {
        caduceus_config: Some(explicit.to_string_lossy().to_string()),
        caduceus_dry_run: None,
        ..RawEnv::default()
    };
    let cfg = with_env(
        &[("CADUCEUS_GITHUB_TOKEN", Some("test-token-stub"))],
        || Config::load_with_context(&env).expect("explicit path wins"),
    );
    assert_eq!(
        cfg.worker_command.get(1).map(String::as_str),
        Some("/from/explicit.py")
    );
}

#[test]
fn load_with_context_explicit_missing_is_hard_error() {
    let root = tempdir("ac01-missing");
    let missing = root.join("does-not-exist.yaml");
    let env = RawEnv {
        caduceus_config: Some(missing.to_string_lossy().to_string()),
        caduceus_dry_run: None,
        ..RawEnv::default()
    };
    let err = Config::load_with_context(&env).expect_err("missing $CADUCEUS_CONFIG must fail");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("$CADUCEUS_CONFIG points at") && msg.contains("missing"),
        "got: {msg}"
    );
}

#[test]
fn setup_config_rejects_when_caduceus_config_set() {
    let root = tempdir("ac01-setup-reject");
    let config_dir = root.join("config");
    std::fs::create_dir_all(&config_dir).expect("create config dir");

    let result = with_env(&[("CADUCEUS_CONFIG", Some("/tmp/irrelevant.yaml"))], || {
        caduceus::config::setup_config(&config_dir, false)
    });
    let err = result.expect_err("setup_config must reject when CADUCEUS_CONFIG is set");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("refusing to generate config when CADUCEUS_CONFIG"),
        "got: {msg}"
    );
}

#[test]
fn readiness_diagnostics_populated() {
    let root = tempdir("ac05-readiness");
    let state_dir = root.join("state");
    std::fs::create_dir_all(&state_dir).expect("create state dir");

    let (report, _) =
        caduceus::status::build_report(&state_dir, "json").expect("build report with readiness");
    let readiness = report.readiness.expect("readiness should be Some");
    assert!(readiness.contains_key("worker"), "worker key missing");
    assert!(readiness.contains_key("provider"), "provider key missing");
    // No worker script argument configured: probe not applicable.
    assert_eq!(
        readiness.get("worker").map(String::as_str),
        Some("not-applicable")
    );
    assert_eq!(
        readiness.get("provider").map(String::as_str),
        Some("not-applicable")
    );
}

#[test]
fn readiness_diagnostics_worker_arg_present_and_missing() {
    let root = tempdir("ac05-readiness-present");
    let state_dir = root.join("caduceus-state");
    std::fs::create_dir_all(&state_dir).expect("create state dir");

    // Any worker script path probes the same way (P6-1/L7) —
    // deliberately not the old privileged bridge filename.
    let script = root.join("my-worker.py");
    write(&script, "#!/usr/bin/env python3\n");

    let (report, _) = caduceus::status::build_report_with_worker_arg(
        &state_dir,
        "json",
        Some(script.to_str().expect("script path utf8")),
    )
    .expect("build report with readiness");
    let readiness = report.readiness.expect("readiness should be Some");
    assert_eq!(readiness.get("worker").map(String::as_str), Some("present"));

    let missing = root.join("no-such-worker.py");
    let (report, _) = caduceus::status::build_report_with_worker_arg(
        &state_dir,
        "json",
        Some(missing.to_str().expect("missing path utf8")),
    )
    .expect("build report with readiness");
    let readiness = report.readiness.expect("readiness should be Some");
    assert_eq!(readiness.get("worker").map(String::as_str), Some("missing"));
}

#[test]
fn setup_config_creates_mode_0600() {
    with_env(&[("CADUCEUS_CONFIG", None)], || {
        let root = tempdir("ac06-create");
        let config_dir = root.join("config");
        std::fs::create_dir_all(&config_dir).expect("create config dir");

        let report = caduceus::config::setup_config(&config_dir, false)
            .expect("setup_config creates config");
        assert_eq!(report.action, SetupAction::Created, "should be Created");
        assert!(report.path.is_file(), "config file should exist");

        // Verify mode via permissions
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = std::fs::metadata(&report.path).expect("metadata");
            let mode = meta.permissions().mode() & 0o777;
            // Mode should be 0o600 (or narrower if umask affected it)
            assert!(mode <= 0o600, "mode should be <= 0o600, got: {mode:o}");
        }

        // Verify the file has valid YAML with caduceus config keys
        let content = std::fs::read_to_string(&report.path).expect("read config");
        assert!(
            content.contains("poll_interval_seconds"),
            "config should contain poll_interval_seconds"
        );
        assert!(
            content.contains("worker_command"),
            "config should contain worker_command"
        );
        // The generated template is an explicit TrustedHost config and
        // omits the optional `sandbox:` section entirely.
        assert!(
            content.contains("executor_mode: trusted_host"),
            "config should contain executor_mode: trusted_host"
        );
        assert!(
            content.contains("reduced_containment_acknowledged: true"),
            "config should contain reduced_containment_acknowledged: true"
        );
        assert!(
            !content.contains("sandbox:"),
            "config must not emit a sandbox: section"
        );
        // The first run creates a standalone file (no wrapper)
        assert!(
            !content.contains("caduceus:"),
            "standalone config should not have a caduceus: section wrapper"
        );
        // The generated body must remain loadable: parse it through
        // serde_yaml → RawConfig → Config::from_raw so the template can
        // never silently regress to an unloadable shape.
        let raw: caduceus::config::RawConfig =
            serde_yaml::from_str(&content).expect("generated config parses as RawConfig");
        let loaded = caduceus::config::Config::from_raw(
            raw,
            &caduceus::config::LoadContext {
                env: caduceus::config::RawEnv::default(),
            },
        )
        .expect("generated config must load through Config::from_raw");
        assert_eq!(
            loaded.executor_mode,
            caduceus::executor::ExecutorKind::TrustedHost
        );
        assert!(loaded.reduced_containment_acknowledged);
        assert!(loaded.sandbox.is_none());
    });
}

#[test]
fn setup_config_creates_missing_config_dir() {
    with_env(&[("CADUCEUS_CONFIG", None)], || {
        let root = tempdir("ac06-create-missing-dir");
        // Deliberately do NOT create config_dir: a fresh standalone
        // install has no ~/.config/caduceus yet.
        let config_dir = root.join("config");
        assert!(!config_dir.exists(), "precondition: config dir absent");

        let report = caduceus::config::setup_config(&config_dir, false)
            .expect("setup_config creates missing config dir");
        assert_eq!(report.action, SetupAction::Created, "should be Created");
        assert!(config_dir.is_dir(), "config dir should now exist");
        assert!(report.path.is_file(), "config file should exist");
    });
}

#[test]
fn setup_config_dry_run_does_not_write() {
    with_env(&[("CADUCEUS_CONFIG", None)], || {
        let root = tempdir("ac06-dry-run");
        let config_dir = root.join("config");
        std::fs::create_dir_all(&config_dir).expect("create config dir");

        let report =
            caduceus::config::setup_config(&config_dir, true).expect("setup_config dry-run");
        assert_eq!(report.action, SetupAction::Skipped, "should be Skipped");
        // The file should NOT exist after a dry-run
        assert!(
            !report.path.is_file(),
            "config file should not exist after dry-run"
        );
    });
}

#[test]
fn setup_config_preserves_existing_mode_and_yaml() {
    with_env(&[("CADUCEUS_CONFIG", None)], || {
        let root = tempdir("ac07-preserve");
        let config_dir = root.join("config");
        std::fs::create_dir_all(&config_dir).expect("create config dir");

        // Create an existing config with a known mode
        let config_path = config_dir.join("config.yaml");
        write(
            &config_path,
            r#"
            model:
              default: other-model
            "#,
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&config_path, std::fs::Permissions::from_mode(0o640))
                .expect("set mode 0640");
        }

        let report = caduceus::config::setup_config(&config_dir, false)
            .expect("setup_config leaves existing file alone");
        assert_eq!(report.action, SetupAction::Skipped, "should be Skipped");

        // Verify the file is unchanged
        let content = std::fs::read_to_string(&report.path).expect("read config");
        assert!(
            content.contains("other-model"),
            "existing config should be preserved verbatim"
        );
        assert!(
            !content.contains("poll_interval_seconds"),
            "existing config should not gain generated keys"
        );

        // Verify mode was preserved (not widened above 0600)
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = std::fs::metadata(&report.path).expect("metadata");
            let mode = meta.permissions().mode() & 0o777;
            assert!(mode <= 0o640, "mode should be <= 0o640, got: {mode:o}");
        }
    });
}

#[test]
fn setup_config_interrupt_before_rename_is_retryable() {
    with_env(&[("CADUCEUS_CONFIG", None)], || {
        let root = tempdir("ac08-retry");
        let config_dir = root.join("config");
        std::fs::create_dir_all(&config_dir).expect("create config dir");

        // Simulate a leftover .tmp file from a previous interrupted run
        let tmp_path = config_dir.join("config.yaml.tmp");
        write(&tmp_path, "leftover garbage\n");

        // First run should succeed and clean up the tmp file
        let report = caduceus::config::setup_config(&config_dir, false)
            .expect("first setup_config succeeds despite leftover tmp");
        assert_eq!(report.action, SetupAction::Created, "should be Created");
        assert!(report.path.is_file(), "config file should exist");

        // The tmp file should be gone
        assert!(!tmp_path.is_file(), "leftover tmp file should be removed");

        // Second run should succeed (idempotent)
        let report2 = caduceus::config::setup_config(&config_dir, false)
            .expect("second setup_config succeeds");
        assert_eq!(
            report2.action,
            SetupAction::Skipped,
            "second run should Skip the existing file"
        );
        assert!(report2.path.is_file(), "config file should still exist");
    });
}

#[test]
fn no_stubs_or_dev_notes_in_production_paths() {
    // Check that Config::load() no longer returns the stub error
    // by using a known-absent configuration scenario.
    let root = tempdir("ac09-no-stubs");
    let missing = root.join("does-not-exist.yaml");

    // Use load_with_context to verify it doesn't hit the old stub
    let env = RawEnv {
        caduceus_config: Some(missing.to_string_lossy().to_string()),
        caduceus_dry_run: None,
        ..RawEnv::default()
    };
    let err = Config::load_with_context(&env).expect_err("should fail with no sources");
    let msg = format!("{err:?}");
    // Must NOT be the old stub message
    assert!(
        !msg.contains("Task 1.3"),
        "should not contain Task 1.3 stub reference: {msg}"
    );
    assert!(
        msg.contains("missing"),
        "should name the missing explicit config, got: {msg}"
    );
}

// RawEnv::from_process_env

#[test]
fn raw_env_from_process_env_captures_vars() {
    let result = with_env(
        &[
            ("CADUCEUS_CONFIG", Some("/tmp/test-config.yaml")),
            ("CADUCEUS_DRY_RUN", Some("1")),
        ],
        RawEnv::from_process_env,
    );
    assert_eq!(
        result.caduceus_config.as_deref(),
        Some("/tmp/test-config.yaml")
    );
    assert_eq!(result.caduceus_dry_run.as_deref(), Some("1"));
}

#[test]
fn raw_env_from_process_env_handles_unset_vars() {
    let result = with_env(
        &[("CADUCEUS_CONFIG", None), ("CADUCEUS_DRY_RUN", None)],
        RawEnv::from_process_env,
    );
    assert!(result.caduceus_config.is_none());
    assert!(result.caduceus_dry_run.is_none());
}

// StatusReport: schema version bump

#[test]
fn status_schema_version_bumped_to_7_11_0() {
    // 7.11.0 (P6-3b, #958) removes the issue-queue sections
    // (phases / next head / blocked issues) from
    // `caduceus status` output as the queue store is deleted.
    // (7.10.0 retired the readiness `bridge`/`harness` keys in
    // favour of `worker` for `caduceus status --json` consumers.)
    assert_eq!(
        caduceus::status::STATUS_SCHEMA_VERSION,
        "7.11.0",
        "schema version should be 7.11.0 without the queue sections"
    );
}
