//! Config-loader tests for the `review:` block, the
//! OCI-required validation, `max_reviews_per_tick`, and
//! the `ticket_label_investigation` removal.
//! Mirrors sandbox_config_test.rs: load through the
//! canonical `Config::load_from` chain, assert on message content.

use caduceus::infra::config::Config;
use caduceus::infra::error::CaduceusError;

use crate::config_support;
use config_support::load;

const VALID_IMAGE: &str =
    "caduceus-worker@sha256:0000000000000000000000000000000000000000000000000000000000000000";

fn sandbox_base() -> String {
    format!(
        "state_dir: \"__TMP__/state\"\n\
         sandbox:\n  image: \"{VALID_IMAGE}\"\n"
    )
}

#[test]
fn review_enabled_oci_without_sandbox_is_rejected() {
    // There is no executor mode any more — an enabled OCI
    // review without a sandbox: section fails the sandbox-
    // required check (the old trusted-host gate is gone).
    let err = load(
        "state_dir: \"__TMP__/state\"\n\
         review:\n  engine: oci\n",
    )
    .expect_err("oci engine without sandbox must fail");
    let msg = format!("{err}");
    assert!(msg.contains("sandbox:"), "got: {msg}");
    assert!(msg.contains("sandbox.image"), "got: {msg}");
    assert!(msg.contains("is required"), "got: {msg}");
}

#[test]
fn max_reviews_per_tick_defaults_to_parallelism_x4() {
    let cfg = load(&format!("{}worker_parallelism: 3\n", sandbox_base())).expect("config loads");
    assert_eq!(cfg.max_reviews_per_tick, 12);
}

#[test]
fn max_reviews_per_tick_explicit_value_wins() {
    let cfg = load(&format!(
        "{}worker_parallelism: 3\nmax_reviews_per_tick: 5\n",
        sandbox_base()
    ))
    .expect("config loads");
    assert_eq!(cfg.max_reviews_per_tick, 5);
}

#[test]
fn max_reviews_per_tick_zero_is_unbounded_not_rejected() {
    let cfg = load(&format!("{}max_reviews_per_tick: 0\n", sandbox_base()))
        .expect("0 = unbounded opt-in, mirrors max_issues_per_tick");
    assert_eq!(cfg.max_reviews_per_tick, 0);
}

#[test]
fn max_reviews_per_tick_saturates_instead_of_overflowing() {
    let err = load(&format!(
        "{}worker_parallelism: 4294967295\n",
        sandbox_base()
    ))
    .expect_err("worker_parallelism above ceiling must fail cleanly without panicking");
    assert!(
        err.to_string().contains("worker_parallelism must be <="),
        "got: {err}"
    );
}

// --- OCI-required validation matrix ---

#[test]
fn matrix_absent_block_is_fine() {
    let cfg = load(&sandbox_base()).expect("no block = disabled");
    assert!(cfg.review.is_none());
}

#[test]
fn matrix_present_block_enables_review() {
    let cfg = load(&format!("{}review: {{}}\n", sandbox_base())).expect("present block loads");
    // Presence is the enable signal: there is no `enabled` key.
    let ar = cfg.review().expect("block present");
    assert!(!ar.draft_pull_requests);
}

#[test]
fn bare_review_block_resolves_like_empty_block() {
    use caduceus::infra::config::ReviewEngine;
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("config.yaml");
    let state_dir = dir.path().join("state");
    let load_same_dir = |body: &str| -> Config {
        std::fs::write(&path, body).expect("write config");
        Config::load_from(&path).expect("config loads")
    };
    for (bare_body, empty_body) in [
        (
            format!(
                "state_dir: \"{}/state\"\n\
                 sandbox:\n  image: \"{VALID_IMAGE}\"\n\
                 review:\n",
                dir.path().display()
            ),
            format!(
                "state_dir: \"{}/state\"\n\
                 sandbox:\n  image: \"{VALID_IMAGE}\"\n\
                 review: {{}}\n",
                dir.path().display()
            ),
        ),
        (
            format!("state_dir: \"{}\"\nreview:\n", state_dir.display()),
            format!("state_dir: \"{}\"\nreview: {{}}\n", state_dir.display()),
        ),
    ] {
        let bare_cfg = load_same_dir(&bare_body);
        let empty_cfg = load_same_dir(&empty_body);
        assert_eq!(
            serde_json::to_value(&bare_cfg).expect("serialize bare cfg"),
            serde_json::to_value(&empty_cfg).expect("serialize empty cfg")
        );
        let ar = bare_cfg.review().expect("bare block present");
        assert_eq!(ar.engine, ReviewEngine::InProcess);
    }
}

#[test]
fn matrix_trusted_host_key_rejected_even_with_valid_sandbox() {
    let err = load(&format!(
        "{}executor_mode: trusted_host\nreview:\n  engine: oci\n",
        sandbox_base()
    ))
    .expect_err("executor_mode key must be rejected");
    let msg = format!("{err}");
    assert!(msg.contains("unknown field"), "got: {msg}");
    assert!(msg.contains("executor_mode"), "got: {msg}");
}

#[test]
fn matrix_present_block_oci_missing_sandbox_errors_from_sandbox_check() {
    // Enabled OCI review with no sandbox: section fails the
    // sandbox-required check.
    let err = load(
        "state_dir: \"__TMP__/state\"\n\
         review:\n  engine: oci\n",
    )
    .expect_err("oci without sandbox must fail");
    let msg = format!("{err}");
    assert!(msg.contains("valid `sandbox.image`"), "got: {msg}");
}

#[test]
fn matrix_absent_engine_key_loads_sandbox_free_in_process() {
    // An absent engine key resolves in_process, which needs
    // no sandbox section (the sandbox requirement is
    // engine-scoped: OCI review only).
    use caduceus::infra::config::ReviewEngine;
    let cfg = load(
        "state_dir: \"__TMP__/state\"\n\
         review: {}\n",
    )
    .expect("absent engine key = in_process default, no sandbox needed");
    let ar = cfg.review().expect("block resolved");
    assert_eq!(ar.engine, ReviewEngine::InProcess);
}

#[test]
fn matrix_present_block_oci_valid_sandbox_is_the_ok_shape() {
    let cfg = load(&format!(
        "state_dir: \"__TMP__/state\"\n\
         sandbox:\n  image: \"{VALID_IMAGE}\"\n\
         review:\n  draft_pull_requests: true\n"
    ))
    .expect("enabled + oci + valid sandbox loads");
    let ar = cfg.review().expect("block resolved");
    assert!(ar.draft_pull_requests);
    // Omitted require_ci_pass defaults ON.
    assert!(ar.require_ci_pass);
    // Omitted cancel_if_merged / merge_poll_interval_seconds defaults.
    assert!(ar.cancel_if_merged);
    assert_eq!(ar.merge_poll_interval_seconds, 30);
}

#[test]
fn require_ci_pass_defaults_to_true_when_omitted() {
    let cfg = load(&format!("{}review: {{}}\n", sandbox_base())).expect("config loads");
    let ar = cfg.review().expect("block present");
    assert!(ar.require_ci_pass);
}

#[test]
fn require_ci_pass_explicit_false_wins() {
    let cfg = load(&format!(
        "{}review:\n  require_ci_pass: false\n",
        sandbox_base()
    ))
    .expect("config loads");
    assert!(!cfg.review().expect("block").require_ci_pass);
}

#[test]
fn require_ci_pass_explicit_true_wins() {
    let cfg = load(&format!(
        "{}review:\n  require_ci_pass: true\n",
        sandbox_base()
    ))
    .expect("config loads");
    assert!(cfg.review().expect("block").require_ci_pass);
}

#[test]
fn matrix_enabled_oci_invalid_image_errors_from_sandbox_validation() {
    let err = load(
        "state_dir: \"__TMP__/state\"\n\
         sandbox:\n  image: \"not-a-digest\"\n\
         review: {}\n",
    )
    .expect_err("bad image must fail (existing rule)");
    let msg = format!("{err}");
    assert!(msg.contains("sandbox.image"), "got: {msg}");
}

#[test]
fn unknown_review_key_is_rejected() {
    let err = load(&format!(
        "{}review:\n  minimum_severity: warning\n",
        sandbox_base()
    ));
    assert!(err.is_err(), "Phase-2 keys must fail at parse time");
}

#[test]
fn cancel_if_merged_defaults_to_true_when_omitted() {
    let cfg = load(&format!("{}review: {{}}\n", sandbox_base())).expect("config loads");
    let ar = cfg.review().expect("block present");
    assert!(ar.cancel_if_merged);
    assert_eq!(ar.merge_poll_interval_seconds, 30);
}

#[test]
fn cancel_if_merged_explicit_false_wins() {
    let cfg = load(&format!(
        "{}review:\n  cancel_if_merged: false\n",
        sandbox_base()
    ))
    .expect("config loads");
    assert!(!cfg.review().expect("block").cancel_if_merged);
}

#[test]
fn show_spend_defaults_to_false_when_omitted() {
    let cfg = load(&format!("{}review: {{}}\n", sandbox_base())).expect("config loads");
    let ar = cfg.review().expect("block present");
    assert!(!ar.show_spend);
    assert!(!caduceus::infra::config::show_spend(&cfg));
}

#[test]
fn show_spend_explicit_true_wins() {
    let cfg =
        load(&format!("{}review:\n  show_spend: true\n", sandbox_base())).expect("config loads");
    assert!(cfg.review().expect("block").show_spend);
    assert!(caduceus::infra::config::show_spend(&cfg));
}

#[test]
fn show_spend_absent_block_resolves_false() {
    let cfg = load(&sandbox_base()).expect("no block = disabled");
    assert!(cfg.review.is_none());
    assert!(!caduceus::infra::config::show_spend(&cfg));
}

#[test]
fn usd_pricing_lookup_absent_follows_ceiling_on() {
    let cfg = load_usd(
        &format!("  usd_ceiling: 1.50\n{FINDER_RATES}"),
        Some("deepseek-flash-latest"),
        None,
    )
    .expect("config loads");
    assert!(caduceus::infra::config::usd_pricing_lookup(&cfg));
    assert!(cfg.review().expect("block").usd_pricing_lookup);
}

#[test]
fn usd_pricing_lookup_absent_without_ceiling_resolves_off() {
    let cfg = load_usd(FINDER_RATES, Some("deepseek-flash-latest"), None).expect("config loads");
    assert!(!caduceus::infra::config::usd_pricing_lookup(&cfg));
}

#[test]
fn usd_pricing_lookup_true_without_ceiling_resolves_on() {
    let cfg = load_usd(
        &format!("  usd_pricing_lookup: true\n{FINDER_RATES}"),
        Some("deepseek-flash-latest"),
        None,
    )
    .expect("config loads");
    assert!(caduceus::infra::config::usd_pricing_lookup(&cfg));
}

#[test]
fn usd_pricing_lookup_false_with_ceiling_resolves_off_and_loads_on_overrides() {
    let cfg = load_usd(
        &format!("  usd_ceiling: 1.50\n  usd_pricing_lookup: false\n{FINDER_RATES}"),
        Some("deepseek-flash-latest"),
        None,
    )
    .expect("complete overrides load with lookup off");
    assert!(!caduceus::infra::config::usd_pricing_lookup(&cfg));
    assert_eq!(
        caduceus::infra::config::review_usd_ceiling_micro(&cfg),
        Some(1_500_000)
    );
}

#[test]
fn usd_pricing_lookup_absent_block_resolves_false() {
    let cfg = load(&sandbox_base()).expect("no block = disabled");
    assert!(cfg.review.is_none());
    assert!(!caduceus::infra::config::usd_pricing_lookup(&cfg));
}

#[test]
fn usd_pricing_lookup_false_missing_rate_error_names_lookup() {
    let err = load_usd(
        "  usd_ceiling: 1.50\n  usd_pricing_lookup: false\n",
        Some("deepseek-flash-latest"),
        None,
    )
    .expect_err("incomplete overrides must fail load with lookup off");
    let msg = format!("{err}");
    assert!(
        msg.contains("usd_pricing_lookup is off"),
        "lookup hint in the error, got: {msg}"
    );
    assert!(
        msg.contains("deepseek-flash-latest"),
        "error still names the model, got: {msg}"
    );
}

#[test]
fn usd_pricing_lookup_true_does_not_rescue_invalid_ceiling() {
    let err = load_usd(
        &format!("  usd_ceiling: -1.50\n  usd_pricing_lookup: true\n{FINDER_RATES}"),
        Some("deepseek-flash-latest"),
        None,
    )
    .expect_err("invalid ceiling still refuses");
    let msg = format!("{err}");
    assert!(msg.contains("usd_ceiling"), "got: {msg}");
}

#[test]
fn tool_batching_defaults_to_true_when_omitted() {
    let cfg = load(&format!("{}review: {{}}\n", sandbox_base())).expect("config loads");
    let ar = cfg.review().expect("block present");
    assert!(ar.tool_batching);
    assert!(caduceus::infra::config::tool_batching(&cfg));
}

#[test]
fn tool_batching_explicit_true_wins() {
    let cfg = load(&format!(
        "{}review:\n  tool_batching: true\n",
        sandbox_base()
    ))
    .expect("config loads");
    assert!(cfg.review().expect("block").tool_batching);
    assert!(caduceus::infra::config::tool_batching(&cfg));
}

#[test]
fn tool_batching_explicit_false_stays_false() {
    let cfg = load(&format!(
        "{}review:\n  tool_batching: false\n",
        sandbox_base()
    ))
    .expect("config loads");
    assert!(!cfg.review().expect("block").tool_batching);
    assert!(!caduceus::infra::config::tool_batching(&cfg));
}

#[test]
fn tool_batching_absent_block_resolves_false() {
    let cfg = load(&sandbox_base()).expect("no block = disabled");
    assert!(cfg.review.is_none());
    assert!(!caduceus::infra::config::tool_batching(&cfg));
}

#[test]
fn coverage_token_nudge_defaults_to_true_when_omitted() {
    let cfg = load(&format!("{}review: {{}}\n", sandbox_base())).expect("config loads");
    let ar = cfg.review().expect("block present");
    assert!(ar.coverage_token_nudge);
    assert!(caduceus::infra::config::coverage_token_nudge(&cfg));
}

#[test]
fn coverage_token_nudge_explicit_true_wins() {
    let cfg = load(&format!(
        "{}review:\n  coverage_token_nudge: true\n",
        sandbox_base()
    ))
    .expect("config loads");
    assert!(cfg.review().expect("block").coverage_token_nudge);
    assert!(caduceus::infra::config::coverage_token_nudge(&cfg));
}

#[test]
fn coverage_token_nudge_explicit_false_stays_false() {
    let cfg = load(&format!(
        "{}review:\n  coverage_token_nudge: false\n",
        sandbox_base()
    ))
    .expect("config loads");
    assert!(!cfg.review().expect("block").coverage_token_nudge);
    assert!(!caduceus::infra::config::coverage_token_nudge(&cfg));
}

#[test]
fn coverage_token_nudge_absent_block_resolves_false() {
    let cfg = load(&sandbox_base()).expect("no block = disabled");
    assert!(cfg.review.is_none());
    assert!(!caduceus::infra::config::coverage_token_nudge(&cfg));
}

#[test]
fn saturation_clean_exit_guard_defaults_to_false_when_omitted() {
    let cfg = load(&format!("{}review: {{}}\n", sandbox_base())).expect("config loads");
    let ar = cfg.review().expect("block present");
    assert!(!ar.saturation_clean_exit_guard);
    assert!(!caduceus::infra::config::saturation_clean_exit_guard(&cfg));
}

#[test]
fn saturation_clean_exit_guard_explicit_true_wins() {
    let cfg = load(&format!(
        "{}review:\n  saturation_clean_exit_guard: true\n",
        sandbox_base()
    ))
    .expect("config loads");
    assert!(cfg.review().expect("block").saturation_clean_exit_guard);
    assert!(caduceus::infra::config::saturation_clean_exit_guard(&cfg));
}

#[test]
fn saturation_clean_exit_guard_explicit_false_stays_false() {
    let cfg = load(&format!(
        "{}review:\n  saturation_clean_exit_guard: false\n",
        sandbox_base()
    ))
    .expect("config loads");
    assert!(!cfg.review().expect("block").saturation_clean_exit_guard);
    assert!(!caduceus::infra::config::saturation_clean_exit_guard(&cfg));
}

#[test]
fn saturation_clean_exit_guard_absent_block_resolves_false() {
    let cfg = load(&sandbox_base()).expect("no block = disabled");
    assert!(cfg.review.is_none());
    assert!(!caduceus::infra::config::saturation_clean_exit_guard(&cfg));
}

#[test]
fn checks_enabled_defaults_to_true_when_omitted() {
    // Opposite polarity to show_spend: omitted key resolves ON.
    let cfg = load(&format!("{}review: {{}}\n", sandbox_base())).expect("config loads");
    let ar = cfg.review().expect("block present");
    assert!(ar.checks_enabled);
    assert!(caduceus::infra::config::checks_enabled(&cfg));
}

#[test]
fn checks_enabled_explicit_false_wins() {
    let cfg = load(&format!(
        "{}review:\n  checks_enabled: false\n",
        sandbox_base()
    ))
    .expect("config loads");
    assert!(!cfg.review().expect("block").checks_enabled);
    assert!(!caduceus::infra::config::checks_enabled(&cfg));
}

#[test]
fn checks_enabled_absent_block_resolves_true() {
    let cfg = load(&sandbox_base()).expect("no block = disabled");
    assert!(cfg.review.is_none());
    assert!(caduceus::infra::config::checks_enabled(&cfg));
}

#[test]
fn checks_enabled_malformed_type_is_load_error() {
    let err = load(&format!(
        "{}review:\n  checks_enabled: \"yes\"\n",
        sandbox_base()
    ))
    .expect_err("non-bool checks_enabled must fail at load");
    let msg = format!("{err}");
    assert!(
        msg.contains("checks_enabled") || msg.contains("review"),
        "got: {msg}"
    );
}

#[test]
fn merge_poll_interval_seconds_explicit_value_wins() {
    let cfg = load(&format!(
        "{}review:\n  merge_poll_interval_seconds: 15\n",
        sandbox_base()
    ))
    .expect("config loads");
    assert_eq!(cfg.review().expect("block").merge_poll_interval_seconds, 15);
}

#[test]
fn merge_poll_interval_seconds_zero_is_rejected() {
    let err = load(&format!(
        "{}review:\n  merge_poll_interval_seconds: 0\n",
        sandbox_base()
    ))
    .expect_err("0 must fail");
    let msg = format!("{err}");
    assert!(
        msg.contains("review.merge_poll_interval_seconds must be > 0"),
        "got: {msg}"
    );
}

#[test]
fn token_ceiling_defaults_to_six_million_when_omitted() {
    // Recommended-preset default (limit-defaults design): sits
    // above the STANDARD bucket worst-case pool so normal
    // reviews never bind; only non-converging reviews scale down.
    let cfg = load(&format!("{}review: {{}}\n", sandbox_base())).expect("config loads");
    assert_eq!(
        cfg.review().expect("block present").token_ceiling,
        20_000_000
    );
}

#[test]
fn token_ceiling_explicit_value_wins() {
    let cfg = load(&format!(
        "{}review:\n  token_ceiling: 12345\n",
        sandbox_base()
    ))
    .expect("config loads");
    assert_eq!(cfg.review().expect("block present").token_ceiling, 12345);
}

#[test]
fn token_ceiling_zero_is_rejected() {
    let err = load(&format!("{}review:\n  token_ceiling: 0\n", sandbox_base()))
        .expect_err("0 must fail at load (spec D6)");
    let msg = format!("{err}");
    assert!(
        msg.contains("review.token_ceiling must be > 0"),
        "got: {msg}"
    );
}

#[test]
fn review_token_ceiling_absent_block_resolves_default() {
    // Distinct from absent=off: a missing block (e.g.
    // Config::test_defaults) still resolves the 20M ceiling,
    // so engine launch checks always see the production bound.
    let cfg = load(&sandbox_base()).expect("no block = disabled");
    assert!(cfg.review.is_none());
    assert_eq!(
        caduceus::infra::config::review_token_ceiling(&cfg),
        20_000_000
    );
}

#[test]
fn max_changed_files_defaults_to_three_hundred_when_omitted() {
    let cfg = load(&format!("{}review: {{}}\n", sandbox_base())).expect("config loads");
    assert_eq!(
        cfg.review().expect("block present").max_changed_files,
        caduceus::review::engine::prep::MAX_CHANGED_FILES
    );
    assert_eq!(cfg.review().expect("block present").max_changed_files, 300);
}

#[test]
fn review_max_changed_files_absent_block_resolves_default() {
    let cfg = load(&sandbox_base()).expect("no block = disabled");
    assert!(cfg.review.is_none());
    assert_eq!(caduceus::infra::config::review_max_changed_files(&cfg), 300);
}

#[test]
fn max_changed_files_explicit_value_wins() {
    let cfg = load(&format!(
        "{}review:\n  max_changed_files: 450\n",
        sandbox_base()
    ))
    .expect("config loads");
    assert_eq!(cfg.review().expect("block present").max_changed_files, 450);
    assert_eq!(caduceus::infra::config::review_max_changed_files(&cfg), 450);
}

#[test]
fn max_changed_files_zero_is_rejected() {
    let err = load(&format!(
        "{}review:\n  max_changed_files: 0\n",
        sandbox_base()
    ))
    .expect_err("0 must fail at load");
    let msg = format!("{err}");
    assert!(
        msg.contains("review.max_changed_files must be > 0"),
        "got: {msg}"
    );
}

#[test]
fn max_changed_files_above_raw_cap_is_rejected() {
    let over = caduceus::review::engine::prep::MAX_RAW_CHANGED_FILES + 1;
    let err = load(&format!(
        "{}review:\n  max_changed_files: {over}\n",
        sandbox_base()
    ))
    .expect_err("above MAX_RAW_CHANGED_FILES must fail at load");
    let msg = format!("{err}");
    assert!(
        msg.contains("review.max_changed_files") && msg.contains("1000"),
        "got: {msg}"
    );
}

#[test]
fn max_changed_files_at_raw_cap_is_accepted() {
    let cap = caduceus::review::engine::prep::MAX_RAW_CHANGED_FILES;
    let cfg = load(&format!(
        "{}review:\n  max_changed_files: {cap}\n",
        sandbox_base()
    ))
    .expect("MAX_RAW_CHANGED_FILES must be accepted");
    assert_eq!(cfg.review().expect("block present").max_changed_files, cap);
}

#[test]
fn max_changed_files_null_is_rejected() {
    let err = load(&format!(
        "{}review:\n  max_changed_files: null\n",
        sandbox_base()
    ))
    .expect_err("explicit null must fail at load");
    let msg = format!("{err}");
    assert!(msg.contains("explicit null"), "got: {msg}");
}

#[test]
fn budget_preset_defaults_to_recommended() {
    // Behaviour-neutral at the default preset: resolved config is
    // 20M ceiling, no expert limits.
    let cfg = load(&format!("{}review: {{}}\n", sandbox_base())).expect("config loads");
    let ar = cfg.review().expect("block present");
    assert_eq!(
        ar.budget_preset,
        caduceus::infra::config::BudgetPreset::Recommended
    );
    assert_eq!(ar.token_ceiling, 20_000_000);
    assert_eq!(ar.limits, caduceus::infra::config::ExpertLimits::default());
}

#[test]
fn budget_preset_frugal_defaults_ceiling_to_ten_million() {
    let cfg = load(&format!(
        "{}review:\n  budget_preset: frugal\n",
        sandbox_base()
    ))
    .expect("config loads");
    let ar = cfg.review().expect("block present");
    assert_eq!(
        ar.budget_preset,
        caduceus::infra::config::BudgetPreset::Frugal
    );
    assert_eq!(ar.token_ceiling, 10_000_000);
}

#[test]
fn budget_preset_explicit_token_ceiling_wins_over_preset_default() {
    let cfg = load(&format!(
        "{}review:\n  budget_preset: frugal\n  token_ceiling: 12345\n",
        sandbox_base()
    ))
    .expect("config loads");
    assert_eq!(cfg.review().expect("block present").token_ceiling, 12345);
}

#[test]
fn budget_preset_unknown_value_is_rejected() {
    let err = load(&format!(
        "{}review:\n  budget_preset: extravagant\n",
        sandbox_base()
    ))
    .expect_err("unknown preset must fail at load");
    let msg = format!("{err}");
    assert!(
        msg.contains("review.budget_preset") && msg.contains("unknown value"),
        "got: {msg}"
    );
}

#[test]
fn expert_limits_resolve_when_expert() {
    let cfg = load(&format!(
        "{}review:\n  budget_preset: expert\n  limits:\n    rounds: 7\n    tokens: 123456\n",
        sandbox_base()
    ))
    .expect("config loads");
    let ar = cfg.review().expect("block present");
    assert_eq!(
        ar.budget_preset,
        caduceus::infra::config::BudgetPreset::Expert
    );
    assert_eq!(ar.token_ceiling, 20_000_000);
    assert_eq!(ar.limits.rounds, Some(7));
    assert_eq!(ar.limits.tokens, Some(123456));
    assert_eq!(ar.limits.calls, None);
    assert_eq!(ar.limits.tool_bytes, None);
}

#[test]
fn expert_limits_without_expert_preset_are_rejected() {
    // Default preset is recommended: limits without an explicit
    // expert preset must fail loud, never silently apply/ignore.
    let err = load(&format!(
        "{}review:\n  limits:\n    rounds: 7\n",
        sandbox_base()
    ))
    .expect_err("limits without expert must fail at load");
    let msg = format!("{err}");
    assert!(
        msg.contains("review.limits") && msg.contains("expert"),
        "got: {msg}"
    );
}

#[test]
fn expert_limits_zero_is_rejected() {
    let err = load(&format!(
        "{}review:\n  budget_preset: expert\n  limits:\n    rounds: 0\n",
        sandbox_base()
    ))
    .expect_err("zero limit must fail at load");
    let msg = format!("{err}");
    assert!(
        msg.contains("review.limits.rounds must be > 0"),
        "got: {msg}"
    );
}

#[test]
fn review_budget_helpers_absent_block_resolve_defaults() {
    let cfg = load(&sandbox_base()).expect("no block = disabled");
    assert_eq!(
        caduceus::infra::config::review_budget_preset(&cfg),
        caduceus::infra::config::BudgetPreset::Recommended
    );
    assert_eq!(
        caduceus::infra::config::review_expert_limits(&cfg),
        caduceus::infra::config::ExpertLimits::default()
    );
}

#[test]
fn merge_poll_interval_seconds_non_integer_is_rejected() {
    let err = load(&format!(
        "{}review:\n  merge_poll_interval_seconds: 30.5\n",
        sandbox_base()
    ));
    assert!(err.is_err(), "fractional seconds must fail at parse");
}

#[test]
fn cancel_on_merge_true_when_review_block_absent() {
    let cfg = load(&sandbox_base()).expect("no block = disabled");
    assert!(cfg.review.is_none());
    assert!(caduceus::infra::config::cancel_on_merge(&cfg));
}

// --- `ticket_label_investigation` removal ---
//
// The legacy key was removed; a config carrying it fails at parse time
// with serde's generic unknown-field error — no special-casing, no
// guided message.

#[test]
fn ticket_label_investigation_fails_at_parse_as_unknown_field() {
    let err = load(&format!(
        "{}ticket_label_investigation: \"autofix-investigate\"\n",
        sandbox_base()
    ))
    .expect_err("the removed key must fail at parse time");
    let msg = format!("{err}");
    assert!(
        msg.contains("unknown field"),
        "expected serde unknown-field error, got: {msg}"
    );
    assert!(
        msg.contains("ticket_label_investigation"),
        "error must name the unknown field: {msg}"
    );
}

#[test]
fn ticket_label_investigation_absent_loads_cleanly() {
    let cfg = load(&sandbox_base()).expect("key absent = clean load");
    assert!(cfg.review.is_none());
}

#[test]
fn investigation_config_never_feeds_review() {
    // The key is rejected, so a clean load can never have carried
    // investigation config into the review block. Pin the inverse:
    // an explicit review block is the only way to enable review.
    let cfg = load(&format!("{}review: {{}}\n", sandbox_base())).expect("clean load");
    assert!(cfg.review.is_some());
}

// --- `rerun_command` ---

#[test]
fn rerun_command_defaults_to_caduceus_review() {
    let cfg = load(&format!("{}review: {{}}\n", sandbox_base())).expect("config loads");
    let ar = cfg.review().expect("block present");
    assert_eq!(ar.rerun_command, "/caduceus review");
}

#[test]
fn rerun_command_empty_rejected() {
    let err = load(&format!(
        "{}review:\n  rerun_command: \"\"\n",
        sandbox_base()
    ))
    .expect_err("empty rerun_command must fail config load");
    let msg = format!("{err}");
    assert!(msg.contains("rerun_command"), "got: {msg}");
    assert!(msg.contains("must not be empty"), "got: {msg}");
}

#[test]
fn rerun_command_without_slash_rejected() {
    let err = load(&format!(
        "{}review:\n  rerun_command: \"review\"\n",
        sandbox_base()
    ))
    .expect_err("non-slash rerun_command must fail config load");
    let msg = format!("{err}");
    assert!(msg.contains("rerun_command"), "got: {msg}");
    assert!(msg.contains("must start with '/'"), "got: {msg}");
}

#[test]
fn rerun_command_custom_accepted() {
    let cfg = load(&format!(
        "{}review:\n  rerun_command: \"/rerun\"\n",
        sandbox_base()
    ))
    .expect("custom command loads");
    let ar = cfg.review().expect("block present");
    assert_eq!(ar.rerun_command, "/rerun");
}

#[test]
fn rerun_command_invalid_plus_enabled_oci_without_sandbox_names_both_errors() {
    // Validation errors join the shared `errors` vec, so a bad
    // rerun_command AND an enabled OCI review without a
    // sandbox: section fail together with both named.
    let err = load(
        "state_dir: \"__TMP__/state\"\n\
         review:\n  engine: oci\n  rerun_command: \"review\"\n",
    )
    .expect_err("both conditions must fail together");
    let msg = format!("{err}");
    assert!(msg.contains("rerun_command"), "got: {msg}");
    assert!(msg.contains("sandbox"), "got: {msg}");
}

// USD ceiling surface: `usd_ceiling` + per-leg-category
// `usd_rates` (decimal $/Mtok strings parsed exactly to integer
// nano-USD/Mtok). Stage models arrive via RawEnv (finder
// `llm.model`, optional verifier override); coverage validation
// runs against the resolved pair.

fn load_usd(
    extra_review: &str,
    finder: Option<&str>,
    verifier: Option<&str>,
) -> Result<Config, CaduceusError> {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("config.yaml");
    let body = format!(
        "state_dir: \"{}/state\"\n\
         sandbox:\n  image: \"{VALID_IMAGE}\"\n\
         review:\n{}",
        dir.path().display(),
        extra_review
    );
    std::fs::write(&path, body).expect("write config");
    let env = caduceus::infra::config::RawEnv {
        caduceus_llm_model: finder.map(str::to_string),
        caduceus_llm_model_verifier: verifier.map(str::to_string),
        ..Default::default()
    };
    // `load_from_captured`: explicit file + captured env, and —
    // unlike the canonical chain — no `gh auth token` resolution,
    // so the pin is hermetic in CI as well as locally.
    Config::load_from_captured(&path, &env)
}

const FINDER_RATES: &str = "  usd_rates:\n    \
    deepseek-flash-latest: { input: \"0.30\", cache_read: \"0.006\", output: \"1.20\" }\n";

#[test]
fn usd_absent_defaults_unset() {
    let cfg = load(&format!("{}review: {{}}\n", sandbox_base())).expect("config loads");
    assert_eq!(
        caduceus::infra::config::review_usd_ceiling_micro(&cfg),
        None,
        "no usd_ceiling => USD governor off"
    );
    let rates = caduceus::infra::config::review_usd_rates(&cfg).expect("block present");
    assert!(
        rates.is_empty(),
        "absent rates resolve empty, got: {rates:?}"
    );
}

#[test]
fn usd_ceiling_and_complete_rates_resolve() {
    let cfg = load_usd(
        "  usd_ceiling: 1.50\n  usd_rates:\n    \
         deepseek-flash-latest: { input: \"0.30\", cache_read: \"0.006\", \
         cache_write: \"0.30\", output: \"1.20\", reasoning: \"1.20\" }\n",
        Some("deepseek-flash-latest"),
        None,
    )
    .expect("config loads");
    assert_eq!(
        caduceus::infra::config::review_usd_ceiling_micro(&cfg),
        Some(1_500_000),
        "$1.50 ceiling resolves to integer micro-USD"
    );
    let rates = caduceus::infra::config::review_usd_rates(&cfg).expect("rates present");
    let entry = rates
        .get("deepseek-flash-latest")
        .expect("finder entry present");
    assert_eq!(entry.input_nano, 300_000_000, "\"0.30\" $/Mtok in nano");
    assert_eq!(entry.cache_read_nano, 6_000_000, "\"0.006\" $/Mtok in nano");
    assert_eq!(entry.cache_write_nano, Some(300_000_000));
    assert_eq!(entry.output_nano, 1_200_000_000);
    assert_eq!(entry.reasoning_nano, Some(1_200_000_000));
    assert!(entry.long_context.is_none());
}

#[test]
fn usd_long_context_resolves_partial_fields() {
    let cfg = load_usd(
        "  usd_ceiling: 2.00\n  usd_rates:\n    \
         deepseek-flash-latest: { input: \"0.30\", cache_read: \"0.006\", \
         output: \"1.20\", long_context: { threshold_tokens: 200000, output: \"2.40\" } }\n",
        Some("deepseek-flash-latest"),
        None,
    )
    .expect("config loads");
    let rates = caduceus::infra::config::review_usd_rates(&cfg).expect("rates present");
    let lc = rates
        .get("deepseek-flash-latest")
        .expect("finder entry")
        .long_context
        .as_ref()
        .expect("long_context present");
    assert_eq!(lc.threshold_tokens, 200_000);
    assert_eq!(lc.output_nano, Some(2_400_000_000));
    assert_eq!(
        lc.input_nano, None,
        "absent tier fields stay unset (base defaults)"
    );
}

#[test]
fn usd_ceiling_without_rates_is_load_error() {
    let err = load_usd("  usd_ceiling: 1.50\n", Some("deepseek-flash-latest"), None)
        .expect_err("ceiling without any rates must fail at load");
    let msg = format!("{err}");
    assert!(msg.contains("usd_rates"), "got: {msg}");
}

#[test]
fn usd_ceiling_empty_rates_map_is_load_error() {
    // An explicit `usd_rates: {}` resolves nothing by itself:
    // with no gateway pricing cache either (temp state dir),
    // the ceiling still refuses at load — now solely via the
    // stage-coverage check naming the model (automatic rates
    // sourcing replaced the map-required error).
    let err = load_usd(
        "  usd_ceiling: 1.50\n  usd_rates: {}\n",
        Some("deepseek-flash-latest"),
        None,
    )
    .expect_err("ceiling with an explicit empty rates map must fail at load");
    let msg = format!("{err}");
    assert!(
        !msg.contains("usd_rates is required while usd_ceiling is set"),
        "map-required error retired by automatic sourcing, got: {msg}"
    );
    assert!(
        msg.contains("no entry for llm.model (finder) 'deepseek-flash-latest'"),
        "coverage error names the finder model, got: {msg}"
    );
}

#[test]
fn usd_missing_finder_rate_is_load_error() {
    let err = load_usd(
        "  usd_ceiling: 1.50\n  usd_rates:\n    \
         other-model: { input: \"0.30\", cache_read: \"0.006\", output: \"1.20\" }\n",
        Some("deepseek-flash-latest"),
        None,
    )
    .expect_err("finder model without a rate entry must fail at load");
    let msg = format!("{err}");
    assert!(
        msg.contains("deepseek-flash-latest"),
        "error names the uncovered finder model, got: {msg}"
    );
}

#[test]
fn usd_missing_verifier_rate_is_load_error() {
    let err = load_usd(
        &format!("  usd_ceiling: 1.50\n{FINDER_RATES}"),
        Some("deepseek-flash-latest"),
        Some("claude-haiku-5.5"),
    )
    .expect_err("verifier model without a rate entry must fail at load");
    let msg = format!("{err}");
    assert!(
        msg.contains("claude-haiku-5.5"),
        "error names the uncovered verifier model, got: {msg}"
    );
}

#[test]
fn usd_ceiling_must_be_positive() {
    for literal in ["0", "-1.50", "0.0000001"] {
        let err = load_usd(
            &format!("  usd_ceiling: {literal}\n{FINDER_RATES}"),
            Some("deepseek-flash-latest"),
            None,
        )
        .expect_err("non-positive / sub-micro ceiling must fail at load");
        let msg = format!("{err}");
        assert!(msg.contains("usd_ceiling"), "{literal} => got: {msg}");
    }
}

#[test]
fn usd_missing_cache_read_rejected_when_ceiling_set() {
    let err = load_usd(
        "  usd_ceiling: 1.50\n  usd_rates:\n    \
         deepseek-flash-latest: { input: \"0.30\", output: \"1.20\" }\n",
        Some("deepseek-flash-latest"),
        None,
    )
    .expect_err("cache_read rate is required while a ceiling is set");
    let msg = format!("{err}");
    assert!(msg.contains("cache_read"), "got: {msg}");
}

#[test]
fn usd_cache_read_optional_when_ceiling_unset() {
    let cfg = load_usd(
        "  usd_rates:\n    \
         deepseek-flash-latest: { input: \"0.30\", output: \"1.20\" }\n",
        Some("deepseek-flash-latest"),
        None,
    )
    .expect("rates without a ceiling are inert but loadable");
    assert_eq!(
        caduceus::infra::config::review_usd_ceiling_micro(&cfg),
        None
    );
}

#[test]
fn usd_missing_cache_read_rejected_when_show_spend() {
    let err = load_usd(
        "  show_spend: true\n  usd_rates:\n    \
         deepseek-flash-latest: { input: \"0.30\", output: \"1.20\" }\n",
        Some("deepseek-flash-latest"),
        None,
    )
    .expect_err("cache_read rate is required while spend is displayed");
    let msg = format!("{err}");
    assert!(msg.contains("cache_read"), "got: {msg}");
}

#[test]
fn usd_missing_input_rate_rejected() {
    let err = load_usd(
        "  usd_ceiling: 1.50\n  usd_rates:\n    \
         deepseek-flash-latest: { cache_read: \"0.006\", output: \"1.20\" }\n",
        Some("deepseek-flash-latest"),
        None,
    )
    .expect_err("input rate is a required field of every entry");
    let msg = format!("{err}");
    assert!(msg.contains("input"), "got: {msg}");
}

#[test]
fn usd_bad_rate_decimals_rejected() {
    for bad in ["abc", "-1.00", "1.2.3", "0.0000000001", ""] {
        let err = load_usd(
            &format!(
                "  usd_ceiling: 1.50\n  usd_rates:\n    \
                 deepseek-flash-latest: {{ input: \"{bad}\", cache_read: \"0.006\", output: \"1.20\" }}\n"
            ),
            Some("deepseek-flash-latest"),
            None,
        )
        .expect_err("malformed decimal rate must fail at load");
        let msg = format!("{err}");
        assert!(
            msg.contains("usd_rates") && msg.contains("input"),
            "{bad:?} => got: {msg}"
        );
    }
}

#[test]
fn usd_zero_rates_are_legal() {
    // Operator-declared free/local model: judged $0 by configuration.
    let cfg = load_usd(
        "  usd_ceiling: 1.00\n  usd_rates:\n    \
         local-model: { input: \"0\", cache_read: \"0\", output: \"0\" }\n",
        Some("local-model"),
        None,
    )
    .expect("all-zero rates load (declared-free model)");
    let rates = caduceus::infra::config::review_usd_rates(&cfg).expect("rates present");
    assert_eq!(rates.get("local-model").expect("entry").input_nano, 0);
}

#[test]
fn usd_ceiling_without_finder_model_is_load_error() {
    let err = load_usd(&format!("  usd_ceiling: 1.50\n{FINDER_RATES}"), None, None)
        .expect_err("ceiling set but llm.model unset cannot be covered");
    let msg = format!("{err}");
    assert!(msg.contains("llm.model"), "got: {msg}");
}

#[test]
fn check_conclusions_defaults_match_conclusion_map() {
    use caduceus::infra::config::review_conclusion_map;
    use caduceus::review::ConclusionMap;

    let absent = load(&sandbox_base()).expect("config loads");
    assert_eq!(review_conclusion_map(&absent), ConclusionMap::default());

    let omitted = load(&format!("{}review: {{}}\n", sandbox_base())).expect("config loads");
    assert_eq!(review_conclusion_map(&omitted), ConclusionMap::default());

    let empty = load(&format!(
        "{}review:\n  check_conclusions: {{}}\n",
        sandbox_base()
    ))
    .expect("empty check_conclusions loads");
    assert_eq!(review_conclusion_map(&empty), ConclusionMap::default());
}

#[test]
fn check_conclusions_partial_overrides_keep_other_defaults() {
    use caduceus::infra::config::review_conclusion_map;
    use caduceus::review::{CheckConclusion, ConclusionMap};

    let cfg = load(&format!(
        "{}review:\n  check_conclusions:\n    pass_suggestions: neutral\n    partial: failure\n    superseded_running: cancelled\n",
        sandbox_base()
    ))
    .expect("partial overrides load");
    assert_eq!(
        review_conclusion_map(&cfg),
        ConclusionMap {
            pass_suggestions: CheckConclusion::Neutral,
            partial: CheckConclusion::Failure,
            superseded_running: CheckConclusion::Cancelled,
            ..ConclusionMap::default()
        }
    );
}

#[test]
fn check_conclusions_rejects_unknown_key() {
    let err = load(&format!(
        "{}review:\n  check_conclusions:\n    pass_clean: neutral\n",
        sandbox_base()
    ))
    .expect_err("unknown field must fail");
    let msg = format!("{err}");
    assert!(msg.contains("unknown field"), "got: {msg}");
    assert!(msg.contains("pass_clean"), "got: {msg}");
}

#[test]
fn check_conclusions_rejects_invalid_values() {
    for (field, value) in [
        ("pass_suggestions", "skipped"),
        ("pass_warnings", "cancelled"),
        ("partial", "timed_out"),
        ("degraded", "SUCCESS"),
        ("execution_error", ""),
        ("superseded_running", "timed_out"),
    ] {
        let err = load(&format!(
            "{}review:\n  check_conclusions:\n    {field}: \"{value}\"\n",
            sandbox_base()
        ))
        .expect_err("invalid conclusion value must fail");
        let msg = format!("{err}");
        assert!(msg.contains("check_conclusions"), "{field}={value}: {msg}");
        assert!(msg.contains(field), "{field}={value}: {msg}");
    }
}

#[test]
fn check_conclusions_rejects_explicit_null() {
    let err = load(&format!(
        "{}review:\n  check_conclusions: null\n",
        sandbox_base()
    ))
    .expect_err("explicit null block must fail");
    let msg = format!("{err}");
    assert!(msg.contains("null"), "got: {msg}");

    let err = load(&format!(
        "{}review:\n  check_conclusions:\n    pass_suggestions: null\n",
        sandbox_base()
    ))
    .expect_err("explicit null field must fail");
    let msg = format!("{err}");
    assert!(msg.contains("null"), "got: {msg}");
}

#[test]
fn context_window_tokens_validation_matrix() {
    use caduceus::infra::config::{
        resolve_finder_max_prompt_tokens, review_context_window_tokens, ContextWindowSource,
    };
    use caduceus::review::engine::finder::DEFAULT_MAX_PROMPT_TOKENS;

    let omitted = load(&format!("{}review: {{}}\n", sandbox_base())).expect("omitted ok");
    assert_eq!(review_context_window_tokens(&omitted), None);
    assert_eq!(
        resolve_finder_max_prompt_tokens(&omitted, "m"),
        (DEFAULT_MAX_PROMPT_TOKENS, ContextWindowSource::Default)
    );

    let disabled = load(&format!(
        "{}review:\n  context_window_tokens: 0\n",
        sandbox_base()
    ))
    .expect("0 disables guard");
    assert_eq!(review_context_window_tokens(&disabled), Some(0));
    assert_eq!(
        resolve_finder_max_prompt_tokens(&disabled, "m"),
        (0, ContextWindowSource::Override)
    );

    let min_valid = load(&format!(
        "{}review:\n  context_window_tokens: 24577\n",
        sandbox_base()
    ))
    .expect("24577 ok");
    assert_eq!(
        resolve_finder_max_prompt_tokens(&min_valid, "m"),
        (1, ContextWindowSource::Override)
    );

    let two_hundred_k = load(&format!(
        "{}review:\n  context_window_tokens: 200000\n",
        sandbox_base()
    ))
    .expect("200000 ok");
    assert_eq!(
        resolve_finder_max_prompt_tokens(&two_hundred_k, "m"),
        (175_424, ContextWindowSource::Override)
    );

    for bad in [1u64, 24_576u64] {
        let err = load(&format!(
            "{}review:\n  context_window_tokens: {bad}\n",
            sandbox_base()
        ))
        .expect_err("too-small non-zero value must fail");
        let msg = err.to_string();
        assert!(msg.contains("review.context_window_tokens"), "got: {msg}");
        assert!(msg.contains("24576"), "got: {msg}");
    }

    let null_err = load(&format!(
        "{}review:\n  context_window_tokens: null\n",
        sandbox_base()
    ))
    .expect_err("explicit null must fail");
    assert!(null_err.to_string().contains("null"), "got: {null_err}");
}

#[test]
fn context_window_precedence_and_lookup_off_hydration() {
    use caduceus::infra::config::{
        resolve_finder_max_prompt_tokens, review_usd_rates, ContextWindowSource, RawEnv, UsdRates,
    };
    use caduceus::llm::pricing::{
        store_context_window_cache, CachedContextWindows, CONTEXT_WINDOW_CACHE_TTL_SECS,
    };
    use caduceus::llm::registry::{store_registry_cache, RegistryCacheFile, RegistryEntry};
    use caduceus::review::engine::finder::effective_prompt_limit;
    use std::collections::BTreeMap;

    let now = chrono::Utc::now().timestamp();
    let dir = tempfile::tempdir().expect("tempdir");
    let state_dir = dir.path().join("state");
    std::fs::create_dir_all(&state_dir).unwrap();

    let load_with = |review_extra: &str| {
        let yaml = format!(
            "state_dir: \"{}\"\n\
             sandbox:\n  image: \"{VALID_IMAGE}\"\n\
             review:\n  usd_pricing_lookup: false\n{review_extra}",
            state_dir.display()
        );
        let cfg_path = dir.path().join("config.yaml");
        std::fs::write(&cfg_path, yaml).unwrap();
        Config::load_from_captured(
            &cfg_path,
            &RawEnv {
                caduceus_llm_model: Some("model-a".to_string()),
                ..RawEnv::default()
            },
        )
        .expect("loads without network")
    };

    // Fresh registry cache with both pricing and context window.
    let reg_cache = RegistryCacheFile::new(
        now,
        vec![RegistryEntry {
            key: "openai/model-a".to_string(),
            canonical_model_id: None,
            card: Some(UsdRates {
                input_nano: 100,
                cache_read_nano: 10,
                cache_write_nano: None,
                output_nano: 200,
                reasoning_nano: None,
                long_context: None,
                context_tiers: Vec::new(),
            }),
            context_window: Some(131_072),
        }],
    );
    store_registry_cache(&state_dir, &reg_cache).unwrap();

    // Stale gateway cache loses to fresh registry.
    let stale_ts = now - CONTEXT_WINDOW_CACHE_TTL_SECS - 120;
    let mut stale_models = BTreeMap::new();
    stale_models.insert("model-a".to_string(), 65_536);
    store_context_window_cache(
        &state_dir,
        &CachedContextWindows::new(stale_ts, stale_models),
    )
    .unwrap();

    let cfg = load_with("");
    assert_eq!(
        resolve_finder_max_prompt_tokens(&cfg, "model-a"),
        (
            effective_prompt_limit(131_072),
            ContextWindowSource::Registry {
                fetched_at_unix: now
            }
        )
    );
    // usd_pricing_lookup: false must never leak registry usd_rates.
    assert!(review_usd_rates(&cfg).unwrap().is_empty());

    // Fresh gateway wins over fresh registry.
    let mut fresh_models = BTreeMap::new();
    fresh_models.insert("model-a".to_string(), 256_000);
    store_context_window_cache(&state_dir, &CachedContextWindows::new(now, fresh_models)).unwrap();
    let cfg = load_with("");
    assert_eq!(
        resolve_finder_max_prompt_tokens(&cfg, "model-a"),
        (
            effective_prompt_limit(256_000),
            ContextWindowSource::Gateway {
                fetched_at_unix: now
            }
        )
    );

    // Override wins over fresh gateway.
    let cfg = load_with("  context_window_tokens: 180000\n");
    assert_eq!(
        resolve_finder_max_prompt_tokens(&cfg, "model-a"),
        (
            effective_prompt_limit(180_000),
            ContextWindowSource::Override
        )
    );

    // Stale gateway beats 200k default when registry is absent.
    let _ = std::fs::remove_file(caduceus::llm::registry::registry_cache_path(&state_dir));
    let mut stale_only = BTreeMap::new();
    stale_only.insert("model-a".to_string(), 65_536);
    store_context_window_cache(&state_dir, &CachedContextWindows::new(stale_ts, stale_only))
        .unwrap();
    let cfg = load_with("");
    assert_eq!(
        resolve_finder_max_prompt_tokens(&cfg, "model-a"),
        (
            effective_prompt_limit(65_536),
            ContextWindowSource::StaleGateway {
                fetched_at_unix: stale_ts
            }
        )
    );
}
