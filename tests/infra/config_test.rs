//! Configuration resolution tests for daemon-level knobs.

use std::path::PathBuf;

use caduceus::config::{Config, LoadContext, RawConfig, RawSandboxConfig};

#[test]
fn worktree_gc_defaults_are_one_day_and_enabled() {
    let cfg = Config::test_defaults(PathBuf::from("/tmp/caduceus-test").as_path());
    assert_eq!(cfg.worktree_gc_older_than_days, 1);
    assert!(!cfg.worktree_gc_disabled);
}

#[test]
fn worktree_gc_explicit_values_resolve() {
    let raw = RawConfig {
        worktree_gc_older_than_days: Some(7),
        worktree_gc_disabled: Some(true),
        sandbox: Some(RawSandboxConfig {
            image: Some("caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let cfg = Config::from_raw(raw, &LoadContext::default()).expect("config");
    assert_eq!(cfg.worktree_gc_older_than_days, 7);
    assert!(cfg.worktree_gc_disabled);
}

#[test]
fn worktree_gc_zero_threshold_is_rejected() {
    let raw = RawConfig {
        worktree_gc_older_than_days: Some(0),
        ..Default::default()
    };
    let err = Config::from_raw(raw, &LoadContext::default()).expect_err("zero must fail");
    let msg = format!("{err}");
    assert!(
        msg.contains("worktree_gc_older_than_days must be > 0"),
        "unexpected error: {msg}"
    );
}

#[test]
fn worktree_gc_explicit_defaults_match_test_defaults() {
    let raw = RawConfig {
        worktree_gc_older_than_days: Some(1),
        worktree_gc_disabled: Some(false),
        sandbox: Some(RawSandboxConfig {
            image: Some("caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let from_raw = Config::from_raw(raw, &LoadContext::default()).expect("config");
    let defaults = Config::test_defaults(PathBuf::from("/tmp/caduceus-test").as_path());
    assert_eq!(
        from_raw.worktree_gc_older_than_days,
        defaults.worktree_gc_older_than_days
    );
    assert_eq!(from_raw.worktree_gc_disabled, defaults.worktree_gc_disabled);
}

#[test]
fn removed_attic_keys_rejected_as_unknown_fields() {
    for (yaml, key) in [
        ("archive_on_retry: false\n", "archive_on_retry"),
        ("archive_on_retry:\n", "archive_on_retry"),
        ("attic_retention_days: 30\n", "attic_retention_days"),
        ("attic_retention_days: 0\n", "attic_retention_days"),
    ] {
        let err = serde_yaml::from_str::<RawConfig>(yaml)
            .expect_err("removed attic key must fail serde deserialization");
        let msg = err.to_string();
        assert!(msg.contains("unknown field"), "got: {msg}");
        assert!(msg.contains(key), "got: {msg}");
    }
}

#[test]
fn review_history_retention_defaults_to_ninety_days() {
    let defaults = Config::test_defaults(PathBuf::from("/tmp/caduceus-test").as_path());
    assert_eq!(defaults.review_history_retention_days, 90);
}

#[test]
fn review_history_retention_explicit_value_resolves() {
    let raw = RawConfig {
        review_history_retention_days: Some(45),
        sandbox: Some(RawSandboxConfig {
            image: Some("caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let cfg = Config::from_raw(raw, &LoadContext::default()).expect("config");
    assert_eq!(cfg.review_history_retention_days, 45);
}

#[test]
fn review_history_zero_retention_is_rejected() {
    let raw = RawConfig {
        review_history_retention_days: Some(0),
        ..Default::default()
    };
    let err = Config::from_raw(raw, &LoadContext::default()).expect_err("zero must fail");
    let msg = format!("{err}");
    assert!(
        msg.contains("review_history_retention_days must be > 0"),
        "unexpected error: {msg}"
    );
}

#[test]
fn removed_git_author_keys_rejected_as_unknown_fields() {
    for (yaml, key) in [
        ("git_author_name: Ops Bot\n", "git_author_name"),
        ("git_author_email: ops@example.com\n", "git_author_email"),
    ] {
        let err = serde_yaml::from_str::<RawConfig>(yaml)
            .expect_err("removed git_author key must fail serde deserialization");
        let msg = err.to_string();
        assert!(msg.contains("unknown field"), "got: {msg}");
        assert!(msg.contains(key), "got: {msg}");
    }
}

#[test]
fn circuit_zero_failure_threshold_is_rejected() {
    let raw = RawConfig {
        circuit_failure_threshold: Some(0),
        ..Default::default()
    };
    let err = Config::from_raw(raw, &LoadContext::default()).expect_err("zero must fail");
    let msg = format!("{err}");
    assert!(
        msg.contains("circuit_failure_threshold must be > 0"),
        "unexpected error: {msg}"
    );
}

#[test]
fn circuit_empty_backoff_seconds_is_rejected() {
    let raw = RawConfig {
        circuit_backoff_seconds: Some(vec![]),
        ..Default::default()
    };
    let err = Config::from_raw(raw, &LoadContext::default()).expect_err("empty must fail");
    let msg = format!("{err}");
    assert!(
        msg.contains("circuit_backoff_seconds must not be empty"),
        "unexpected error: {msg}"
    );
}

#[test]
fn circuit_zero_open_interval_is_rejected() {
    let raw = RawConfig {
        circuit_open_interval_seconds: Some(0),
        ..Default::default()
    };
    let err = Config::from_raw(raw, &LoadContext::default()).expect_err("zero must fail");
    let msg = format!("{err}");
    assert!(
        msg.contains("circuit_open_interval_seconds must be > 0"),
        "unexpected error: {msg}"
    );
}

#[test]
fn circuit_zero_max_degraded_is_rejected() {
    let raw = RawConfig {
        circuit_max_degraded_seconds: Some(0),
        ..Default::default()
    };
    let err = Config::from_raw(raw, &LoadContext::default()).expect_err("zero must fail");
    let msg = format!("{err}");
    assert!(
        msg.contains("circuit_max_degraded_seconds must be > 0"),
        "unexpected error: {msg}"
    );
}

#[test]
fn circuit_explicit_values_resolve_and_defaults_load() {
    let raw = RawConfig {
        circuit_failure_threshold: Some(5),
        circuit_backoff_seconds: Some(vec![10, 20]),
        circuit_open_interval_seconds: Some(60),
        circuit_max_degraded_seconds: Some(120),
        sandbox: Some(RawSandboxConfig {
            image: Some("caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let cfg = Config::from_raw(raw, &LoadContext::default()).expect("config");
    assert_eq!(cfg.circuit_failure_threshold, 5);
    assert_eq!(cfg.circuit_backoff_seconds, vec![10, 20]);
    assert_eq!(cfg.circuit_open_interval_seconds, 60);
    assert_eq!(cfg.circuit_max_degraded_seconds, 120);

    // Absent fields fall back to the documented defaults and still load.
    let raw_defaults = RawConfig {
        sandbox: Some(RawSandboxConfig {
            image: Some("caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let defaults = Config::from_raw(raw_defaults, &LoadContext::default()).expect("config");
    assert_eq!(defaults.circuit_failure_threshold, 3);
    assert_eq!(defaults.circuit_backoff_seconds, vec![30, 120, 600]);
    assert_eq!(defaults.circuit_open_interval_seconds, 1800);
    assert_eq!(defaults.circuit_max_degraded_seconds, 86400);
}
