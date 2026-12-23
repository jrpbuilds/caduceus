use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use chrono::Utc;

use crate::state::meta::StateMeta;
use crate::state::review::{parse_review_queue_state, ReviewPhase, REVIEW_QUEUE_FILENAME};
use crate::worker::supervisor::read_heartbeat_record;

use super::types::{LiveWorker, HEARTBEAT_STALE_SECONDS};

const REVIEW_PHASE_VARIANTS: &[ReviewPhase] = &[
    ReviewPhase::Queued,
    ReviewPhase::InProgress,
    ReviewPhase::Done,
    ReviewPhase::Failed,
    ReviewPhase::Skipped,
    ReviewPhase::NeedsAttention,
];

/// Maximum number of recent errors surfaced by
/// `StatusReport::recent_errors`.
const MAX_RECENT_ERRORS: usize = 10;

pub(super) fn empty_review_phases() -> BTreeMap<String, u64> {
    let mut phases: BTreeMap<String, u64> = BTreeMap::new();
    for variant in REVIEW_PHASE_VARIANTS {
        phases.insert(variant.as_str().to_string(), 0);
    }
    phases
}

/// Count review phases without opening [`crate::state::review::ReviewStore`].
///
/// Store open creates `review-claims/` and, on sqlite, runs migrations.
/// Status stays read-only: a missing queue is a zero-filled map; a
/// present file or database is parsed in place. Failures leave zeros
/// and append a note to `diagnostics`.
pub(super) fn collect_review_phases(
    state_dir: &Path,
    state_backend: &str,
    diagnostics: &mut Vec<String>,
) -> BTreeMap<String, u64> {
    let mut phases = empty_review_phases();
    let loaded = if state_backend == "sqlite" {
        read_review_phase_counts_sqlite(state_dir)
    } else {
        read_review_phase_counts_json(state_dir)
    };
    match loaded {
        Ok(counts) => {
            for (label, count) in counts {
                *phases.entry(label).or_insert(0) += count;
            }
        }
        Err(message) => diagnostics.push(message),
    }
    phases
}

fn read_review_phase_counts_json(state_dir: &Path) -> Result<Vec<(String, u64)>, String> {
    let path = state_dir.join(REVIEW_QUEUE_FILENAME);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(format!(
                "review queue unavailable: cannot read {}: {err}",
                path.display()
            ));
        }
    };
    let state = parse_review_queue_state(&text)
        .map_err(|err| format!("review queue unavailable: {err}"))?;
    let mut counts: BTreeMap<String, u64> = BTreeMap::new();
    for entry in state.entries.values() {
        *counts.entry(entry.phase.as_str().to_string()).or_insert(0) += 1;
    }
    Ok(counts.into_iter().collect())
}

fn read_review_phase_counts_sqlite(state_dir: &Path) -> Result<Vec<(String, u64)>, String> {
    let path = state_dir.join(crate::state::store::DB_FILENAME);
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let conn =
        rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|err| format!("review queue unavailable: {err}"))?;
    let mut stmt = conn
        .prepare("SELECT phase, COUNT(*) FROM review_queue_entries GROUP BY phase")
        .map_err(|err| format!("review queue unavailable: {err}"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })
        .map_err(|err| format!("review queue unavailable: {err}"))?;
    let mut counts = Vec::new();
    for row in rows {
        let (phase, count) = row.map_err(|err| format!("review queue unavailable: {err}"))?;
        if count > 0 {
            counts.push((phase, count as u64));
        }
    }
    Ok(counts)
}

pub(super) fn collect_recent_errors(meta: &StateMeta) -> Vec<String> {
    let mut errors: Vec<String> = Vec::new();
    if let Some(last) = &meta.last_error {
        errors.push(format!("daemon: {last}"));
    }
    for diag in meta.recent_diagnostics.iter().rev() {
        errors.push(format!(
            "diagnostic [{}]: {}",
            diag.code,
            match &diag.issue_key {
                Some(k) => k.display_key(),
                None => "-".to_string(),
            }
        ));
    }
    errors.truncate(MAX_RECENT_ERRORS);
    errors
}

pub(super) fn collect_live_workers(state_dir: &Path) -> Vec<LiveWorker> {
    let runs_dir = state_dir.join("runs");
    let entries = match fs::read_dir(&runs_dir) {
        Ok(e) => e,
        Err(_) => return Vec::new(),
    };
    let now = Utc::now();
    let mut workers = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        // Symlink rejection: a symlinked heartbeat is
        // never accepted, even if the target is fresh.
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.ends_with(".heartbeat") {
            continue;
        }
        // Read the versioned envelope. `None` means
        // missing / malformed — skip.
        let Some(record) = read_heartbeat_record(&path) else {
            continue;
        };
        // The contract pins the staleness window at
        // `HEARTBEAT_STALE_SECONDS` regardless of mtime.
        // The reporter uses
        // saturating elapsed-time arithmetic so a future
        // heartbeat (record.updated_at > now) is
        // surfaced as `fresh` with `age = 0`.
        let elapsed = now.signed_duration_since(record.updated_at);
        let age_seconds = elapsed.num_seconds().max(0);
        let freshness = if age_seconds <= HEARTBEAT_STALE_SECONDS {
            "fresh".to_string()
        } else {
            "stale".to_string()
        };
        // Both fresh and stale workers are surfaced so
        // the operator can investigate; the `freshness`
        // marker tells them which is which.
        workers.push(LiveWorker {
            run_id: record.run_id,
            issue: record.target.clone(),
            pid: record.pid,
            started_at: record.started_at,
            updated_at: record.updated_at,
            transcript_path: record.transcript_path,
            freshness,
        });
    }
    // Sort by run_id so the output is deterministic.
    workers.sort_by(|a, b| a.run_id.cmp(&b.run_id));
    workers
}
