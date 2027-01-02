//! These tests use `Config::load_with_context()` for deterministic control
//! over the environment, and serial_test for the few tests that need
//! the real `Config::load()` path.
//!

use crate::fixtures;
use caduceus::config::{Config, RawEnv, ReviewEngine, SetupAction};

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

#[serial_test::serial]
#[test]
fn load_with_context_explicit_env_authoritative() {
    let root = tempdir("ac01-explicit");
    let explicit = root.join("config.yaml");
    write(
        &explicit,
        r#"
        poll_interval_seconds: 111
        sandbox:
          image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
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
    assert_eq!(cfg.poll_interval_seconds, 111);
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

#[serial_test::serial]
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
    // No host worker command exists any more: not applicable.
    assert_eq!(
        readiness.get("worker").map(String::as_str),
        Some("not-applicable")
    );
    assert_eq!(
        readiness.get("provider").map(String::as_str),
        Some("not-applicable")
    );
}

#[serial_test::serial]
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
        // The generated template carries the default `in_process`
        // review block and no active sandbox block; the OCI form is
        // documented commented out for `review.engine: oci`.
        assert!(
            content.contains("review:"),
            "config should contain a review: block"
        );
        assert!(
            content.contains("engine: in_process"),
            "config should default to the in_process engine"
        );
        assert!(
            !content.contains("0000000000000000000000000000000000000000000000000000000000000000"),
            "config must not carry a placeholder sandbox digest"
        );
        for deleted in [
            "worker_command",
            "executor_mode",
            "reduced_containment_acknowledged",
        ] {
            assert!(
                !content.contains(deleted),
                "generated config must not mention deleted key {deleted}"
            );
        }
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
        assert!(loaded.sandbox.is_none());
        let review = loaded.review.expect("generated config enables review");
        assert_eq!(review.engine, ReviewEngine::InProcess);
    });
}

#[serial_test::serial]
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

#[serial_test::serial]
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

#[serial_test::serial]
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

#[serial_test::serial]
#[test]
fn setup_config_interrupt_before_rename_is_retryable() {
    with_env(&[("CADUCEUS_CONFIG", None)], || {
        let root = tempdir("ac08-retry");
        let config_dir = root.join("config");
        std::fs::create_dir_all(&config_dir).expect("create config dir");

        // Simulate a leftover .tmp file from a previous interrupted run
        let tmp_path = config_dir.join("config.yaml.tmp");
        write(&tmp_path, "leftover garbage\n");

        // First run succeeds atomically via a unique temp file without
        // colliding with or removing unrelated leftover files.
        let report = caduceus::config::setup_config(&config_dir, false)
            .expect("first setup_config succeeds despite leftover tmp");
        assert_eq!(report.action, SetupAction::Created, "should be Created");
        assert!(report.path.is_file(), "config file should exist");

        // No extra temp files created by atomic_write_0600 remain.
        let extras: Vec<_> = std::fs::read_dir(&config_dir)
            .expect("read config_dir")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name != "config.yaml" && name != "config.yaml.tmp")
            .collect();
        assert!(extras.is_empty(), "unexpected leftover files: {extras:?}");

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

#[serial_test::serial]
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

#[serial_test::serial]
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
fn status_schema_version_is_1_0_0() {
    assert_eq!(
        caduceus::status::STATUS_SCHEMA_VERSION,
        "1.0.0",
        "clean-slate status schema is 1.0.0"
    );
}

#[cfg(unix)]
#[serial_test::serial]
#[test]
fn setup_config_atomic_0600_does_not_follow_fixed_tmp_symlink() {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let dir = tempdir("setup-atomic-0600");
    let config_dir = dir.join("cfg");
    std::fs::create_dir_all(&config_dir).expect("mkdir cfg");
    let victim = dir.join("victim.txt");
    std::fs::write(&victim, "untouched").expect("write victim");
    // Pre-plant a symlink at the former fixed temp name `config.yaml.tmp`.
    symlink(&victim, config_dir.join("config.yaml.tmp")).expect("plant symlink");

    let report = with_env(&[("CADUCEUS_CONFIG", None)], || {
        caduceus::config::setup_config(&config_dir, false).expect("setup_config succeeds")
    });
    assert_eq!(report.action, caduceus::config::SetupAction::Created);
    assert_eq!(
        std::fs::read_to_string(&victim).expect("read victim"),
        "untouched",
        "setup_config must not follow or truncate pre-planted config.yaml.tmp symlink"
    );
    let mode = std::fs::metadata(&report.path)
        .expect("stat config.yaml")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600, "created config.yaml must have mode 0600");
}

#[test]
fn oci_engine_env_filter_strips_secrets_and_preserves_podman_vars() {
    use caduceus::executor::oci_engine::is_scrubbed_engine_env_name;
    use std::ffi::OsStr;

    for secret in [
        "GITHUB_TOKEN",
        "GH_TOKEN",
        "CADUCEUS_GITHUB_TOKEN",
        "CADUCEUS_LLM_API_KEY",
        "CADUCEUS_WORKER_LLM_API_KEY",
        "CADUCEUS_GITHUB_APP_PRIVATE_KEY",
        "AWS_SECRET_ACCESS_KEY",
        "DATABASE_PASSWORD",
    ] {
        assert!(
            is_scrubbed_engine_env_name(OsStr::new(secret)),
            "daemon secret {secret} must be scrubbed from OCI engine CLI env"
        );
    }
    for keep in [
        "PATH",
        "HOME",
        "USER",
        "XDG_RUNTIME_DIR",
        "DBUS_SESSION_BUS_ADDRESS",
        "CONTAINERS_CONF",
        "DOCKER_HOST",
        "TMPDIR",
    ] {
        assert!(
            !is_scrubbed_engine_env_name(OsStr::new(keep)),
            "rootless Podman/Docker var {keep} must be preserved"
        );
    }
}
