use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::readiness::{ReadinessReport, ReadinessVerdict};
use crate::state::meta::TickOutcome;

/// Distinct diagnostic the reporter can surface. The CLI
/// surfaces a missing state directory as a friendly hint to
/// run `caduceus` at least once; corrupt state is preserved
/// and the operator is told to inspect the file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StatusDiagnostic {
    /// No state directory exists yet. The CLI surfaces
    /// "no state yet" with a hint to run a tick.
    NoState,
    /// The metadata file is corrupt. The CLI surfaces
    /// "state_meta corrupt" without deleting the file.
    CorruptState { path: PathBuf, message: String },
}

/// JSON-serialisable per-run summary. Used by the human
/// formatter and the `--json` output. The contract pins
/// the field set; new fields land in a new `version`.
#[derive(Clone, Debug, Serialize)]
pub struct StatusReport {
    pub version: String,
    pub state_dir: PathBuf,
    pub last_tick_started: Option<DateTime<Utc>>,
    pub last_tick_finished: Option<DateTime<Utc>>,
    pub last_outcome: Option<TickOutcome>,
    pub last_http_status: Option<u16>,
    pub next_allowed_poll_at: Option<DateTime<Utc>>,
    /// Auto-review queue phase counts (zero-filled).
    pub review_phases: BTreeMap<String, u64>,
    pub recent_errors: Vec<String>,
    pub rate_limit: Option<crate::state::meta::RateLimitObservation>,
    pub live_workers: Vec<LiveWorker>,
    pub diagnostics: Vec<String>,
    /// `true` when the daemon recorded a corrupt-marker on
    /// the metadata file. The CLI refuses to start a tick in
    /// that mode; the operator must clear the marker.
    pub state_corrupt: bool,
    /// Readiness diagnostics: `worker` and `provider` keys, both
    /// always `not-applicable` (retained for schema stability).
    pub readiness: Option<BTreeMap<String, String>>,
    /// Pool state: "idle", "active(n)", "saturated", or "draining".
    pub pool_state: Option<String>,
    /// Last CLI doctor result. Informational only; dispatch never reads it.
    pub doctor: Option<DoctorStatus>,
}

#[derive(Clone, Debug, Serialize)]
pub struct DoctorStatus {
    pub verdict: String,
    pub generated_at: DateTime<Utc>,
    pub informational: bool,
    pub failed_checks: Vec<String>,
    /// Per-class artefact bytes from the doctor report.
    pub disk_classes: Vec<crate::state::retention::StateClassUsage>,
    /// Whether the doctor run saw processor-log rotation degraded.
    pub processor_log_degraded: bool,
}

pub(super) fn read_doctor_status(state_dir: &Path) -> Option<DoctorStatus> {
    let bytes = fs::read(state_dir.join("doctor.json")).ok()?;
    let report: ReadinessReport = serde_json::from_slice(&bytes).ok()?;
    if report.schema_version != crate::readiness::REPORT_SCHEMA_VERSION {
        return None;
    }
    Some(DoctorStatus {
        verdict: match report.verdict {
            ReadinessVerdict::Ready => "READY".to_string(),
            ReadinessVerdict::Unavailable => "UNAVAILABLE".to_string(),
        },
        generated_at: report.generated_at,
        informational: true,
        failed_checks: report
            .checks
            .iter()
            .filter(|check| check.status == crate::readiness::CheckStatus::Fail)
            .map(|check| check.id.to_string())
            .collect(),
        disk_classes: report.disk_classes,
        processor_log_degraded: report
            .processor_log
            .as_ref()
            .is_some_and(|status| status.degraded),
    })
}

#[derive(Clone, Debug, Serialize)]
pub struct LiveWorker {
    pub run_id: String,
    pub issue: String,
    pub pid: u32,
    pub started_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub transcript_path: PathBuf,
    /// `"fresh"` when the heartbeat age is at most
    /// [`HEARTBEAT_STALE_SECONDS`] seconds, else
    /// `"stale"`. The reporter surfaces both so the
    /// operator can tell whether the daemon is keeping up.
    pub freshness: String,
}

/// Schema version. Bumped when a new field is added so
/// the `--json` consumer can detect the version. Current
/// shape: no issue-queue surfaces (`phases`, `next_head`,
/// `next_head_earliest_eligibility`, `blocked_issues`, and
/// the `CorruptQueue` diagnostic are gone with the issue
/// queue store); readiness keys are `worker` and `provider`,
/// both unconditionally `not-applicable` (the worker script
/// probe is gone with the host worker setting; the keys stay
/// for schema stability); the informational `doctor` block carries
/// `disk_classes` (per-class artefact bytes) and
/// `processor_log_degraded`; `review_phases` surfaces
/// zero-filled auto-review queue counts so status shows
/// activity without a second subprocess.
pub const STATUS_SCHEMA_VERSION: &str = "1.0.0";

/// Staleness threshold for live workers. A heartbeat
/// older than this is reported as `stale` rather than
/// `fresh`. The contract pins the value at 90 seconds.
/// Published so tests pin the fresh/stale boundary
/// against this const instead of duplicating the
/// threshold literal.
pub const HEARTBEAT_STALE_SECONDS: i64 = 90;
