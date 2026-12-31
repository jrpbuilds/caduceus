//! Live OCI production-readiness checks.
//!
//! Readiness is deliberately an invocation-time observation.  The executor
//! uses the same check runner as the `doctor` command and never consults the
//! informational report written by the CLI.

mod checks;
mod probes;
mod render;
mod types;

pub use self::probes::{
    assert_live, assert_live_with_options, probe_github_app, run_live, run_live_with_options,
    ProbeOptions,
};
pub use self::render::{render_human, render_human_with_caps, write_informational_report};
pub use self::types::{
    assemble_report, tick_freshness_at, tick_freshness_report, usd_pricing_report, CheckId,
    CheckResult, CheckStatus, DiagnosticCanary, DiagnosticStatus, GithubAppDiagnostic,
    ProcessorLogStatus, ReadinessReport, ReadinessVerdict, TickFreshnessReport, UsdPricingModelRow,
    UsdPricingReport, REPORT_SCHEMA_VERSION, TICK_FRESHNESS_STALE_SECONDS,
};
