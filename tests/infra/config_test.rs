//! Configuration resolution tests for daemon-level knobs.

use std::path::PathBuf;

use caduceus::config::{Config, LoadContext, RawConfig};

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
        worker_command: Some(vec!["/bin/true".to_string()]),
        reduced_containment_acknowledged: Some(true),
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
        worker_command: Some(vec!["/bin/true".to_string()]),
        reduced_containment_acknowledged: Some(true),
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
        worker_command: Some(vec!["/bin/true".to_string()]),
        reduced_containment_acknowledged: Some(true),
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
fn attic_keys_hard_fail_at_load_with_named_messages() {
    // P6-2 (#956): presence hard-fails at load (even the old
    // defaults) with the named migration messages — never a
    // resolved field, never a generic serde error.
    let raw = RawConfig {
        archive_on_retry: Some(Some(false)),
        attic_retention_days: Some(Some(30)),
        worker_command: Some(vec!["/bin/true".to_string()]),
        reduced_containment_acknowledged: Some(true),
        ..Default::default()
    };
    let err = Config::from_raw(raw, &LoadContext::default()).expect_err("removed keys fail");
    let msg = format!("{err}");
    assert!(
        msg.contains("archive_on_retry: removed — issue retries are gone"),
        "unexpected error: {msg}"
    );
    assert!(
        msg.contains("attic_retention_days: removed — the attic is gone"),
        "unexpected error: {msg}"
    );
}

#[test]
fn removed_key_with_explicit_null_hard_fails_at_load() {
    // Presence is key presence, not a value: an explicit YAML null
    // (`archive_on_retry:`) must hard-fail with the named message
    // exactly like a valued occurrence. Serde parses absent and
    // explicit-null both to None for a plain Option carrier, so
    // the carriers are Option<Option<T>> (outer = present).
    let yaml = "archive_on_retry:\nattic_retention_days: 30\nworker_command: [\"/bin/true\"]\n";
    let raw: RawConfig = serde_yaml::from_str(yaml).expect("yaml parses");
    let err = Config::from_raw(raw, &LoadContext::default())
        .expect_err("explicit null removed key must fail");
    let msg = format!("{err}");
    assert!(
        msg.contains("archive_on_retry: removed — issue retries are gone"),
        "unexpected error: {msg}"
    );
}

#[test]
fn attic_zero_retention_is_rejected() {
    let raw = RawConfig {
        attic_retention_days: Some(Some(0)),
        worker_command: Some(vec!["/bin/true".to_string()]),
        reduced_containment_acknowledged: Some(true),
        ..Default::default()
    };
    let err = Config::from_raw(raw, &LoadContext::default()).expect_err("zero must fail");
    let msg = format!("{err}");
    assert!(
        msg.contains("attic_retention_days: removed — the attic is gone"),
        "unexpected error: {msg}"
    );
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
        worker_command: Some(vec!["/bin/true".to_string()]),
        reduced_containment_acknowledged: Some(true),
        ..Default::default()
    };
    let cfg = Config::from_raw(raw, &LoadContext::default()).expect("config");
    assert_eq!(cfg.review_history_retention_days, 45);
}

#[test]
fn review_history_zero_retention_is_rejected() {
    let raw = RawConfig {
        review_history_retention_days: Some(0),
        worker_command: Some(vec!["/bin/true".to_string()]),
        reduced_containment_acknowledged: Some(true),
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
fn git_author_keys_hard_fail_at_load_with_named_messages() {
    // P6-2 (#956): the daemon commits/pushes nothing as the
    // operator any more; both keys hard-fail with their named
    // migration messages.
    let raw = RawConfig {
        git_author_name: Some(Some("Ops Bot".to_string())),
        git_author_email: Some(Some("ops@example.com".to_string())),
        worker_command: Some(vec!["/bin/true".to_string()]),
        reduced_containment_acknowledged: Some(true),
        ..Default::default()
    };

    let err = Config::from_raw(raw, &LoadContext::default()).expect_err("removed keys fail");
    let msg = format!("{err}");
    assert!(
        msg.contains("git_author_name: removed — the review-only daemon commits/pushes nothing"),
        "unexpected error: {msg}"
    );
    assert!(
        msg.contains("git_author_email: removed — the review-only daemon commits/pushes nothing"),
        "unexpected error: {msg}"
    );
}

#[test]
fn circuit_zero_failure_threshold_is_rejected() {
    let raw = RawConfig {
        circuit_failure_threshold: Some(0),
        worker_command: Some(vec!["/bin/true".to_string()]),
        reduced_containment_acknowledged: Some(true),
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
        worker_command: Some(vec!["/bin/true".to_string()]),
        reduced_containment_acknowledged: Some(true),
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
        worker_command: Some(vec!["/bin/true".to_string()]),
        reduced_containment_acknowledged: Some(true),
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
        worker_command: Some(vec!["/bin/true".to_string()]),
        reduced_containment_acknowledged: Some(true),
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
        worker_command: Some(vec!["/bin/true".to_string()]),
        reduced_containment_acknowledged: Some(true),
        ..Default::default()
    };
    let cfg = Config::from_raw(raw, &LoadContext::default()).expect("config");
    assert_eq!(cfg.circuit_failure_threshold, 5);
    assert_eq!(cfg.circuit_backoff_seconds, vec![10, 20]);
    assert_eq!(cfg.circuit_open_interval_seconds, 60);
    assert_eq!(cfg.circuit_max_degraded_seconds, 120);

    // Absent fields fall back to the documented defaults and still load.
    let raw_defaults = RawConfig {
        worker_command: Some(vec!["/bin/true".to_string()]),
        reduced_containment_acknowledged: Some(true),
        ..Default::default()
    };
    let defaults = Config::from_raw(raw_defaults, &LoadContext::default()).expect("config");
    assert_eq!(defaults.circuit_failure_threshold, 3);
    assert_eq!(defaults.circuit_backoff_seconds, vec![30, 120, 600]);
    assert_eq!(defaults.circuit_open_interval_seconds, 1800);
    assert_eq!(defaults.circuit_max_degraded_seconds, 86400);
}
