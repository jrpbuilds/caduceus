//! These tests use the public `Config::load_with_paths` entry point
//! (env, standalone) so they can pin every precedence case
//! without mutating the host process environment beyond the
//! ``CADUCEUS_DRY_RUN`` variable (serialised under ``ENV_LOCK``).

use caduceus::config::Config;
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

/// Run *f* with ``CADUCEUS_DRY_RUN`` either set or cleared for the
/// duration of the call. The original env state is restored on exit.
fn with_dry_run<F, R>(value: Option<&str>, f: F) -> R
where
    F: FnOnce() -> R,
{
    let _guard = ENV_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let prior = std::env::var_os("CADUCEUS_DRY_RUN");
    match value {
        Some(v) => std::env::set_var("CADUCEUS_DRY_RUN", v),
        None => std::env::remove_var("CADUCEUS_DRY_RUN"),
    }
    let result = f();
    match prior {
        Some(v) => std::env::set_var("CADUCEUS_DRY_RUN", v),
        None => std::env::remove_var("CADUCEUS_DRY_RUN"),
    }
    result
}

fn assert_invalid_dry_run(value: &str) {
    let mut cfg = Config::test_defaults(&tempdir("invalid-dry-run"));
    let err = cfg
        .apply_dry_run_env(value)
        .expect_err("invalid dry-run value must fail");
    let msg = format!("{err:?}");
    assert!(msg.contains("CADUCEUS_DRY_RUN"), "got: {msg}");
}

// Precedence

#[test]
#[serial_test::serial]
fn explicit_env_file_wins_over_standalone() {
    let root = tempdir("explicit-wins");
    let explicit = root.join("explicit.yaml");
    write(
        &explicit,
        r#"
        poll_interval_seconds: 111
        dry_run: false
        sandbox:
          image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
        "#,
    );
    let standalone = root.join("standalone.yaml");
    write(
        &standalone,
        r#"
        poll_interval_seconds: 222
        sandbox:
          image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
        "#,
    );
    let cfg = with_dry_run(None, || {
        Config::load_with_paths(Some(&explicit), Some(&standalone)).expect("explicit file wins")
    });
    assert_eq!(cfg.poll_interval_seconds, 111);
}

#[test]
#[serial_test::serial]
fn standalone_used_when_explicit_unset() {
    let root = tempdir("standalone-only");
    let standalone = root.join("standalone.yaml");
    write(
        &standalone,
        r#"
        poll_interval_seconds: 222
        sandbox:
          image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
        "#,
    );
    let cfg = with_dry_run(None, || {
        Config::load_with_paths(None, Some(&standalone))
            .expect("standalone used when explicit env is unset")
    });
    assert_eq!(cfg.poll_interval_seconds, 222);
}

// Explicit env errors

#[test]
#[serial_test::serial]
fn explicit_missing_env_path_is_a_hard_error() {
    let root = tempdir("explicit-missing");
    let missing = root.join("does-not-exist.yaml");
    let err = with_dry_run(None, || {
        Config::load_with_paths(Some(&missing), None)
            .expect_err("missing $CADUCEUS_CONFIG must fail")
    });
    let msg = format!("{err:?}");
    assert!(
        msg.contains("$CADUCEUS_CONFIG points at") && msg.contains("missing"),
        "got: {msg}"
    );
}

#[test]
#[serial_test::serial]
fn explicit_env_malformed_yaml_is_a_hard_error() {
    let root = tempdir("explicit-malformed");
    let explicit = root.join("bad.yaml");
    write(
        &explicit,
        r#"
        poll_interval_seconds: ["python3",
        missing_close_bracket: oops
        "#,
    );
    let err = with_dry_run(None, || {
        Config::load_with_paths(Some(&explicit), None)
            .expect_err("malformed explicit YAML must fail")
    });
    let msg = format!("{err:?}");
    assert!(
        msg.contains("failed to parse") && msg.contains("bad.yaml"),
        "got: {msg}"
    );
}

// Flat-file section reads

#[test]
fn read_config_section_flat_file_returns_root_mapping() {
    let root = tempdir("read-config-section-flat");
    let path = root.join("config.yaml");
    write(
        &path,
        "poll_interval_seconds: 90\nwatched_repos: [\"acme/app\"]\n",
    );
    let section = caduceus::config::load::read_config_section(&path)
        .expect("flat file yields the root mapping");
    assert_eq!(section["poll_interval_seconds"], 90);
    assert_eq!(section["watched_repos"][0], "acme/app");
}

#[test]
fn read_config_section_does_not_unwrap_caduceus_key() {
    let root = tempdir("read-config-section-no-unwrap");
    let path = root.join("config.yaml");
    write(&path, "caduceus:\n  poll_interval_seconds: 90\n");
    let section = caduceus::config::load::read_config_section(&path)
        .expect("root mapping is returned verbatim without unwrapping");
    assert!(section.get("caduceus").is_some());
    assert!(section.get("poll_interval_seconds").is_none());
}

#[test]
fn read_config_section_rejects_non_mapping_root() {
    let root = tempdir("read-config-section-non-mapping");
    let path = root.join("config.yaml");
    write(&path, "- not\n- a\n- mapping\n");
    let err =
        caduceus::config::load::read_config_section(&path).expect_err("non-mapping root must fail");
    assert!(
        err.to_string().contains("expected a YAML mapping"),
        "got: {err}"
    );
}

// CADUCEUS_DRY_RUN truth table

#[test]
#[serial_test::serial]
fn dry_run_truth_table() {
    let root = tempdir("dry-run-table");
    let standalone = root.join("standalone.yaml");
    write(
        &standalone,
        r#"
        dry_run: false
        sandbox:
          image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
        "#,
    );

    let cases: &[(&str, bool)] = &[
        ("1", true),
        ("true", true),
        ("TRUE", true),
        ("yes", true),
        ("Yes", true),
        ("0", false),
        ("false", false),
        ("FALSE", false),
        ("no", false),
        ("No", false),
    ];

    for (raw, expected) in cases {
        let cfg = with_dry_run(Some(raw), || {
            Config::load_with_paths(None, Some(&standalone)).expect("dry-run truth table parses")
        });
        assert_eq!(
            cfg.dry_run, *expected,
            "dry-run for {raw:?} should be {expected}"
        );
    }
}

#[test]
#[serial_test::serial]
fn dry_run_yaml_value_overridden_by_env_when_truthy() {
    let root = tempdir("dry-run-override-truthy");
    let standalone = root.join("standalone.yaml");
    write(
        &standalone,
        r#"
        dry_run: false
        sandbox:
          image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
        "#,
    );
    let cfg = with_dry_run(Some("yes"), || {
        Config::load_with_paths(None, Some(&standalone)).expect("dry-run env override parses")
    });
    assert!(cfg.dry_run);
}

#[test]
#[serial_test::serial]
fn dry_run_yaml_truthy_overridden_by_env_when_falsy() {
    let root = tempdir("dry-run-override-falsy");
    let standalone = root.join("standalone.yaml");
    write(
        &standalone,
        r#"
        dry_run: true
        sandbox:
          image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
        "#,
    );
    let cfg = with_dry_run(Some("no"), || {
        Config::load_with_paths(None, Some(&standalone)).expect("dry-run env override parses")
    });
    assert!(!cfg.dry_run);
}

#[test]
#[serial_test::serial]
fn dry_run_yaml_value_kept_when_env_unset() {
    let root = tempdir("dry-run-yaml");
    let standalone = root.join("standalone.yaml");
    write(
        &standalone,
        r#"
        dry_run: true
        sandbox:
          image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
        "#,
    );
    let cfg = with_dry_run(None, || {
        Config::load_with_paths(None, Some(&standalone)).expect("dry-run env unset parses")
    });
    assert!(cfg.dry_run);
}

#[test]
#[serial_test::serial]
fn dry_run_invalid_value_is_rejected() {
    let _guard = ENV_LOCK.lock().expect("env lock poisoned");
    for value in ["maybe", "2", "true1", "", "   "] {
        assert_invalid_dry_run(value);
    }
}

// Path semantics

#[test]
#[serial_test::serial]
fn non_unicode_yaml_bytes_are_rejected_with_clear_error() {
    // The contract mandates Unicode YAML parsing for env-derived
    // paths. Write a file containing a UTF-8 invalid byte so the
    // YAML parser surfaces a clear error to the operator.
    let root = tempdir("non-unicode-env");
    let explicit = root.join("with-binary.yaml");
    std::fs::create_dir_all(explicit.parent().unwrap()).unwrap();
    std::fs::write(&explicit, b"poll_interval_seconds: 1\n\xffbinary: 1\n")
        .expect("write binary yaml");
    let err = with_dry_run(None, || {
        Config::load_with_paths(Some(&explicit), None)
            .expect_err("non-Unicode YAML must be rejected")
    });
    let msg = format!("{err:?}");
    // A YAML parse error or a UTF-8 decode failure is acceptable;
    // both surface a config-shaped error to the operator.
    assert!(msg.contains("Config"), "got: {msg}");
}

#[test]
#[serial_test::serial]
fn paths_with_spaces_round_trip_cleanly() {
    let root = tempdir("path-with-spaces");
    let spaced = root.join("dir with spaces").join("config.yaml");
    write(
        &spaced,
        r#"
        poll_interval_seconds: 333
        sandbox:
          image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
        "#,
    );
    let cfg = with_dry_run(None, || {
        Config::load_with_paths(None, Some(&spaced)).expect("paths with spaces parse cleanly")
    });
    assert_eq!(cfg.poll_interval_seconds, 333);
}

#[test]
#[serial_test::serial]
fn standalone_only_loads() {
    let root = tempdir("standalone-only-loads");
    let standalone = root.join("standalone.yaml");
    write(
        &standalone,
        r#"
        poll_interval_seconds: 222
        sandbox:
          image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
        "#,
    );
    let cfg = with_dry_run(None, || {
        Config::load_with_paths(None, Some(&standalone)).expect("standalone loads")
    });
    assert_eq!(cfg.poll_interval_seconds, 222);
}

#[test]
#[serial_test::serial]
fn no_sources_at_all_is_an_error() {
    let err = with_dry_run(None, || {
        Config::load_with_paths(None, None).expect_err("no sources must error")
    });
    let msg = format!("{err:?}");
    assert!(
        msg.contains("no configuration source") || msg.contains("no configuration source provided"),
        "got: {msg}"
    );
}

#[test]
#[serial_test::serial]
fn load_from_supports_standalone_shape() {
    let root = tempdir("load-from");
    let standalone = root.join("standalone.yaml");
    write(
        &standalone,
        r#"
        poll_interval_seconds: 222
        sandbox:
          image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
        "#,
    );
    let cfg = Config::load_from(&standalone).expect("load_from parses standalone");
    assert_eq!(cfg.poll_interval_seconds, 222);
}

#[test]
#[serial_test::serial]
fn load_from_rejects_wrapped_shape() {
    let root = tempdir("load-from-wrapped");
    let cfg_file = root.join("config.yaml");
    write(
        &cfg_file,
        r#"
        caduceus:
          poll_interval_seconds: 444
          sandbox:
            image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
        "#,
    );
    let err = Config::load_from(&cfg_file).expect_err("wrapped shape must hard-fail");
    let msg = format!("{err}");
    assert!(
        msg.contains("unknown field") && msg.contains("caduceus"),
        "got: {msg}"
    );
}
