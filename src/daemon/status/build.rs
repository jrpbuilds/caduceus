use std::collections::BTreeMap;
use std::path::Path;

use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::state::meta::{MetaStore, StateMeta};

use super::collect::{
    collect_live_workers, collect_recent_errors, collect_review_phases, empty_review_phases,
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
    if !state_dir.exists() {
        let report = empty_report(state_dir);
        return Ok((report, Some(StatusDiagnostic::NoState)));
    }

    // 1. Load metadata strictly from the configured backend.
    //    A corrupt metadata file preserves the file and
    //    surfaces a diagnostic.
    let (meta_snapshot, meta_corrupt) = match load_status_meta(state_dir, state_backend) {
        Ok(loaded) => loaded,
        Err(err) => {
            let (path, message) = match &err {
                CaduceusError::StateCorrupt { path, message } => (path.clone(), message.clone()),
                _ if state_backend == "sqlite" => (
                    state_dir.join(crate::state::store::DB_FILENAME),
                    format!("metadata load failed: {err}"),
                ),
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

    // 2. Shared assembly core. Recent errors and the
    //    metadata fields are derived from the snapshot
    //    alone — the same core the synthetic-snapshot seam
    //    (`build_report_from_state`) runs. Disk-derived
    //    fields overwrite the core's defaults below.
    let mut report = build_report_from_state(state_dir, &meta_snapshot);

    // 3. Live workers from heartbeats. The reporter
    //    filters for `*.heartbeat` regular files whose
    //    mtime is within the staleness window. The
    //    `read_heartbeat_record` helper parses the
    //    executor's versioned envelope.
    report.live_workers = collect_live_workers(state_dir);

    // 4. Review-queue phase counts. Best-effort: a missing
    //     or empty store zero-fills; a corrupt store leaves
    //     zeros and records a diagnostic note so
    //     status still succeeds (exit codes stay on meta).
    let mut diagnostics = Vec::new();
    report.review_phases = collect_review_phases(state_dir, state_backend, &mut diagnostics);
    report.diagnostics = diagnostics;

    // 5. The metadata reports `state_corrupt` if the
    //    marker file is present. The CLI refuses to tick
    //    in that mode.
    report.state_corrupt = meta_corrupt;

    // 6. Readiness diagnostics: provider status. The worker
    //    script probe is gone with the host worker setting; the
    //    key stays `not-applicable` so the schema is
    //    unchanged.
    let mut readiness = BTreeMap::new();
    readiness.insert("worker".to_string(), "not-applicable".to_string());
    readiness.insert("provider".to_string(), "not-applicable".to_string());
    report.readiness = Some(readiness);

    Ok((report, None))
}

/// Load the status metadata snapshot from the configured
/// backend. The SQLite branch never creates a missing store:
/// status is read-only, so an absent database reads as the
/// empty envelope exactly like a missing JSON file.
fn load_status_meta(state_dir: &Path, state_backend: &str) -> CaduceusResult<(StateMeta, bool)> {
    if state_backend == "sqlite" {
        let db_path = state_dir.join(crate::state::store::DB_FILENAME);
        if !db_path.is_file() {
            return Ok((StateMeta::empty(), false));
        }
        let store = MetaStore::open_sqlite(state_dir)?;
        let corrupt = store.is_corrupt();
        // Checked reload: a stale cache must surface as corrupt
        // state here, never present as the current meta.
        return Ok((store.snapshot_checked()?, corrupt));
    }
    let store = MetaStore::open(state_dir)?;
    let corrupt = store.is_corrupt();
    Ok((store.snapshot_checked()?, corrupt))
}

fn empty_report(state_dir: &Path) -> StatusReport {
    StatusReport {
        version: STATUS_SCHEMA_VERSION.to_string(),
        state_dir: state_dir.to_path_buf(),
        last_tick_started: None,
        last_tick_finished: None,
        last_outcome: None,
        last_http_status: None,
        next_allowed_poll_at: None,
        review_phases: empty_review_phases(),
        recent_errors: Vec::new(),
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
/// snapshot. This is the shared assembly core: the
/// production disk path (`build_report`) runs it over the
/// loaded snapshot and then overwrites the disk-derived
/// fields (live workers, review phases, readiness,
/// `state_corrupt`), while the integration tests call it
/// directly with synthetic snapshots they already have in
/// scope. Fields the core cannot
/// derive from the snapshot keep synthetic defaults here.
pub fn build_report_from_state(state_dir: &Path, meta: &StateMeta) -> StatusReport {
    let recent_errors = collect_recent_errors(meta);
    StatusReport {
        version: STATUS_SCHEMA_VERSION.to_string(),
        state_dir: state_dir.to_path_buf(),
        last_tick_started: meta.last_tick_started,
        last_tick_finished: meta.last_tick_finished,
        last_outcome: meta.last_outcome,
        last_http_status: meta.last_http_status,
        next_allowed_poll_at: meta.next_allowed_poll_at,
        review_phases: empty_review_phases(),
        recent_errors,
        rate_limit: meta.rate_limit.clone(),
        live_workers: Vec::new(),
        diagnostics: Vec::new(),
        state_corrupt: false,
        readiness: None,
        pool_state: None,
        doctor: read_doctor_status(state_dir),
    }
}
