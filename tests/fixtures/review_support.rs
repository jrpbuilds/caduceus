//! Explicit review inputs for tests that bypass config resolution.
//! Keep absent-key and wire-format expectations independent of these values.

use caduceus::config::{
    BudgetPreset, ExpertLimits, GateMode, PublicationMode, ReviewConfig, ReviewEngine,
    DEFAULT_MAX_CHANGED_FILES,
};

pub fn oci_without_ci() -> ReviewConfig {
    ReviewConfig {
        instruction: String::new(),
        draft_pull_requests: false,
        rerun_command: "/caduceus review".to_string(),
        fork_policy: None,
        publication_mode: PublicationMode::Update,
        engine: ReviewEngine::Oci,
        gate_mode: GateMode::SeverityVerdict,
        min_display_confidence: None,
        require_ci_pass: false,
        cancel_if_merged: true,
        show_spend: false,
        tool_batching: false,
        coverage_token_nudge: false,
        saturation_clean_exit_guard: false,
        checks_enabled: true,
        check_conclusions: Default::default(),
        merge_poll_interval_seconds: 30,
        token_ceiling: 6_000_000,
        max_changed_files: DEFAULT_MAX_CHANGED_FILES,
        budget_preset: BudgetPreset::Recommended,
        limits: ExpertLimits::default(),
        usd_ceiling_micro: None,
        usd_pricing_lookup: false,
        usd_rates: Default::default(),
        usd_rate_sources: Default::default(),
        context_window_tokens: None,
        discovered_context_windows: Default::default(),
        discovered_context_window_sources: Default::default(),
    }
}

pub fn oci_with_ci() -> ReviewConfig {
    ReviewConfig {
        require_ci_pass: true,
        ..oci_without_ci()
    }
}

pub fn in_process_without_ci() -> ReviewConfig {
    ReviewConfig {
        engine: ReviewEngine::InProcess,
        ..oci_without_ci()
    }
}

pub fn in_process_with_ci() -> ReviewConfig {
    ReviewConfig {
        engine: ReviewEngine::InProcess,
        ..oci_with_ci()
    }
}
