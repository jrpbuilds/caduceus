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
//! ```
//!
//! Each checkpoint is committed after the corresponding external
//! effect succeeds. Recovery resumes from the last durable
//! checkpoint and uses idempotency keys or remote reconciliation
//! so a crash does not duplicate commits, pushes, pull requests,
//! comments, or issue updates.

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

/// Stage-progression rank for ordering checkpoint rows.
///
/// "Newest" must mean *furthest stage reached*, not latest
/// write: writes use `INSERT OR REPLACE`, which refreshes
/// `created_at` on re-persist, so a re-persisted early stage
/// would otherwise look newer than the furthest stage (and
/// wall-clock skew breaks `created_at` ordering outright).
/// Unknown stage strings rank below every known stage.
const STAGE_RANK_CASE: &str = "CASE stage \
    WHEN 'result_validated' THEN 0 \
    WHEN 'committed' THEN 1 \
    WHEN 'pushed' THEN 2 \
    WHEN 'pr_created' THEN 3 \
    WHEN 'commented' THEN 4 \
    WHEN 'awaiting_review' THEN 5 \
    WHEN 'done' THEN 6 \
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
pub fn delete_checkpoints_for_run_in(state_dir: &Path, run_id: &str) -> CaduceusResult<u64> {
    let conn = crate::state::store::open_in(state_dir)?;
    delete_checkpoints_for_run(&conn, run_id)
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
            _ => return None,
        })
    }
}
