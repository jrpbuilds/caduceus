//! Durable finalization checkpoints — the crash-safe record of
//! every stage transition.
//!
//! Each checkpoint is written *after* its corresponding external
//! effect (commit, push, PR creation, comment, close) succeeds.
//! Recovery reads the last durable checkpoint for a given `run_id`
//! and resumes from the next stage.
//!
//! The backing table is the `checkpoints` table in the SQLite
//! state store (schema in [`crate::state::store`]).
//!
//! ## Contract
//!
//! The finalization sequence is:
//!
//! ```text
//! ResultValidated -> Committed -> Pushed -> PrCreated -> Commented
//!   -> AwaitingReview -> Done
//! InvestigationReady -> InvestigationCommented -> Done
//! ```
//!
//! Each checkpoint is committed after the corresponding external
//! effect succeeds. Recovery resumes from the last durable
//! checkpoint and uses idempotency keys or remote reconciliation
//! so a crash does not duplicate commits, pushes, pull requests,
//! comments, or issue updates.
//!
//! The investigation stages (`InvestigationReady` /
//! `InvestigationCommented`) carry no `remote_marker` — the
//! GitHub comment idempotency check uses the `run_id`-bearing
//! `<!-- automation-investigation:... -->` marker on the comment
//! itself instead. (In v2.0.0 these stages are retained only for
//! parse compat with surviving v1.0.0-era checkpoints; see the removal
//! checklist in `docs/migration.md`.)
//!
//! For code tickets the queue's durable `FinalizationCheckpoint`
//! (not just the SQLite row) is persisted at every pre-PR stage —
//! `ResultValidated`, `Committed`, `Pushed` — as well as at
//! `PrCreated`, so a crash after a commit or push resumes at the
//! recorded stage instead of re-dispatching the worker.
//! Ordering is always SQLite `checkpoint(...)` first, then the queue
//! save, so the queue field never advertises a stage whose SQLite row
//! is missing.

use std::path::Path;

use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};

use crate::infra::error::{CaduceusError, CaduceusResult};

/// A row from the `checkpoints` table.
#[derive(Clone, Debug, PartialEq)]
pub struct CheckpointRow {
    /// Run identifier.
    pub run_id: String,
    /// The checkpoint stage (snake_case string, matches
    /// `FinalizationStage::as_str()`).
    pub stage: String,
    /// Optional JSON payload carried with the checkpoint
    /// (e.g. commit OID, PR number, remote markers).
    pub checkpoint_data: Option<String>,
    /// RFC-3339 timestamp of when the checkpoint was created.
    pub created_at: String,
    /// Durable operation ID derived from the run and stage
    ///. Persisted together with the checkpoint,
    /// which is written *after* the external effect succeeds.
    /// NULL for pre-migration checkpoints.
    pub operation_id: Option<String>,
    /// Exact remote marker (e.g. commit SHA, PR number,
    /// comment ID) used for reconciliation. Persisted *after*
    /// the external effect succeeds. NULL for pre-migration
    /// checkpoints and for stages with no external effect.
    pub remote_marker: Option<String>,
}

impl CheckpointRow {
    /// Parse the `stage` field back into a [`FinalizationStage`].
    pub fn stage_enum(&self) -> Option<FinalizationStage> {
        FinalizationStage::from_str(&self.stage)
    }
}

/// Persist a checkpoint for the given `run_id` and `stage`.
///
/// The checkpoint is written with `INSERT OR REPLACE` so
/// re-persisting the same `(run_id, stage)` pair is idempotent
/// (the `created_at` is refreshed).
///
/// `checkpoint_data` is an optional JSON payload that carries
/// operation-specific markers (commit OID, PR number, etc.).
/// It must be `None` or a valid JSON string.
///
/// `operation_id` is the durable operation ID derived from the
/// run and stage. Persisted together with the
/// checkpoint, which is written *after* the external effect
/// succeeds.
///
/// `remote_marker` is the exact remote marker (e.g. commit SHA,
/// PR number, comment ID) persisted *after* the external effect
/// succeeds, used for reconciliation.
///
/// ## Crash guarantee
///
/// The checkpoint is written and committed *after* the
/// caller finishes the corresponding external effect.
/// If the daemon crashes between the external effect and
/// this write, recovery resumes from the previous stage's
/// checkpoint and re-executes the effect idempotently
/// (the effect itself is idempotent: `git commit` on
/// already-committed content no-ops, `git push` on an
/// already-current ref is a no-op, the PR is found by
/// branch name, the completion comment is found by the
/// `<!-- automation-run:<run_id> -->` marker).
pub fn persist_checkpoint(
    conn: &Connection,
    run_id: &str,
    stage: FinalizationStage,
    checkpoint_data: Option<&str>,
    operation_id: Option<&str>,
    remote_marker: Option<&str>,
) -> CaduceusResult<()> {
    let now = chrono::Utc::now().to_rfc3339();
    let stage_str = stage.as_str();

    conn.execute(
        "INSERT OR REPLACE INTO checkpoints (run_id, stage, checkpoint_data, created_at, operation_id, remote_marker)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![run_id, stage_str, checkpoint_data, now, operation_id, remote_marker],
    )
    .map_err(|e| CaduceusError::StateCorrupt {
        path: std::path::PathBuf::from("<checkpoints>"),
        message: format!("cannot persist checkpoint ({run_id}, {stage_str}): {e}"),
    })?;

    Ok(())
}

/// Stage-progression rank for ordering checkpoint rows.
///
/// "Newest" must mean *furthest stage reached*, not latest
/// write: `persist_checkpoint` uses `INSERT OR REPLACE`,
/// which refreshes `created_at` on re-persist, so a
/// re-persisted early stage would otherwise look newer than
/// the furthest stage (and wall-clock skew breaks
/// `created_at` ordering outright). `done` outranks both
/// chains' terminal stages, since investigation runs also
/// checkpoint `done` at completion. Unknown stage strings
/// rank below every known stage.
const STAGE_RANK_CASE: &str = "CASE stage \
    WHEN 'result_validated' THEN 0 \
    WHEN 'committed' THEN 1 \
    WHEN 'pushed' THEN 2 \
    WHEN 'pr_created' THEN 3 \
    WHEN 'commented' THEN 4 \
    WHEN 'awaiting_review' THEN 5 \
    WHEN 'investigation_ready' THEN 6 \
    WHEN 'investigation_commented' THEN 7 \
    WHEN 'done' THEN 8 \
    ELSE -1 END";

/// Return all checkpoints for a given `run_id`, ordered by
/// stage progression (see [`STAGE_RANK_CASE`]) then
/// `created_at` ascending.
///
/// Returns an empty vec when the run has no checkpoints.
pub fn checkpoint_for_run(conn: &Connection, run_id: &str) -> CaduceusResult<Vec<CheckpointRow>> {
    let sql = format!(
        "SELECT run_id, stage, checkpoint_data, created_at, operation_id, remote_marker FROM checkpoints WHERE run_id = ?1 ORDER BY {STAGE_RANK_CASE} ASC, created_at ASC, rowid ASC"
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| CaduceusError::StateCorrupt {
            path: std::path::PathBuf::from("<checkpoints>"),
            message: format!("cannot prepare checkpoint query: {e}"),
        })?;

    let rows = stmt
        .query_map(params![run_id], |row| {
            Ok(CheckpointRow {
                run_id: row.get(0)?,
                stage: row.get(1)?,
                checkpoint_data: row.get(2)?,
                created_at: row.get(3)?,
                operation_id: row.get(4)?,
                remote_marker: row.get(5)?,
            })
        })
        .map_err(|e| CaduceusError::StateCorrupt {
            path: std::path::PathBuf::from("<checkpoints>"),
            message: format!("cannot query checkpoints: {e}"),
        })?;

    // Decode failures surface as corruption — silently
    // dropping rows here hid them from every caller.
    let mut collected = Vec::new();
    for row in rows {
        collected.push(row.map_err(|e| CaduceusError::StateCorrupt {
            path: std::path::PathBuf::from("<checkpoints>"),
            message: format!("cannot decode checkpoint row: {e}"),
        })?);
    }

    Ok(collected)
}

/// Return the last (most recent) checkpoint for a given `run_id`,
/// or `None` if the run has no checkpoints.
///
/// "Most recent" is the furthest stage reached (see
/// [`STAGE_RANK_CASE`]), with latest write breaking ties
/// within a stage. Only a genuinely empty result is `None`:
/// transient/read errors (SQLITE_BUSY, SQLITE_IOERR, decode
/// failures) propagate as `StateCorrupt` so resume fails
/// closed instead of treating a read failure as "no
/// checkpoint" and re-dispatching external effects via
/// `StartFresh`.
pub fn last_checkpoint_for_run(
    conn: &Connection,
    run_id: &str,
) -> CaduceusResult<Option<CheckpointRow>> {
    let sql = format!(
        "SELECT run_id, stage, checkpoint_data, created_at, operation_id, remote_marker FROM checkpoints \
         WHERE run_id = ?1 ORDER BY {STAGE_RANK_CASE} DESC, created_at DESC, rowid DESC LIMIT 1"
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| CaduceusError::StateCorrupt {
            path: std::path::PathBuf::from("<checkpoints>"),
            message: format!("cannot prepare last-checkpoint query: {e}"),
        })?;

    let result = stmt
        .query_row(params![run_id], |row| {
            Ok(CheckpointRow {
                run_id: row.get(0)?,
                stage: row.get(1)?,
                checkpoint_data: row.get(2)?,
                created_at: row.get(3)?,
                operation_id: row.get(4)?,
                remote_marker: row.get(5)?,
            })
        })
        .map(Some)
        .or_else(|err| match err {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(CaduceusError::StateCorrupt {
                path: std::path::PathBuf::from("<checkpoints>"),
                message: format!("cannot query last checkpoint for run {run_id}: {other}"),
            }),
        });

    result
}

/// Delete all checkpoints for a given `run_id`, returning the
/// number of rows removed. Used when a generation completes or
/// is archived.
pub fn delete_checkpoints_for_run(conn: &Connection, run_id: &str) -> CaduceusResult<u64> {
    let removed = conn
        .execute("DELETE FROM checkpoints WHERE run_id = ?1", params![run_id])
        .map_err(|e| CaduceusError::StateCorrupt {
            path: std::path::PathBuf::from("<checkpoints>"),
            message: format!("cannot delete checkpoints for run {run_id}: {e}"),
        })?;
    Ok(removed as u64)
}

/// Delete all checkpoint rows for `run_id` from the store rooted
/// at `state_dir`, returning the number of rows removed.
///
/// Production callers invoke this only at terminal run
/// transitions (durable `Done`): resume paths consult these
/// rows only while a run is in flight, so a completed run's
/// rows are dead weight. In-flight runs are never passed here.
pub fn delete_checkpoints_for_run_in(state_dir: &Path, run_id: &str) -> CaduceusResult<u64> {
    let conn = crate::state::store::open_in(state_dir)?;
    delete_checkpoints_for_run(&conn, run_id)
}

/// Delete a specific checkpoint for a given `(run_id, stage)`.
pub fn delete_checkpoint(
    conn: &Connection,
    run_id: &str,
    stage: FinalizationStage,
) -> CaduceusResult<()> {
    let stage_str = stage.as_str();
    conn.execute(
        "DELETE FROM checkpoints WHERE run_id = ?1 AND stage = ?2",
        params![run_id, stage_str],
    )
    .map_err(|e| CaduceusError::StateCorrupt {
        path: std::path::PathBuf::from("<checkpoints>"),
        message: format!("cannot delete checkpoint ({run_id}, {stage_str}): {e}"),
    })?;
    Ok(())
}

/// Finalization stage. Persisted atomically after every idempotent side
/// effect (see the contract in `src/state/checkpoints.rs`).
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[serde(deny_unknown_fields)]
pub enum FinalizationStage {
    ResultValidated,
    Committed,
    Pushed,
    PrCreated,
    Commented,
    AwaitingReview,
    Done,
    InvestigationReady,
    InvestigationCommented,
}

impl FinalizationStage {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ResultValidated => "result_validated",
            Self::Committed => "committed",
            Self::Pushed => "pushed",
            Self::PrCreated => "pr_created",
            Self::Commented => "commented",
            Self::AwaitingReview => "awaiting_review",
            Self::Done => "done",
            Self::InvestigationReady => "investigation_ready",
            Self::InvestigationCommented => "investigation_commented",
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Option<Self> {
        Some(match s {
            "result_validated" => Self::ResultValidated,
            "committed" => Self::Committed,
            "pushed" => Self::Pushed,
            "pr_created" => Self::PrCreated,
            "commented" => Self::Commented,
            "awaiting_review" => Self::AwaitingReview,
            "done" => Self::Done,
            "investigation_ready" => Self::InvestigationReady,
            "investigation_commented" => Self::InvestigationCommented,
            _ => return None,
        })
    }
}
