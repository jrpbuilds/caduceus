use std::collections::BTreeMap;
use std::path::Path;

use chrono::Utc;

use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::state::meta::{MetaStore, StateMeta};
use crate::state::queue::{QueueState, StateStore};

use super::collect::{
    collect_blocked_issues, collect_live_workers, collect_recent_errors, collect_review_phases,
    compute_next_head, empty_phases, empty_review_phases, phase_label,
};
use super::types::{read_doctor_status, StatusDiagnostic, StatusReport, STATUS_SCHEMA_VERSION};

/// Build a [`super::types::StatusReport`] for `state_dir` without
/// consuming the lock. The reporter is read-only and
/// always safe to run alongside an active tick.
///
/// `state_backend` mirrors `Config.state_backend` (`"sqlite"`
/// or `"json"`) so review phase counts load from the same
/// store the daemon / `caduceus review` list path use.
pub fn build_report(
    state_dir: &Path,
    state_backend: &str,
) -> CaduceusResult<(StatusReport, Option<StatusDiagnostic>)> {
    build_report_with_worker_arg(state_dir, state_backend, None)
}

/// [`build_report`] with the configured worker command's script
/// argument (argv[1]) for the readiness probe (P6-1/L7:
/// genericised from the former bridge-filename probe — any
/// worker script path is probed the same way).
pub fn build_report_with_worker_arg(
    state_dir: &Path,
    state_backend: &str,
    worker_arg: Option<&str>,
) -> CaduceusResult<(StatusReport, Option<StatusDiagnostic>)> {
    if !state_dir.exists() {
        let report = empty_report(state_dir);
        return Ok((report, Some(StatusDiagnostic::NoState)));
    }

    // 1. Load metadata strictly. A corrupt metadata file
    //    preserves the file and surfaces a diagnostic.
    let meta = match MetaStore::open(state_dir) {
        Ok(m) => m,
        Err(err) => {
            let (path, message) = match &err {
                CaduceusError::StateCorrupt { path, message } => (path.clone(), message.clone()),
                _ => (
                    state_dir.join("state_meta.json"),
                    format!("metadata load failed: {err}"),
                ),
            };
            let report = empty_report(state_dir);
            return Ok((
                report,
                Some(StatusDiagnostic::CorruptState { path, message }),
            ));
        }
    };

    // 2. Read the queue state. A corrupt queue file is
    //    preserved and surfaces a distinct diagnostic.
    //    The store's `open` calls
    //    `load_validated`, so a corrupt file produces a
    //    `StateCorrupt` error from `StateStore::open`
    //    itself; we route both the open and snapshot
    //    error paths through the same diagnostic.
    let store = match StateStore::open(state_dir) {
        Ok(s) => s,
        Err(err) => {
            let (path, message) = match &err {
                CaduceusError::StateCorrupt { path, message } => (path.clone(), message.clone()),
                _ => (
                    state_dir.join("state.json"),
                    format!("queue load failed: {err}"),
                ),
            };
            let report = empty_report(state_dir);
            return Ok((
                report,
                Some(StatusDiagnostic::CorruptQueue { path, message }),
            ));
        }
    };
    let queue = match store.snapshot() {
        Ok(s) => s,
        Err(err) => {
            let (path, message) = match &err {
                CaduceusError::StateCorrupt { path, message } => (path.clone(), message.clone()),
                _ => (
                    state_dir.join("state.json"),
                    format!("queue load failed: {err}"),
                ),
            };
            let report = empty_report(state_dir);
            return Ok((
                report,
                Some(StatusDiagnostic::CorruptQueue { path, message }),
            ));
        }
    };

    // 3. Shared assembly core. Phase counts (including
    //    `Previewed`), the FIFO eligible head, recent
    //    errors, blocked issues, and the metadata fields
    //    are derived from the snapshots alone — the same
    //    core the synthetic-snapshot seam
    //    (`build_report_from_state`) runs. Disk-derived
    //    fields overwrite the core's defaults below.
    let meta_snapshot = meta.snapshot();
    let mut report = build_report_from_state(state_dir, &meta_snapshot, &queue);

    // 4. Live workers from heartbeats. The reporter
    //    filters for `*.heartbeat` regular files whose
    //    mtime is within the staleness window. The
    //    `read_heartbeat_record` helper parses the
    //    supervisor's versioned envelope.
    report.live_workers = collect_live_workers(state_dir);

    // 5. Review-queue phase counts. Best-effort: a missing
    //     or empty store zero-fills; a corrupt store leaves
    //     zeros and records a diagnostic note so issue-queue
    //     status still succeeds (exit codes stay on meta/queue).
    let mut diagnostics = Vec::new();
    report.review_phases = collect_review_phases(state_dir, state_backend, &mut diagnostics);
    report.diagnostics = diagnostics;

    // 6. The metadata reports `state_corrupt` if the
    //    marker file is present. The CLI refuses to tick
    //    in that mode.
    report.state_corrupt = meta.is_corrupt();

    // 7. Readiness diagnostics: probe the configured worker
    //    script argument (argv[1]) and provider status (P6-1/L7).
    let mut readiness = BTreeMap::new();
    match worker_arg {
        Some(arg) if Path::new(arg).is_file() => {
            readiness.insert("worker".to_string(), "present".to_string());
        }
        Some(_) => {
            readiness.insert("worker".to_string(), "missing".to_string());
        }
        None => {
            readiness.insert("worker".to_string(), "not-applicable".to_string());
        }
    }
    readiness.insert("provider".to_string(), "not-applicable".to_string());
    report.readiness = Some(readiness);

    Ok((report, None))
}

fn empty_report(state_dir: &Path) -> StatusReport {
    let phases = empty_phases();
    StatusReport {
        version: STATUS_SCHEMA_VERSION.to_string(),
        state_dir: state_dir.to_path_buf(),
        last_tick_started: None,
        last_tick_finished: None,
        last_outcome: None,
        last_http_status: None,
        next_allowed_poll_at: None,
        phases,
        review_phases: empty_review_phases(),
        next_head: None,
        next_head_earliest_eligibility: None,
        recent_errors: Vec::new(),
        blocked_issues: Vec::new(),
        rate_limit: None,
        live_workers: Vec::new(),
        diagnostics: Vec::new(),
        state_corrupt: false,
        readiness: None,
        pool_state: None,
        doctor: read_doctor_status(state_dir),
    }
}

/// Build a [`super::types::StatusReport`] directly from a [`StateMeta`]
/// snapshot and a [`QueueState`] snapshot. This is the
/// shared assembly core: the production disk path
/// (`build_report`) runs it over the loaded snapshots and
/// then overwrites the disk-derived fields (live workers,
/// review phases, readiness, `state_corrupt`), while the
/// integration tests call it directly with synthetic
/// snapshots they already have in scope (#623 item 1,
/// option (a)). Fields the core cannot derive from the
/// snapshots keep synthetic defaults here.
pub fn build_report_from_state(
    state_dir: &Path,
    meta: &StateMeta,
    queue: &QueueState,
) -> StatusReport {
    let mut phases = empty_phases();
    for entry in queue.entries.values() {
        let key = phase_label(entry.phase).to_string();
        *phases.entry(key).or_insert(0) += 1;
    }
    let (next_head, next_head_earliest) = compute_next_head(queue, Utc::now());
    let recent_errors = collect_recent_errors(queue, meta);
    let blocked_issues = collect_blocked_issues(queue);
    StatusReport {
        version: STATUS_SCHEMA_VERSION.to_string(),
        state_dir: state_dir.to_path_buf(),
        last_tick_started: meta.last_tick_started,
        last_tick_finished: meta.last_tick_finished,
        last_outcome: meta.last_outcome,
        last_http_status: meta.last_http_status,
        next_allowed_poll_at: meta.next_allowed_poll_at,
        phases,
        review_phases: empty_review_phases(),
        next_head,
        next_head_earliest_eligibility: next_head_earliest,
        recent_errors,
        blocked_issues,
        rate_limit: meta.rate_limit.clone(),
        live_workers: Vec::new(),
        diagnostics: Vec::new(),
        state_corrupt: false,
        readiness: None,
        pool_state: None,
        doctor: read_doctor_status(state_dir),
    }
}
