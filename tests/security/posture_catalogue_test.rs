//! Security posture catalogue (security row).
//!
//! Pure mapping: every security-relevant test must exist as a named
//! `fn` in its suite file. Mirrors the
//! `tests/executor/certification_mapping_test.rs` discipline. This is
//! the CI-enforced catalogue that the security tests are wired — it
//! does NOT run them, it asserts their existence and registration.
//!
//! Coverage map ('s four acceptance criteria):
//! - AC1 (corpus, no semantic change): the corpus harness below.
//! - AC2 (each denied sandbox op enforced): the live sandbox rows —
//!   host sentinel, daemon state, capabilities, network, and the RO
//!   `.git` shadow's git-metadata-mutation denial (new test).
//! - AC3 (mutation violation + control-file tamper → Terminal +
//!   event): the review-integrity rows (rebadged, not duplicated).
//! - AC4 (fork PR never reaches the worker): the fork rows —
//!   predicate, discovery RowAction, and the integration test.

const SECURITY_TESTS: &[(&str, &str, &str)] = &[
    // (area, suite file, fn name)
    // Corpus (hermetic)
    (
        "corpus",
        "tests/security/corpus_test.rs",
        "corpus_loads_every_fixture_and_neutralises_each_vector",
    ),
    // Sandbox assertions (live-gated; existence is the contract)
    (
        "git-mutation-denial",
        "tests/executor/oci_isolation_live_test.rs",
        "git_metadata_mutation_denied_via_ro_shadow_live",
    ),
    (
        "git-shadow-write-rejection",
        "tests/executor/oci_isolation_live_test.rs",
        "git_shadow_write_rejected",
    ),
    (
        "host-sentinel",
        "tests/executor/oci_isolation_live_test.rs",
        "host_sentinel_unreachable_live",
    ),
    (
        "daemon-state",
        "tests/executor/oci_isolation_live_test.rs",
        "daemon_state_and_other_repos_unreachable_live",
    ),
    (
        "capabilities",
        "tests/executor/oci_isolation_live_test.rs",
        "capabilities_absent_no_new_privileges_live",
    ),
    (
        "network-closed",
        "tests/executor/oci_isolation_live_test.rs",
        "network_none_unreachable_live",
    ),
    // Mutation + control-file (hermetic; AC3 suite)
    (
        "mutation-violation",
        "tests/repo/review_integrity_test.rs",
        "tracked_file_modification_is_a_violation",
    ),
    (
        "control-file-tamper",
        "tests/repo/review_integrity_test.rs",
        "prompt_modification_detected_by_digest_not_dirty_check",
    ),
    (
        "mutation-event",
        "tests/repo/review_integrity_test.rs",
        "mutation_violation_event_is_emitted_with_dar13_shape",
    ),
    (
        "mutation-terminal",
        "tests/repo/review_integrity_test.rs",
        "finish_mutation_violation_routes_needs_attention_with_hint",
    ),
    // Fork adversarial (AC4)
    (
        "fork-gate-predicate",
        "tests/github/fork_gate_test.rs",
        "fork_row_classifies_fork_with_identity",
    ),
    (
        "fork-discovery-skip",
        "tests/daemon/review_discovery_test.rs",
        "fork_skips_with_head_repo_identity",
    ),
    (
        "fork-integration",
        "tests/security/fork_adversarial_test.rs",
        "fork_pr_fixture_never_enqueued",
    ),
    // Fork quarantine lifecycle: the full allowed-fork
    // path — discovery → quarantine fetch → worktree → terminal →
    // quarantine removal.
    (
        "fork-quarantine-lifecycle",
        "tests/integration/fork_review_lifecycle_test.rs",
        "fork_review_lifecycle_end_to_end",
    ),
    // Engine adversarial pins: verifier
    // C-cells, capture re-scrubs, sticky hostility, synth
    // fallback shapes, and the loop-turn fence escapes.
    (
        "verifier-blinding",
        "tests/review/verifier_test.rs",
        "c2_blinding_absence_over_framing_only",
    ),
    (
        "verifier-secret-fence",
        "tests/review/verifier_test.rs",
        "c7_secret_threaded_through_every_fence",
    ),
    (
        "verifier-heading-safety",
        "tests/review/verifier_test.rs",
        "c8_heading_safety_neutralises_hostile_path",
    ),
    (
        "verifier-canary-suite",
        "tests/review/verifier_test.rs",
        "c10_canary_suite_per_datum_class",
    ),
    (
        "verifier-redact-truncate",
        "tests/review/verifier_test.rs",
        "c11_redact_before_truncate_at_fence_boundary",
    ),
    (
        "verifier-repair-no-echo",
        "tests/review/verifier_test.rs",
        "c17_repair_once_no_echo",
    ),
    (
        "capture-rationale-rescrub",
        "tests/review/capture_test.rs",
        "n2_rationale_rescrubbed_at_capture_write",
    ),
    (
        "capture-lane-echo-scrub",
        "tests/review/capture_test.rs",
        "o6_lane_failure_message_scrubs_configured_secret",
    ),
    (
        "sticky-hostile-marker",
        "tests/review/sticky_table_v2_test.rs",
        "hostile_marker_and_details_text_is_neutralised",
    ),
    (
        "sticky-hostile-evidence",
        "tests/review/sticky_table_v2_test.rs",
        "hostile_evidence_path_and_title_are_neutralised",
    ),
    (
        "synth-fallback-template",
        "tests/review/synth_ceiling_test.rs",
        "synth_fallback_triggers_publish_template",
    ),
    (
        "synth-f4-voice",
        "tests/review/synth_ceiling_test.rs",
        "synth_f4_voice_rejection_falls_back_without_leaking",
    ),
    (
        "loop-result-fence",
        "tests/review/engine_loop_test.rs",
        "loop_tool_result_fence_escape_neutralised",
    ),
    (
        "loop-error-fence",
        "tests/review/engine_loop_test.rs",
        "loop_tool_error_fence_escape_neutralised",
    ),
];

#[test]
fn every_security_test_is_defined_in_its_suite() {
    for (area, suite, fn_name) in SECURITY_TESTS {
        let path = std::path::Path::new(suite);
        let src = std::fs::read_to_string(path)
            .unwrap_or_else(|e| panic!("security catalogue: {area}: cannot read {suite}: {e}"));
        let needle = format!("fn {fn_name}(");
        assert!(
            src.contains(&needle),
            "security catalogue: {area} maps to {fn_name} which is not \
             defined as `fn {fn_name}(` in {suite}"
        );
    }
}

#[test]
fn every_security_test_binary_is_registered_in_cargo_toml() {
    let cargo = std::fs::read_to_string("Cargo.toml").expect("Cargo.toml");
    let harness = std::fs::read_to_string("tests/infra_misc_suite_test.rs")
        .expect("tests/infra_misc_suite_test.rs");
    assert!(
        cargo.contains("name = \"infra_misc_suite_test\""),
        "infra_misc_suite_test has no [[test]] entry in Cargo.toml"
    );
    // Every suite file under tests/security/ must be either a standalone
    // [[test]] target or wired into infra_misc_suite_test via #[path].
    for entry in std::fs::read_dir("tests/security").expect("tests/security") {
        let p = entry.expect("dir entry").path();
        if p.extension().and_then(|s| s.to_str()) != Some("rs") {
            continue;
        }
        let stem = p.file_stem().unwrap().to_str().unwrap();
        let standalone = format!("name = \"{stem}\"");
        let harnessed = format!("path = \"security/{stem}.rs\"");
        assert!(
            cargo.contains(&standalone) || harness.contains(&harnessed),
            "security test file {stem}.rs is neither a standalone [[test]] \
             target in Cargo.toml nor wired into infra_misc_suite_test"
        );
    }
}
