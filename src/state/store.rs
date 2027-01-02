//! Versioned SQLite state store — the v1 runtime backend.
//!
//! Every stateful operation (metadata, circuit breakers, review
//! state) goes through this store. The schema is versioned so the
//! daemon can refuse an unknown schema before mutating data.
//!
//! ## Schema (v1)
//!
//! - `schema_version` — single-row version table (envelope check).
//! - `state_meta` — arbitrary key-value metadata (replaces
//!   `state_meta.json`).
//! - `circuit_state` — per-scope circuit-breaker state.
//! - `leases` — per-issue fenced leases.
//! - `oci_runs` — per-container lifecycle state.
//! - `review_queue_entries` / `review_state` / `review_history` /
//!   `review_ci_rejections` — the review-era tables.
//!
//! There are no migrations: a store whose version is not exactly
//! v1 is refused without mutation (see [`open`]).

use std::path::Path;

use rusqlite::{params, Connection, Transaction};
use serde::{Deserialize, Serialize};

use crate::infra::error::{CaduceusError, CaduceusResult};

/// Current schema version. Caduceus 3.0 starts clean: stores
/// written by pre-3.0 binaries (schema v2..=v13) and stores from
/// any future schema are refused at open without mutation.
pub const SCHEMA_VERSION: i64 = 1;

/// Name of the SQLite database file inside the state directory.
pub const DB_FILENAME: &str = "state.db";

pub(crate) const DEFAULT_BUSY_TIMEOUT_MS: u32 = 5000;

// Schema DDL (applied atomically at open time).

const SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS schema_version (
    version    INTEGER NOT NULL,
    migrated_at TEXT    NOT NULL
);

CREATE TABLE IF NOT EXISTS state_meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS circuit_state (
    scope TEXT NOT NULL,
    scope_id TEXT NOT NULL,
    state TEXT NOT NULL DEFAULT 'closed',
    consecutive_failures INTEGER NOT NULL DEFAULT 0,
    last_failure_at INTEGER,
    opened_at INTEGER,
    last_probe_at INTEGER,
    PRIMARY KEY (scope, scope_id)
);

CREATE TABLE IF NOT EXISTS leases (
  issue_key  TEXT PRIMARY KEY,
  owner_id  TEXT NOT NULL,
  fencing_token INTEGER NOT NULL,
  expires_at  INTEGER NOT NULL,
  state  TEXT NOT NULL CHECK(state IN ('held', 'released', 'expired'))
);

CREATE TABLE IF NOT EXISTS oci_runs (
  run_id  TEXT PRIMARY KEY,
  container_id  TEXT,
  state  TEXT NOT NULL,
  engine  TEXT NOT NULL,
  created_at  TEXT NOT NULL,
  updated_at  TEXT NOT NULL,
  daemon_id TEXT NOT NULL,
  issue_id  TEXT NOT NULL,
  worker_command_sha256 TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_oci_runs_container_id ON oci_runs(container_id);
CREATE INDEX IF NOT EXISTS idx_oci_runs_daemon_id ON oci_runs(daemon_id);
CREATE INDEX IF NOT EXISTS idx_oci_runs_state ON oci_runs(state);

CREATE TABLE IF NOT EXISTS review_queue_entries (
    review_key   TEXT PRIMARY KEY,
    owner        TEXT NOT NULL,
    repo         TEXT NOT NULL,
    pull_request INTEGER NOT NULL,
    head_sha     TEXT NOT NULL,
    base_sha     TEXT NOT NULL,
    base_ref     TEXT NOT NULL,
    merge_base   TEXT NOT NULL,
    phase        TEXT NOT NULL,
    attempts     INTEGER NOT NULL DEFAULT 0,
    last_error   TEXT,
    last_run_id  TEXT,
    next_attempt_at TEXT,
    queued_at    TEXT NOT NULL,
    updated_at   TEXT NOT NULL,
    review_generation INTEGER NOT NULL DEFAULT 1,
    blocked_source TEXT,
    blocked_recovery_hint TEXT
);
CREATE INDEX IF NOT EXISTS idx_review_queue_repo ON review_queue_entries(owner, repo, pull_request);
CREATE INDEX IF NOT EXISTS idx_review_queue_phase ON review_queue_entries(phase);

CREATE TABLE IF NOT EXISTS review_state (
    owner        TEXT NOT NULL,
    repo         TEXT NOT NULL,
    pull_request INTEGER NOT NULL,
    last_reviewed_head_sha TEXT,
    last_verdict TEXT,
    last_published_verdict TEXT,
    last_reviewed_at TEXT,
    sticky_comment_id INTEGER,
    last_run_id  TEXT,
    review_generation INTEGER NOT NULL DEFAULT 1,
    publication_state TEXT NOT NULL DEFAULT 'pending',
    publication_attempt_count INTEGER NOT NULL DEFAULT 0,
    next_publish_at TEXT,
    last_publish_error TEXT,
    check_state TEXT NOT NULL DEFAULT 'never_started',
    check_head_sha TEXT,
    check_run_id INTEGER,
    check_review_generation INTEGER,
    check_conclusion TEXT,
    check_last_error TEXT,
    check_last_error_class TEXT,
    check_attempt_count INTEGER NOT NULL DEFAULT 0,
    check_next_attempt_at TEXT,
    PRIMARY KEY (owner, repo, pull_request)
);

CREATE TABLE IF NOT EXISTS review_history (
    review_run_id TEXT PRIMARY KEY,
    owner        TEXT NOT NULL,
    repo         TEXT NOT NULL,
    pull_request INTEGER NOT NULL,
    head_sha     TEXT NOT NULL,
    review_generation INTEGER NOT NULL,
    completed_at TEXT NOT NULL,
    result_json  TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_review_history_repo ON review_history(owner, repo, pull_request);
CREATE INDEX IF NOT EXISTS idx_review_history_pr ON review_history(pull_request);
CREATE INDEX IF NOT EXISTS idx_review_history_head_sha ON review_history(owner, repo, pull_request, head_sha);
CREATE INDEX IF NOT EXISTS idx_review_history_completed_at ON review_history(completed_at);

CREATE TABLE IF NOT EXISTS review_ci_rejections (
    owner        TEXT NOT NULL,
    repo         TEXT NOT NULL,
    pull_request INTEGER NOT NULL,
    head_sha     TEXT NOT NULL,
    first_rejected_at TEXT,
    last_checked_at TEXT,
    recheck_count INTEGER NOT NULL DEFAULT 0,
    next_recheck_at TEXT,
    pr_updated_at TEXT,
    PRIMARY KEY (owner, repo, pull_request, head_sha)
);
CREATE INDEX IF NOT EXISTS idx_review_ci_rejections_pr
    ON review_ci_rejections(owner, repo, pull_request);
";

// Open / initialise.

/// Open or create a versioned SQLite database at `path`. If the
/// database is new it is initialised with the current schema. If
/// it already exists the schema version is checked:
///
/// - Equal to [`SCHEMA_VERSION`] → open, apply any missing tables.
/// - Higher than [`SCHEMA_VERSION`] → reject with
///   [`CaduceusError::StoreVersionUnsupported`]: pre-3.0 stores
///   (v2..=v13) need a fresh state directory, and stores from a
///   newer schema need a newer binary.
/// - Lower than [`SCHEMA_VERSION`] → reject with
///   [`CaduceusError::StateCorrupt`]: no migration path exists.
///
/// `PRAGMA journal_mode=WAL` is deferred until every refusal check
/// has passed, so a refused open never mutates the file (a rejected
/// store keeps its original journal mode and header bytes).
pub fn open(path: &Path) -> CaduceusResult<Connection> {
    open_with_busy_timeout_ms(path, DEFAULT_BUSY_TIMEOUT_MS)
}

fn open_with_busy_timeout_ms(path: &Path, busy_timeout_ms: u32) -> CaduceusResult<Connection> {
    let db_path = path.to_path_buf();
    let conn = Connection::open(path).map_err(|e| CaduceusError::StateCorrupt {
        path: db_path.clone(),
        message: format!("cannot open SQLite store at {}: {e}", path.display()),
    })?;

    // Deferred-WAL invariant: only non-mutating pragmas run until
    // the version and legacy-table checks below have passed, so a
    // refused open leaves the file byte-identical. The busy timeout
    // (5 s by default) keeps daemon/CLI writer contention on the
    // single WAL write slot from surfacing as an instant SQLITE_BUSY;
    // the SQLite default timeout is 0.
    conn.execute_batch(&format!(
        "PRAGMA foreign_keys=ON; PRAGMA busy_timeout={busy_timeout_ms};"
    ))
    .map_err(|e| CaduceusError::StateCorrupt {
        path: db_path.clone(),
        message: format!("cannot set pragmas: {e}"),
    })?;

    // Check / initialise schema version.
    let table_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='schema_version'",
            [],
            |row| row.get(0),
        )
        .map_err(|e| CaduceusError::StateCorrupt {
            path: db_path.clone(),
            message: format!("cannot probe schema_version table: {e}"),
        })?;

    if table_count == 0 {
        reject_legacy_tables(&conn, &db_path)?;
        conn.execute_batch("PRAGMA journal_mode=WAL;")
            .map_err(|e| CaduceusError::StateCorrupt {
                path: db_path.clone(),
                message: format!("cannot set journal mode: {e}"),
            })?;
        // Fresh database — initialise schema.
        init_schema(&conn, &db_path)?;
    } else {
        // Existing database — check version.
        let existing_version: i64 = conn
            .query_row("SELECT MAX(version) FROM schema_version", [], |row| {
                row.get(0)
            })
            .map_err(|e| CaduceusError::StateCorrupt {
                path: db_path.clone(),
                message: format!("cannot read schema_version: {e}"),
            })?;

        if existing_version > SCHEMA_VERSION {
            return Err(CaduceusError::StoreVersionUnsupported {
                backend: "sqlite",
                path: db_path,
                found: existing_version,
                supported: SCHEMA_VERSION,
                guidance: "Caduceus 3.0 uses SQLite schema v1: a pre-3.0 \
                           store (v2-v13) requires a fresh state directory, \
                           and a store written by a newer Caduceus requires \
                           upgrading the binary; see \
                           https://github.com/jrpbuilds/caduceus/blob/main/docs/recovery.md"
                    .to_string(),
            });
        }

        if existing_version < SCHEMA_VERSION {
            return Err(CaduceusError::StateCorrupt {
                path: db_path,
                message: format!(
                    "SQLite store has invalid schema v{existing_version}; \
                     Caduceus 3.0 uses SQLite schema v1 and refuses to open \
                     it without mutating data: reinitialise with a fresh \
                     state directory"
                ),
            });
        }

        reject_legacy_tables(&conn, &db_path)?;
        conn.execute_batch("PRAGMA journal_mode=WAL;")
            .map_err(|e| CaduceusError::StateCorrupt {
                path: db_path.clone(),
                message: format!("cannot set journal mode: {e}"),
            })?;

        // Ensure missing tables are created (idempotent).
        apply_schema(&conn, &db_path)?;
    }

    Ok(conn)
}

/// Refuse a store carrying a pre-3.0 legacy table: any deleted
/// table proves this database predates the clean v1 schema, so
/// opening must fail before WAL is enabled or any schema DDL runs.
fn reject_legacy_tables(conn: &Connection, db_path: &Path) -> CaduceusResult<()> {
    match conn.query_row(
        "SELECT name FROM sqlite_master \
         WHERE type = 'table' \
           AND name IN ('queue_entries', 'claims', 'checkpoints', 'circuit_breakers') \
         ORDER BY name ASC LIMIT 1",
        [],
        |row| row.get::<_, String>(0),
    ) {
        Ok(table) => Err(CaduceusError::StateCorrupt {
            path: db_path.to_path_buf(),
            message: format!(
                "SQLite store contains pre-3.0 legacy table '{table}'; \
                 Caduceus 3.0 uses a clean schema v1 and requires a \
                 fresh state directory"
            ),
        }),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(()),
        Err(e) => Err(CaduceusError::StateCorrupt {
            path: db_path.to_path_buf(),
            message: format!("cannot inspect sqlite_master for legacy tables: {e}"),
        }),
    }
}

fn init_schema(conn: &Connection, db_path: &Path) -> CaduceusResult<()> {
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| CaduceusError::StateCorrupt {
            path: db_path.to_path_buf(),
            message: format!("cannot start init transaction: {e}"),
        })?;

    apply_schema_in_tx(&tx, db_path)?;
    record_version_in_tx(&tx, db_path)?;

    tx.commit().map_err(|e| CaduceusError::StateCorrupt {
        path: db_path.to_path_buf(),
        message: format!("cannot commit init transaction: {e}"),
    })?;

    Ok(())
}

fn apply_schema(conn: &Connection, db_path: &Path) -> CaduceusResult<()> {
    conn.execute_batch(SCHEMA_SQL)
        .map_err(|e| CaduceusError::StateCorrupt {
            path: db_path.to_path_buf(),
            message: format!("cannot apply schema: {e}"),
        })?;
    ensure_review_ci_rejection_columns(conn, db_path)
}

fn apply_schema_in_tx(tx: &Transaction, db_path: &Path) -> CaduceusResult<()> {
    tx.execute_batch(SCHEMA_SQL)
        .map_err(|e| CaduceusError::StateCorrupt {
            path: db_path.to_path_buf(),
            message: format!("cannot apply schema in tx: {e}"),
        })?;
    ensure_review_ci_rejection_columns(tx, db_path)
}

/// Additive v1 upgrade: existing 4-column `review_ci_rejections`
/// tables keep `SCHEMA_VERSION == 1` and gain the backoff columns.
fn ensure_review_ci_rejection_columns(conn: &Connection, db_path: &Path) -> CaduceusResult<()> {
    let mut stmt = conn
        .prepare("PRAGMA table_info(review_ci_rejections)")
        .map_err(|e| CaduceusError::StateCorrupt {
            path: db_path.to_path_buf(),
            message: format!("cannot inspect review_ci_rejections columns: {e}"),
        })?;
    let names = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|e| CaduceusError::StateCorrupt {
            path: db_path.to_path_buf(),
            message: format!("cannot read review_ci_rejections columns: {e}"),
        })?;
    let mut present = std::collections::BTreeSet::new();
    for name in names {
        present.insert(name.map_err(|e| CaduceusError::StateCorrupt {
            path: db_path.to_path_buf(),
            message: format!("cannot read review_ci_rejections column name: {e}"),
        })?);
    }
    drop(stmt);
    const COLUMNS: &[(&str, &str)] = &[
        ("first_rejected_at", "TEXT"),
        ("last_checked_at", "TEXT"),
        ("recheck_count", "INTEGER NOT NULL DEFAULT 0"),
        ("next_recheck_at", "TEXT"),
        ("pr_updated_at", "TEXT"),
    ];
    for (name, decl) in COLUMNS {
        if present.contains(*name) {
            continue;
        }
        conn.execute(
            &format!("ALTER TABLE review_ci_rejections ADD COLUMN {name} {decl}"),
            [],
        )
        .map_err(|e| CaduceusError::StateCorrupt {
            path: db_path.to_path_buf(),
            message: format!("cannot add review_ci_rejections.{name}: {e}"),
        })?;
    }
    Ok(())
}

fn record_version_in_tx(tx: &Transaction, db_path: &Path) -> CaduceusResult<()> {
    let now = chrono::Utc::now().to_rfc3339();
    tx.execute(
        "INSERT INTO schema_version (version, migrated_at) VALUES (?1, ?2)",
        params![SCHEMA_VERSION, now],
    )
    .map_err(|e| CaduceusError::StateCorrupt {
        path: db_path.to_path_buf(),
        message: format!("cannot record schema version in tx: {e}"),
    })?;
    Ok(())
}

/// Open or create the database under `state_dir`.
pub fn open_in(state_dir: &Path) -> CaduceusResult<Connection> {
    open_in_with_busy_timeout_ms(state_dir, DEFAULT_BUSY_TIMEOUT_MS)
}

pub(crate) fn open_in_with_busy_timeout_ms(
    state_dir: &Path,
    busy_timeout_ms: u32,
) -> CaduceusResult<Connection> {
    let path = state_dir.join(DB_FILENAME);
    open_with_busy_timeout_ms(&path, busy_timeout_ms)
}

/// Checkpoint the WAL for the store in `state_dir` with
/// TRUNCATE semantics: fold frames back into the main database
/// file and reset the `-wal` file to zero length so it cannot
/// grow without bound between process starts. When readers hold
/// the WAL the checkpoint reports busy and folds nothing — that
/// is not an error (the next checkpoint retries, and un-checkpointed
/// frames remain recoverable on next open). A missing database
/// is a no-op rather than creating an empty store just to
/// checkpoint it.
pub fn checkpoint_wal(state_dir: &Path) -> CaduceusResult<()> {
    checkpoint_wal_with_busy_timeout_ms(state_dir, DEFAULT_BUSY_TIMEOUT_MS)
}

#[cfg(feature = "test-seams")]
#[doc(hidden)]
pub fn checkpoint_wal_with_busy_timeout_for_tests(
    state_dir: &Path,
    busy_timeout_ms: u32,
) -> CaduceusResult<()> {
    checkpoint_wal_with_busy_timeout_ms(state_dir, busy_timeout_ms)
}

fn checkpoint_wal_with_busy_timeout_ms(
    state_dir: &Path,
    busy_timeout_ms: u32,
) -> CaduceusResult<()> {
    let db_path = state_dir.join(DB_FILENAME);
    if !db_path.exists() {
        return Ok(());
    }
    let conn = open_in_with_busy_timeout_ms(state_dir, busy_timeout_ms)?;
    let (busy, _log_frames, _checkpointed_frames): (i64, i64, i64) = conn
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .map_err(|e| CaduceusError::StateCorrupt {
            path: db_path.clone(),
            message: format!("wal_checkpoint failed: {e}"),
        })?;
    let _ = busy;
    Ok(())
}

/// Operator-facing name for a `PRAGMA auto_vacuum` value.
pub fn auto_vacuum_mode_name(mode: i64) -> &'static str {
    match mode {
        1 => "full",
        2 => "incremental",
        _ => "none",
    }
}

/// Size and integrity snapshot of the SQLite store in a state
/// directory, as reported by `caduceus doctor` and consumed by
/// the vacuum paths to prove their effect. A missing database
/// reports `present: false` with zeroed sizes rather than
/// creating an empty store as a side effect.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct SqliteStoreReport {
    /// Whether `state.db` exists at all.
    pub present: bool,
    /// Main database file size in bytes.
    pub db_bytes: u64,
    /// WAL sidecar size in bytes (0 when absent).
    pub wal_bytes: u64,
    /// Pages on the freelist: freed by deletes but not yet
    /// returned to the operating system.
    pub freelist_pages: u64,
    /// Total pages in the database file.
    pub page_count: u64,
    /// `auto_vacuum` mode name: `none`, `full`, or `incremental`.
    pub auto_vacuum_mode: String,
    /// Whether `PRAGMA quick_check` returned exactly `ok`.
    pub quick_check_ok: bool,
}

/// Snapshot the store in `state_dir` without mutating rows. The
/// database is opened through the normal path, which validates
/// the schema version and applies idempotent schema additions.
pub fn store_report(state_dir: &Path) -> CaduceusResult<SqliteStoreReport> {
    let db_path = state_dir.join(DB_FILENAME);
    if !db_path.exists() {
        return Ok(SqliteStoreReport {
            auto_vacuum_mode: auto_vacuum_mode_name(0).to_string(),
            quick_check_ok: true,
            ..Default::default()
        });
    }
    let conn = open_in(state_dir)?;
    let pragma_i64 = |sql: &str| -> CaduceusResult<i64> {
        conn.query_row(sql, [], |row| row.get(0))
            .map_err(|e| CaduceusError::StateCorrupt {
                path: db_path.clone(),
                message: format!("cannot read {sql}: {e}"),
            })
    };
    let freelist_pages = pragma_i64("PRAGMA freelist_count")?;
    let page_count = pragma_i64("PRAGMA page_count")?;
    let auto_vacuum = pragma_i64("PRAGMA auto_vacuum")?;

    let quick_check_rows: Vec<String> = {
        let mut stmt =
            conn.prepare("PRAGMA quick_check")
                .map_err(|e| CaduceusError::StateCorrupt {
                    path: db_path.clone(),
                    message: format!("cannot prepare quick_check: {e}"),
                })?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| CaduceusError::StateCorrupt {
                path: db_path.clone(),
                message: format!("quick_check failed: {e}"),
            })?;
        let mut collected = Vec::new();
        for row in rows {
            collected.push(row.map_err(|e| CaduceusError::StateCorrupt {
                path: db_path.clone(),
                message: format!("quick_check failed: {e}"),
            })?);
        }
        collected
    };

    let db_bytes = std::fs::metadata(&db_path).map_or(0, |m| m.len());
    let wal_bytes =
        std::fs::metadata(state_dir.join(format!("{DB_FILENAME}-wal"))).map_or(0, |m| m.len());

    Ok(SqliteStoreReport {
        present: true,
        db_bytes,
        wal_bytes,
        freelist_pages: u64::try_from(freelist_pages).unwrap_or(0),
        page_count: u64::try_from(page_count).unwrap_or(0),
        auto_vacuum_mode: auto_vacuum_mode_name(auto_vacuum).to_string(),
        quick_check_ok: quick_check_rows.len() == 1 && quick_check_rows[0] == "ok",
    })
}

/// Return up to 1024 freed pages to the operating system and
/// refresh planner statistics (`PRAGMA optimize`). Returns the
/// number of freelist pages released. On stores whose
/// `auto_vacuum` mode is not `INCREMENTAL` the vacuum pragma is
/// a silent no-op and this returns 0; retrofitting a store is
/// an operator action (`migrate-state
/// --rebuild-incremental-vacuum`).
pub fn incremental_vacuum(state_dir: &Path) -> CaduceusResult<u64> {
    let db_path = state_dir.join(DB_FILENAME);
    if !db_path.exists() {
        return Ok(0);
    }
    let conn = open_in(state_dir)?;
    let before: i64 = conn
        .query_row("PRAGMA freelist_count", [], |row| row.get(0))
        .map_err(|e| CaduceusError::StateCorrupt {
            path: db_path.clone(),
            message: format!("cannot read freelist_count: {e}"),
        })?;
    conn.execute_batch("PRAGMA incremental_vacuum(1024); PRAGMA optimize;")
        .map_err(|e| CaduceusError::StateCorrupt {
            path: db_path.clone(),
            message: format!("incremental_vacuum failed: {e}"),
        })?;
    let after: i64 = conn
        .query_row("PRAGMA freelist_count", [], |row| row.get(0))
        .map_err(|e| CaduceusError::StateCorrupt {
            path: db_path.clone(),
            message: format!("cannot read freelist_count: {e}"),
        })?;
    Ok(u64::try_from(before.saturating_sub(after)).unwrap_or(0))
}
