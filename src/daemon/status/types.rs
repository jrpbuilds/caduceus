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
    /// The queue state file is corrupt. The CLI surfaces
    /// "state.json corrupt" without deleting the file.
    CorruptQueue { path: PathBuf, message: String },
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
    pub phases: BTreeMap<String, u64>,
    /// Auto-review queue phase counts (zero-filled). Separate from
    /// issue `phases` so `awaiting_review` (ticket merge-wait) is
    /// never confused with PR review pipeline activity.
    pub review_phases: BTreeMap<String, u64>,
    pub next_head: Option<String>,
    pub next_head_earliest_eligibility: Option<DateTime<Utc>>,
    pub recent_errors: Vec<String>,
    /// Dedicated surface for queue entries stuck in
    /// `NeedsAttention` because of a refuse-to-operate
    /// condition. Each entry carries the stable block
    /// source tag and the human-readable recovery command
    /// so the operator can see at a glance what is wedged
    /// and how to unstick it, without parsing error text.
    pub blocked_issues: Vec<BlockedEntry>,
    pub rate_limit: Option<crate::state::meta::RateLimitObservation>,
    pub live_workers: Vec<LiveWorker>,
    pub diagnostics: Vec<String>,
    /// `true` when the daemon recorded a corrupt-marker on
    /// the metadata file. The CLI refuses to start a tick in
    /// that mode; the operator must clear the marker.
    pub state_corrupt: bool,
    /// Readiness diagnostics: worker-argument/provider status.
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

/// One blocked (refuse-to-operate) entry surfaced by
/// the status reporter. Built from queue entries in
/// `NeedsAttention` phase that carry both
/// `blocked_source` and `blocked_recovery_hint` — the
/// `recent_errors` list still surfaces blocked info for
/// backwards compatibility, but this struct is the
/// authoritative contract for the dedicated `blocked
/// issues` section and the JSON `blocked_issues` field.
#[derive(Clone, Debug, Serialize)]
pub struct BlockedEntry {
    /// Display key, e.g. `owner/repo#42`.
    pub issue_key: String,
    /// Stable source tag (`worktree/dirty_main`,
    /// `worktree/path_collision`, `queue/claim_mismatch`).
    pub blocked_source: String,
    /// Canonical recovery command the operator should
    /// run to unstick the entry.
    pub blocked_recovery_hint: String,
    /// Last error text recorded when the entry was
    /// routed to `NeedsAttention`. Empty string when
    /// the entry has no recorded reason.
    pub last_error: String,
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
/// the `--json` consumer can detect the version.
///
/// 7.10.0 — readiness keys `bridge`/`harness` retired in
/// favour of `worker` (`present`/`missing`/`not-applicable`)
/// for the configured worker argv[1] (P6-1/L7).
///
/// 7.9.0 — added `doctor.disk_classes` (per-class artefact
/// bytes) and `doctor.processor_log_degraded` so status
/// surfaces the doctor disk/log diagnostics without opening
/// doctor.json.
///
/// 7.8.0 — added `review_phases` (zero-filled auto-review
/// queue counts) so `caduceus status` / `/caduceus-status`
/// surface dual-job activity without a second subprocess.
///
/// 7.7.0 — added the informational `doctor` field.
///
/// 7.6.0 — added `blocked_issues` field on
/// `StatusReport` carrying dedicated `BlockedEntry`
/// records for queue entries stuck in `NeedsAttention`
/// because of a refuse-to-operate condition. The field
/// is additive: the section is omitted from the human
/// output when empty, and the JSON array is always
/// present (empty array on a healthy state).
pub const STATUS_SCHEMA_VERSION: &str = "7.10.0";

/// Staleness threshold for live workers. A heartbeat
/// older than this is reported as `stale` rather than
/// `fresh`. The contract pins the value at 90 seconds.
/// Published so tests pin the fresh/stale boundary
/// against this const instead of duplicating the
/// threshold literal (#623 item 2).
pub const HEARTBEAT_STALE_SECONDS: i64 = 90;
