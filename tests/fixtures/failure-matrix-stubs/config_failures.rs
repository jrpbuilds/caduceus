//! Config failure stubs for the failure matrix (AC-15).
//!
//! Helpers that build invalid `RawConfig` shapes — missing
//! token, missing state_dir, legacy executor key —
//! so `Config::from_raw` surfaces the expected typed error.

// Module-level allow retained per #623 item-3 decision
// (2026-12-18): failure-matrix stub surface; each scenario
// exercises only a subset. See `mod.rs` in this directory.
#![allow(dead_code)]

/// YAML that is syntactically valid but has no `caduceus:` mapping
/// and no `github_token` or `worker_command`. `Config::load_from`
/// will fail with a `Config` error.
pub const INVALID_CONFIG_NO_CADUCEUS: &str = "some_other_key: 42\n";

/// YAML carrying the legacy `executor_mode: trusted_host` key,
/// so the daemon must reject it with a config error (the P6-4
/// migration intercept; the error returned is `Config(String)`).
pub const UNACKNOWLEDGED_CONTAINMENT_YAML: &str = r##"
caduceus:
  state_dir: "/tmp/test"
  api_base: "http://localhost:0"
  dry_run: true
  executor_mode: "trusted_host"
"##;

/// YAML with a valid `caduceus:` block but no
/// `github_token`, so token resolution must fail.
pub const MISSING_TOKEN_YAML: &str = r##"
caduceus:
  state_dir: "/tmp/test"
  api_base: "http://localhost:0"
  dry_run: true
"##;
