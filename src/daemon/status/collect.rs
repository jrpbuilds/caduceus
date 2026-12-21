use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use chrono::{DateTime, Utc};

use crate::state::meta::StateMeta;
use crate::state::queue::{Phase, QueueState};
use crate::state::review::{parse_review_queue_state, ReviewPhase, REVIEW_QUEUE_FILENAME};
use crate::worker::supervisor::read_heartbeat_record;

use super::types::{BlockedEntry, LiveWorker, HEARTBEAT_STALE_SECONDS};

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

const PHASE_VARIANTS: &[Phase] = &[
    Phase::Queued,
    Phase::InProgress,
    Phase::Previewed,
    Phase::Done,
    Phase::Failed,
    Phase::Skipped,
    Phase::NeedsAttention,
    Phase::AwaitingReview,
];

pub(super) fn phase_label(phase: Phase) -> &'static str {
    match phase {
        Phase::Queued => "queued",
        Phase::InProgress => "in_progress",
        Phase::Previewed => "previewed",
        Phase::Done => "done",
        Phase::Failed => "failed",
        Phase::Skipped => "skipped",
        Phase::NeedsAttention => "needs_attention",
        Phase::AwaitingReview => "awaiting_review",
    }
}

pub(super) fn empty_phases() -> BTreeMap<String, u64> {
    let mut phases: BTreeMap<String, u64> = BTreeMap::new();
    for variant in PHASE_VARIANTS {
        phases.insert(phase_label(*variant).to_string(), 0);
    }
    phases
}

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

/// Compute the FIFO next-head and the earliest future
/// eligibility. The `next_head` is the first `Queued`
/// entry whose `next_attempt_at` is unset or in the past;
/// `next_head_earliest_eligibility` is the earliest
/// future `next_attempt_at` among all queued entries.
pub fn compute_next_head(
    queue: &QueueState,
    now: DateTime<Utc>,
) -> (Option<String>, Option<DateTime<Utc>>) {
    let mut earliest_future: Option<DateTime<Utc>> = None;
    let mut head: Option<String> = None;
    // The queue is a BTreeMap keyed by lowercase display
    // key, so iteration order is the canonical lexical
    // FIFO. The first eligible entry wins.
    for (display_key, entry) in queue.entries.iter() {
        if entry.phase != Phase::Queued {
            continue;
        }
        match entry.next_attempt_at {
            Some(at) if at > now => {
                if earliest_future.is_none_or(|e| at < e) {
                    earliest_future = Some(at);
                }
            }
            _ => {
                if head.is_none() {
                    head = Some(display_key.clone());
                }
            }
        }
    }
    (head, earliest_future)
}

pub(super) fn collect_recent_errors(queue: &QueueState, meta: &StateMeta) -> Vec<String> {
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
    // Pull the most recent `last_error` from each
    // non-terminal entry. Terminal phases are excluded
    // because they aren't actionable. NeedsAttention entries
    // additionally surface the stable source tag and the
    // recovery hint so operators don't have to parse error
    // text at the console.
    for entry in queue.entries.values() {
        if entry.phase == Phase::Done
            || entry.phase == Phase::Skipped
            || entry.phase == Phase::InProgress
        {
            continue;
        }
        if let Some(err) = &entry.last_error {
            errors.push(format!("{}: {}", entry.key.display_key(), err));
        }
        if entry.phase == Phase::NeedsAttention {
            if let Some(source) = &entry.blocked_source {
                errors.push(format!(
                    "{}: blocked: source = {}",
                    entry.key.display_key(),
                    source
                ));
            }
            if let Some(hint) = &entry.blocked_recovery_hint {
                errors.push(format!(
                    "{}: blocked: recovery = {}",
                    entry.key.display_key(),
                    hint
                ));
            }
        }
    }
    errors.truncate(MAX_RECENT_ERRORS);
    errors
}

/// Build the dedicated `blocked_issues` surface from
/// queue entries in `NeedsAttention` phase that carry
/// the typed block metadata. Entries without both
/// `blocked_source` and `blocked_recovery_hint` are
/// skipped — those fields are set only by the
/// terminal-block dispatch path, so a `NeedsAttention`
/// entry without them is a legacy state that the
/// reporter cannot present coherently here (the
/// `recent_errors` list still surfaces it for context).
pub(super) fn collect_blocked_issues(queue: &QueueState) -> Vec<BlockedEntry> {
    let mut out: Vec<BlockedEntry> = Vec::new();
    for entry in queue.entries.values() {
        if entry.phase != Phase::NeedsAttention {
            continue;
        }
        let (Some(source), Some(hint)) = (
            entry.blocked_source.as_ref(),
            entry.blocked_recovery_hint.as_ref(),
        ) else {
            continue;
        };
        out.push(BlockedEntry {
            issue_key: entry.key.display_key(),
            blocked_source: source.clone(),
            blocked_recovery_hint: hint.clone(),
            last_error: entry.last_error.clone().unwrap_or_default(),
        });
    }
    // Deterministic ordering — the report is rendered
    // for humans, and grep-ability across runs depends
    // on a stable iteration order. BTreeMap iterates in
    // lexical display-key order, which matches the
    // queue's FIFO convention.
    out.sort_by(|a, b| a.issue_key.cmp(&b.issue_key));
    out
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
