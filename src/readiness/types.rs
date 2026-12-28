use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::executor::oci_image::ImageAcquisition;
use crate::infra::config::Config;

pub const REPORT_SCHEMA_VERSION: &str = "1.0.0";

/// Stable identifiers for the mandatory readiness checks.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, Serialize, PartialOrd)]
#[serde(rename_all = "snake_case")]
pub enum CheckId {
    Platform,
    Engine,
    Mode,
    Namespace,
    Resources,
    Filesystem,
    Image,
    Network,
    Primitives,
}

impl CheckId {
    pub const ALL: [Self; 9] = [
        Self::Platform,
        Self::Engine,
        Self::Mode,
        Self::Namespace,
        Self::Resources,
        Self::Filesystem,
        Self::Image,
        Self::Network,
        Self::Primitives,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Platform => "platform",
            Self::Engine => "engine",
            Self::Mode => "mode",
            Self::Namespace => "namespace",
            Self::Resources => "resources",
            Self::Filesystem => "filesystem",
            Self::Image => "image",
            Self::Network => "network",
            Self::Primitives => "primitives",
        }
    }
}

impl std::fmt::Display for CheckId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Result of one readiness observation.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Pass,
    Fail,
}

/// One machine-readable readiness finding.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CheckResult {
    pub id: CheckId,
    pub status: CheckStatus,
    pub detail: String,
    pub remediation: Option<String>,
}

impl CheckResult {
    pub(super) fn pass(id: CheckId, detail: impl Into<String>) -> Self {
        Self {
            id,
            status: CheckStatus::Pass,
            detail: detail.into(),
            remediation: None,
        }
    }

    pub(super) fn fail(
        id: CheckId,
        detail: impl Into<String>,
        remediation: impl Into<String>,
    ) -> Self {
        Self {
            id,
            status: CheckStatus::Fail,
            detail: detail.into(),
            remediation: Some(remediation.into()),
        }
    }
}

/// Overall mandatory readiness verdict.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum ReadinessVerdict {
    Ready,
    Unavailable,
}

/// Optional diagnostic result.  It is intentionally not part of the verdict.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum DiagnosticStatus {
    Pass,
    Skip,
    Failure,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DiagnosticCanary {
    pub status: DiagnosticStatus,
    pub detail: String,
}

/// Per-stage-model USD rate provenance row for doctor.
/// `source` is rendered at report-build time (`override`,
/// `fetched (<age> ago)`, `stale (<age> ago)`, `unresolved`,
/// `not configured`) from the load-time resolution recorded
/// on the config — no file or network access here.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct UsdPricingReport {
    pub models: Vec<UsdPricingModelRow>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct UsdPricingModelRow {
    pub label: String,
    pub model: Option<String>,
    pub source: String,
}

/// Rotation state of the configured processor log. Reported
/// only while degraded; see `crate::logging::rotation_degraded`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ProcessorLogStatus {
    pub degraded: bool,
}

/// Optional GitHub App auth diagnostic. Like the canary it never
/// feeds the mandatory verdict; it is present only when a
/// `github_app` block is configured, and its detail never carries
/// token or key material.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct GithubAppDiagnostic {
    pub status: DiagnosticStatus,
    pub detail: String,
}

/// Tick-freshness diagnostic (port of the former
/// chat-only "has it run recently?" check).
/// Informational like the canary: never part of the mandatory
/// verdict. `age_seconds` measures from the last tick start
/// (the deleted Python surface used `last_tick_started`); the
/// report is stale at or beyond
/// [`TICK_FRESHNESS_STALE_SECONDS`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct TickFreshnessReport {
    pub last_tick_started_at: Option<DateTime<Utc>>,
    pub last_tick_finished_at: Option<DateTime<Utc>>,
    pub age_seconds: Option<i64>,
    pub stale: bool,
}

/// Age (seconds since the last tick started) at which the
/// freshness diagnostic turns stale. Matches the deleted
/// Python surface's `_TICK_FRESH_FAIL_SECONDS` (30 minutes).
pub const TICK_FRESHNESS_STALE_SECONDS: i64 = 1800;

impl TickFreshnessReport {
    /// One-line human summary for `doctor` text output.
    pub fn describe(&self) -> String {
        match self.age_seconds {
            Some(age) if self.stale => format!(
                "STALE — last tick started {age}s ago (threshold \
                 {TICK_FRESHNESS_STALE_SECONDS}s)"
            ),
            Some(age) => format!("fresh — last tick started {age}s ago"),
            None => "no tick recorded yet".to_string(),
        }
    }
}

/// Pure freshness computation from tick timestamps (doctor seam:
/// pin-tested without filesystem access).
pub fn tick_freshness_at(
    last_tick_started_at: Option<DateTime<Utc>>,
    last_tick_finished_at: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> TickFreshnessReport {
    let age_seconds =
        last_tick_started_at.map(|started| now.signed_duration_since(started).num_seconds().max(0));
    let stale = matches!(age_seconds, Some(age) if age >= TICK_FRESHNESS_STALE_SECONDS);
    TickFreshnessReport {
        last_tick_started_at,
        last_tick_finished_at,
        age_seconds,
        stale,
    }
}

/// Read the tick timestamps from the configured state meta
/// store and build the freshness report. The configured
/// `state_backend` selects the store (like
/// `sqlite_store_report`): a sqlite install persists tick
/// timestamps in `state.db`, never in `state_meta.json`.
/// Missing or unreadable state omits the section rather than
/// failing the doctor run.
pub fn tick_freshness_report(cfg: &Config) -> Option<TickFreshnessReport> {
    if !cfg.state_dir.exists() {
        return None;
    }
    let meta = if cfg.state_backend == "sqlite" {
        crate::state::meta::MetaStore::open_sqlite(&cfg.state_dir).ok()?
    } else {
        crate::state::meta::MetaStore::open(&cfg.state_dir).ok()?
    };
    // Checked reload omits the section on failure rather than
    // presenting a stale cache as the current tick timestamps.
    let snapshot = meta.snapshot_checked().ok()?;
    Some(tick_freshness_at(
        snapshot.last_tick_started,
        snapshot.last_tick_finished,
        Utc::now(),
    ))
}

/// Stable report consumed by people and tooling.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ReadinessReport {
    pub schema_version: String,
    pub generated_at: DateTime<Utc>,
    pub verdict: ReadinessVerdict,
    pub checks: Vec<CheckResult>,
    pub diagnostic_canary: Option<DiagnosticCanary>,
    /// SQLite store size/integrity snapshot for `state_backend:
    /// sqlite` installs; informational like the canary and never
    /// part of the mandatory verdict.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sqlite_store: Option<crate::store::SqliteStoreReport>,
    /// Per-class artefact disk usage (runs, captures, OCI dirs,
    /// attic, backups) for operator visibility; informational
    /// like the canary and never part of the verdict.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disk_classes: Vec<crate::state::retention::StateClassUsage>,
    /// Present only while `processor.log` rotation is in a
    /// failed (degraded) episode; absent on a healthy log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub processor_log: Option<ProcessorLogStatus>,
    /// Tick freshness (last-tick age + stale flag); informational
    /// like the canary and never part of the verdict. Absent when
    /// no readable state meta exists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tick_freshness: Option<TickFreshnessReport>,
    /// Per-stage-model USD rate provenance (config override /
    /// gateway fetch / stale cache / unresolved); present only
    /// when a `review` block is configured. Informational
    /// like the canary and never part of the verdict.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usd_pricing: Option<UsdPricingReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic_github_app: Option<GithubAppDiagnostic>,
    /// Derived engine kind for operator display (`doctor`
    /// only): computed at the executor seam via
    /// `resolved_engine_kind`, never a stored token echoed
    /// back. Absent on dispatch-path reports that skip
    /// diagnostics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_engine: Option<String>,
    #[serde(skip)]
    pub verified_image: Option<ImageAcquisition>,
}

impl ReadinessReport {
    pub fn mandatory_failures(&self) -> impl Iterator<Item = &CheckResult> {
        self.checks
            .iter()
            .filter(|check| check.status == CheckStatus::Fail)
    }
}

/// Pure verdict assembly.  The diagnostic canary is not an input by design.
pub fn assemble_report(checks: Vec<CheckResult>) -> ReadinessReport {
    let verdict = if checks.iter().all(|check| check.status == CheckStatus::Pass) {
        ReadinessVerdict::Ready
    } else {
        ReadinessVerdict::Unavailable
    };
    ReadinessReport {
        schema_version: REPORT_SCHEMA_VERSION.to_string(),
        generated_at: Utc::now(),
        verdict,
        checks,
        diagnostic_canary: None,
        sqlite_store: None,
        disk_classes: Vec::new(),
        processor_log: None,
        tick_freshness: None,
        usd_pricing: None,
        diagnostic_github_app: None,
        resolved_engine: None,
        verified_image: None,
    }
}

/// Snapshot the SQLite store for doctor reporting when the
/// configured backend is SQLite. Any failure to open the store
/// omits the section rather than failing the doctor run.
pub(super) fn sqlite_store_report(cfg: &Config) -> Option<crate::store::SqliteStoreReport> {
    if cfg.state_backend != "sqlite" {
        return None;
    }
    crate::store::store_report(&cfg.state_dir).ok()
}

/// Rotation-degraded marker for the processor log: present
/// only while the writer is in a failed episode.
pub(super) fn processor_log_status(cfg: &Config) -> Option<ProcessorLogStatus> {
    if crate::logging::rotation_degraded(&cfg.log_path) {
        Some(ProcessorLogStatus { degraded: true })
    } else {
        None
    }
}

/// USD pricing-source rows for doctor: per stage model, where
/// its rate card resolved at load (override / fetched /
/// registry / stale / unresolved). Present only with an
/// `review` block.
/// Doctor seam (pub for the report builder pin): pure function
/// of the resolved config + clock, no file or network access.
pub fn usd_pricing_report(cfg: &Config) -> Option<UsdPricingReport> {
    use crate::infra::config::UsdRateSource;
    let ar = cfg.review()?;
    let now = Utc::now().timestamp();
    let models = crate::infra::config::usd_stage_models(&cfg.llm)
        .into_iter()
        .map(|(label, model)| {
            let source = match model {
                None => "not configured".to_string(),
                Some(model) => match ar.usd_rate_sources.get(model) {
                    Some(UsdRateSource::Override) => "override".to_string(),
                    Some(UsdRateSource::Fetched { fetched_at_unix }) => {
                        format!("fetched ({} ago)", age_label(now, *fetched_at_unix))
                    }
                    Some(UsdRateSource::Registry { fetched_at_unix }) => {
                        format!("registry ({} ago)", age_label(now, *fetched_at_unix))
                    }
                    Some(UsdRateSource::Stale { fetched_at_unix }) => {
                        format!("stale ({} ago)", age_label(now, *fetched_at_unix))
                    }
                    None => "unresolved".to_string(),
                },
            };
            // Fetched prompt-size tiers surface on the
            // source label: the resolved card's strictly-greater
            // thresholds, ascending as stored.
            let source = match model.and_then(|m| ar.usd_rates.get(m)) {
                Some(card) if !card.context_tiers.is_empty() => {
                    let thresholds: Vec<String> = card
                        .context_tiers
                        .iter()
                        .map(|t| format!(">{}", t.threshold_tokens))
                        .collect();
                    format!("{source}; tiers {}", thresholds.join(", "))
                }
                _ => source,
            };
            UsdPricingModelRow {
                label: label.to_string(),
                model: model.map(str::to_string),
                source,
            }
        })
        .collect();
    Some(UsdPricingReport { models })
}

fn age_label(now_unix: i64, at_unix: i64) -> String {
    let age = now_unix.saturating_sub(at_unix).max(0);
    if age < 3600 {
        format!("{}m", age / 60)
    } else if age < 86_400 {
        format!("{}h", age / 3600)
    } else {
        format!("{}d", age / 86_400)
    }
}
