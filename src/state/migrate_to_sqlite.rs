//! SQLite migration support — `caduceus migrate-state --to-sqlite`.
//!
//! This module adds the v1.0 migration path that reads the current
//! JSON queue state, metadata, and Auto Review sidecars and imports
//! them into the SQLite store in one transaction.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::path::Path;

use chrono::Utc;
use fs2::FileExt;
use rusqlite::params;

use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::state::review::{
    load_ci_rejections_json, load_history_json, load_queue_json, load_state_map_json,
    persist_ci_rejections_sqlite, persist_history_sqlite, persist_queue_sqlite,
    persist_state_map_sqlite, CiRejectionFile, ReviewHistoryFile, ReviewQueueState, ReviewStateMap,
    REVIEW_CI_REJECTIONS_FILENAME, REVIEW_HISTORY_FILENAME, REVIEW_QUEUE_FILENAME,
    REVIEW_STATE_FILENAME,
};
use crate::store;

/// Whether to acquire the daemon lock during migration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockPolicy {
    /// Acquire the daemon lock (normal operation).
    Acquire,
    /// Skip the lock (test-only, requires a lock guard from the caller).
    Skip,
}

/// How many review sidecar rows were (or would be) migrated.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ReviewMigrationCounts {
    pub queue: u64,
    pub state: u64,
    pub history: u64,
    pub ci_rejections: u64,
}

impl ReviewMigrationCounts {
    /// Total review rows across all four sidecars.
    pub fn total(&self) -> u64 {
        self.queue + self.state + self.history + self.ci_rejections
    }
}

/// Outcome of a SQLite migration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SqliteMigrationOutcome {
    /// Review rows were migrated to SQLite.
    Migrated {
        review: ReviewMigrationCounts,
        /// Review SQLite tables that already had rows and were left alone.
        skipped_review_tables: Vec<String>,
    },
    /// Dry-run: nothing was modified.
    DryRun { review: ReviewMigrationCounts },
    /// Nothing to migrate from JSON into SQLite.
    AlreadyCurrent,
}

/// Result of [`migrate_to_sqlite`].
#[derive(Debug, Clone)]
pub struct SqliteMigrationReport {
    pub outcome: SqliteMigrationOutcome,
}

struct LoadedReviewSidecars {
    queue: ReviewQueueState,
    state: ReviewStateMap,
    history: ReviewHistoryFile,
    ci_rejections: CiRejectionFile,
}

impl LoadedReviewSidecars {
    fn counts(&self) -> ReviewMigrationCounts {
        ReviewMigrationCounts {
            queue: self.queue.entries.len() as u64,
            state: self.state.states.len() as u64,
            history: self.history.rows.len() as u64,
            ci_rejections: self.ci_rejections.rejections.len() as u64,
        }
    }

    fn is_empty(&self) -> bool {
        self.counts().total() == 0
    }
}

fn load_review_sidecars(state_dir: &Path) -> CaduceusResult<LoadedReviewSidecars> {
    Ok(LoadedReviewSidecars {
        queue: load_queue_json(&state_dir.join(REVIEW_QUEUE_FILENAME))?,
        state: load_state_map_json(&state_dir.join(REVIEW_STATE_FILENAME))?,
        history: load_history_json(&state_dir.join(REVIEW_HISTORY_FILENAME))?,
        ci_rejections: load_ci_rejections_json(&state_dir.join(REVIEW_CI_REJECTIONS_FILENAME))?,
    })
}

/// Non-blocking exclusive flock on `<state_dir>/review.lock`, the
/// same lock JSON review mutations take inside `with_exclusive`.
/// Migration holds it across the sidecar snapshot so a concurrent
/// JSON writer cannot change a sidecar mid-read.
struct ReviewLock {
    file: File,
}

impl ReviewLock {
    fn try_acquire(state_dir: &Path) -> CaduceusResult<Option<Self>> {
        if !state_dir.exists() {
            std::fs::create_dir_all(state_dir)?;
        }
        let lock_path = state_dir.join(crate::state::review::REVIEW_LOCK_FILENAME);
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;
        match file.try_lock_exclusive() {
            Ok(()) => Ok(Some(Self { file })),
            Err(err)
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || err.kind() == std::io::ErrorKind::AlreadyExists =>
            {
                Ok(None)
            }
            Err(err) => Err(err.into()),
        }
    }
}

impl Drop for ReviewLock {
    fn drop(&mut self) {
        if let Err(err) = self.file.unlock() {
            tracing::debug!(error = %err, "review lock unlock failed; OS will reap");
        }
    }
}

// Non-blocking exclusive flock on `<state_dir>/state_meta.json.lock`,
// the same lock `MetaStore::update` (JSON backend) holds across
// its reload-through-rename cycle. Migration holds it across the
// metadata snapshot so a concurrent JSON meta writer cannot
// change the file mid-read.
struct MetaLock {
    file: File,
}

impl MetaLock {
    fn try_acquire(state_dir: &Path) -> CaduceusResult<Option<Self>> {
        if !state_dir.exists() {
            std::fs::create_dir_all(state_dir)?;
        }
        let lock_path = state_dir.join(format!("{}.lock", crate::state::meta::META_FILENAME));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)?;
        match file.try_lock_exclusive() {
            Ok(()) => Ok(Some(Self { file })),
            Err(err)
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || err.kind() == std::io::ErrorKind::AlreadyExists =>
            {
                Ok(None)
            }
            Err(err) => Err(err.into()),
        }
    }
}

impl Drop for MetaLock {
    fn drop(&mut self) {
        if let Err(err) = self.file.unlock() {
            tracing::debug!(error = %err, "meta lock unlock failed; OS will reap");
        }
    }
}

// Validate a decoded `state_meta.json` object before import:
// merged onto the empty envelope (partial legacy files stay
// importable), unknown keys and wrong value types reject via
// `StateMeta`'s `deny_unknown_fields`, and the envelope version
// must match the shipped constants. Returns the merged envelope
// — the caller persists it whole, because `load_sqlite`
// deserializes without defaults and a partial row set would
// brick the SQLite open. Runs before any SQLite write, so a
// rejected file never flips the backend.
fn validate_state_meta_object(
    obj: &serde_json::Map<String, serde_json::Value>,
    meta_path: &Path,
) -> CaduceusResult<crate::state::meta::StateMeta> {
    let corrupt = |message: String| CaduceusError::StateCorrupt {
        path: meta_path.to_path_buf(),
        message,
    };
    let mut merged = serde_json::to_value(crate::state::meta::StateMeta::empty())
        .map_err(|e| corrupt(format!("cannot build empty state metadata: {e}")))?;
    let merged_obj = merged
        .as_object_mut()
        .ok_or_else(|| corrupt("empty state metadata is not an object".to_string()))?;
    for (key, value) in obj {
        merged_obj.insert(key.clone(), value.clone());
    }
    let meta: crate::state::meta::StateMeta = serde_json::from_value(merged).map_err(|e| {
        corrupt(format!(
            "state metadata does not match the v{} envelope: {e}",
            crate::state::meta::META_VERSION
        ))
    })?;
    if meta.version != crate::state::meta::META_VERSION {
        return Err(corrupt(format!(
            "unsupported metadata version: got {}, expected {}",
            meta.version,
            crate::state::meta::META_VERSION
        )));
    }
    Ok(meta)
}

// Full-envelope `state_meta` rows for the validated merge,
// encoded exactly as `save_sqlite` writes them.
fn state_meta_rows(meta: &crate::state::meta::StateMeta) -> Vec<(String, String)> {
    let value = serde_json::to_value(meta).unwrap_or(serde_json::Value::Null);
    value
        .as_object()
        .map(|obj| {
            obj.iter()
                .map(|(k, v)| (k.clone(), serde_json::to_string(v).unwrap_or_default()))
                .collect()
        })
        .unwrap_or_default()
}

fn table_row_count(
    conn: &rusqlite::Connection,
    state_dir: &Path,
    table: &str,
) -> CaduceusResult<i64> {
    conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
        row.get(0)
    })
    .map_err(|e| CaduceusError::StateCorrupt {
        path: state_dir.join(store::DB_FILENAME),
        message: format!("cannot count rows in {table}: {e}"),
    })
}

/// Migrate the JSON state in `state_dir` to the SQLite store.
///
/// 1. Acquires the scheduler, daemon, review, JSON-meta, and loop
///    locks (unless `lock_policy` is `Skip`; dry-run acquires too).
/// 2. Reads and validates the current JSON metadata and review sidecars.
/// 3. Opens the SQLite store (creates schema if needed).
/// 4. Imports queue entries, metadata, and review tables in one transaction.
///    Tables that already contain rows are skipped (JSON state
///    remains on disk after a switch and must not overwrite newer SQLite).
///
/// On success, the SQLite store is the active backend and the
/// JSON files are left untouched (they serve as a validated backup).
pub fn migrate_to_sqlite(
    state_dir: &Path,
    dry_run: bool,
    lock_policy: LockPolicy,
    cfg_path: Option<&Path>,
) -> CaduceusResult<SqliteMigrationReport> {
    // Quiesce every writer before snapshotting JSON state: the
    // scheduler leadership lock, the daemon lock, and the review
    // lock that serialises JSON sidecar mutations. Bind the
    // guards to function scope so they drop only after the
    // migration report is built and all I/O has completed.
    let _leader;
    let _lock;
    let _review_lock;
    let _meta_lock;
    let _loop_lock;
    if lock_policy == LockPolicy::Acquire {
        _leader = Some(
            crate::scheduler::LeaderToken::try_acquire(state_dir)?.ok_or_else(|| {
                CaduceusError::Queue {
                    context: "migrate-to-sqlite",
                    stderr: "a tick holds scheduler.lock; refusing to migrate".to_string(),
                }
            })?,
        );
        _lock = Some(
            crate::state::DaemonLock::try_acquire(state_dir)?.ok_or_else(|| {
                CaduceusError::Queue {
                    context: "migrate-to-sqlite",
                    stderr: "another tick holds daemon.lock; refusing to migrate".to_string(),
                }
            })?,
        );
        _review_lock =
            Some(
                ReviewLock::try_acquire(state_dir)?.ok_or_else(|| CaduceusError::Queue {
                    context: "migrate-to-sqlite",
                    stderr: "another process holds review.lock; refusing to migrate".to_string(),
                })?,
            );
        _meta_lock =
            Some(
                MetaLock::try_acquire(state_dir)?.ok_or_else(|| CaduceusError::Queue {
                    context: "migrate-to-sqlite",
                    stderr: "another process holds state_meta.json.lock; refusing to migrate"
                        .to_string(),
                })?,
            );
        _loop_lock = Some(
            crate::state::LoopLock::try_acquire(state_dir)?.ok_or_else(|| {
                CaduceusError::Queue {
                    context: "migrate-to-sqlite",
                    stderr: "a long-lived loop holds loop.lock; refusing to migrate".to_string(),
                }
            })?,
        );
    } else {
        _leader = None;
        _lock = None;
        _review_lock = None;
        _meta_lock = None;
        _loop_lock = None;
    }

    // Issue-queue JSON import is gone with the issue queue
    // store: legacy `state.json` queue entries are dropped.

    // Read JSON metadata.
    let meta_path = state_dir.join("state_meta.json");
    let json_meta: Vec<(String, String)> = if meta_path.exists() {
        let body = std::fs::read(&meta_path).map_err(|e| CaduceusError::StateCorrupt {
            path: meta_path.clone(),
            message: format!("cannot read state metadata: {e}"),
        })?;
        let parsed: serde_json::Value =
            serde_json::from_slice(&body).map_err(|e| CaduceusError::StateCorrupt {
                path: meta_path.clone(),
                message: format!("cannot parse state metadata JSON: {e}"),
            })?;
        let obj = parsed
            .as_object()
            .ok_or_else(|| CaduceusError::StateCorrupt {
                path: meta_path.clone(),
                message: "state metadata must be a JSON object".to_string(),
            })?;
        let meta = validate_state_meta_object(obj, &meta_path)?;
        // An empty object carries no metadata to import; a
        // partial file imports as the full merged envelope.
        if obj.is_empty() {
            Vec::new()
        } else {
            state_meta_rows(&meta)
        }
    } else {
        Vec::new()
    };

    let review = load_review_sidecars(state_dir)?;
    let review_counts = review.counts();

    if json_meta.is_empty() && review.is_empty() {
        return Ok(SqliteMigrationReport {
            outcome: SqliteMigrationOutcome::AlreadyCurrent,
        });
    }

    if dry_run {
        return Ok(SqliteMigrationReport {
            outcome: SqliteMigrationOutcome::DryRun {
                review: review_counts,
            },
        });
    }

    // Open the SQLite store.
    let conn = store::open_in(state_dir)?;

    // Import in a single transaction.
    let tx = conn
        .unchecked_transaction()
        .map_err(|e| CaduceusError::StateCorrupt {
            path: state_dir.join(store::DB_FILENAME),
            message: format!("cannot start migration transaction: {e}"),
        })?;

    // Import the envelope only into an empty meta table (the
    // installation UUID row alone does not count): on a re-run the
    // JSON file is frozen migration-day state and must not roll
    // live SQLite meta back.
    let meta_rows: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM state_meta WHERE key != 'installation_uuid'",
            [],
            |row| row.get(0),
        )
        .map_err(|e| CaduceusError::StateCorrupt {
            path: state_dir.join(store::DB_FILENAME),
            message: format!("cannot count state_meta rows: {e}"),
        })?;
    if meta_rows == 0 {
        for (k, v) in &json_meta {
            tx.execute(
                "INSERT OR REPLACE INTO state_meta (key, value) VALUES (?1, ?2)",
                params![k, v],
            )
            .map_err(|e| CaduceusError::StateCorrupt {
                path: state_dir.join(store::DB_FILENAME),
                message: format!("cannot insert meta key {k}: {e}"),
            })?;
        }
    }

    // Review sidecars: import only into empty tables so a later
    // --to-sqlite cannot DELETE-then-INSERT over newer SQLite rows
    // using leftover JSON backups.
    let mut migrated_review = ReviewMigrationCounts::default();
    let mut skipped_review_tables = Vec::new();

    let queue_rows = table_row_count(&tx, state_dir, "review_queue_entries")?;
    if review_counts.queue > 0 {
        if queue_rows == 0 {
            persist_queue_sqlite(&tx, &review.queue)?;
            migrated_review.queue = review_counts.queue;
        } else {
            skipped_review_tables.push("review_queue_entries".to_string());
        }
    }

    let state_rows = table_row_count(&tx, state_dir, "review_state")?;
    if review_counts.state > 0 {
        if state_rows == 0 {
            persist_state_map_sqlite(&tx, &review.state)?;
            migrated_review.state = review_counts.state;
        } else {
            skipped_review_tables.push("review_state".to_string());
        }
    }

    let history_rows = table_row_count(&tx, state_dir, "review_history")?;
    if review_counts.history > 0 {
        if history_rows == 0 {
            persist_history_sqlite(&tx, &review.history)?;
            migrated_review.history = review_counts.history;
        } else {
            skipped_review_tables.push("review_history".to_string());
        }
    }

    let ci_rows = table_row_count(&tx, state_dir, "review_ci_rejections")?;
    if review_counts.ci_rejections > 0 {
        if ci_rows == 0 {
            persist_ci_rejections_sqlite(&tx, &review.ci_rejections)?;
            migrated_review.ci_rejections = review_counts.ci_rejections;
        } else {
            skipped_review_tables.push("review_ci_rejections".to_string());
        }
    }

    tx.commit().map_err(|e| CaduceusError::StateCorrupt {
        path: state_dir.join(store::DB_FILENAME),
        message: format!("cannot commit migration transaction: {e}"),
    })?;

    if let Some(path) = cfg_path {
        write_state_backend_config(path, "sqlite", false)?;
    }

    Ok(SqliteMigrationReport {
        outcome: SqliteMigrationOutcome::Migrated {
            review: migrated_review,
            skipped_review_tables,
        },
    })
}

/// Update `state_backend` in the operator's config file. The file may
/// be a standalone Caduceus YAML document or a wrapped file with
/// a top-level `caduceus:` section. The change writes through a temp
/// file and atomic rename in the same directory.
pub(crate) fn write_state_backend_config(
    cfg_path: &Path,
    backend: &str,
    dry_run: bool,
) -> CaduceusResult<()> {
    if dry_run {
        println!(
            "caduceus migrate-state: dry-run; would set state_backend: {} in {}",
            backend,
            cfg_path.display()
        );
        return Ok(());
    }

    let text = std::fs::read_to_string(cfg_path).map_err(|e| {
        CaduceusError::Config(format!("failed to read config {}: {e}", cfg_path.display()))
    })?;
    let mut outer: serde_yaml::Value = serde_yaml::from_str(&text).map_err(|e| {
        CaduceusError::Config(format!(
            "failed to parse config {}: {e}",
            cfg_path.display()
        ))
    })?;
    let is_wrapped_shape = outer
        .as_mapping()
        .map(|m| m.contains_key("caduceus"))
        .unwrap_or(false);

    fn set_state_backend(mapping: &mut serde_yaml::Mapping, backend: &str) {
        mapping.insert(
            serde_yaml::Value::String("state_backend".to_string()),
            serde_yaml::Value::String(backend.to_string()),
        );
    }

    if is_wrapped_shape {
        if let Some(serde_yaml::Value::Mapping(caduceus)) = outer.get_mut("caduceus") {
            set_state_backend(caduceus, backend);
        }
    } else if let Some(mapping) = outer.as_mapping_mut() {
        if mapping.contains_key("caduceus") {
            return Err(CaduceusError::Config(format!(
                "config {} looks wrapped but caduceus section is malformed",
                cfg_path.display()
            )));
        }
        set_state_backend(mapping, backend);
    } else {
        return Err(CaduceusError::Config(format!(
            "config {} is not a YAML mapping",
            cfg_path.display()
        )));
    }

    let new_text = serde_yaml::to_string(&outer).map_err(|e| {
        CaduceusError::Config(format!(
            "failed to serialize config {}: {e}",
            cfg_path.display()
        ))
    })?;
    crate::infra::install::atomic_write_0600(cfg_path, new_text.as_bytes()).map_err(|e| {
        CaduceusError::Config(format!(
            "failed to write config {}: {e}",
            cfg_path.display()
        ))
    })?;
    Ok(())
}

/// Outcome of [`rebuild_incremental_vacuum`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VacuumRebuildOutcome {
    /// The store was rebuilt with `auto_vacuum=INCREMENTAL` via
    /// `VACUUM INTO` and atomically swapped in; the prior file is
    /// preserved under `state.db.backup-*` (never pruned by the
    /// retention sweeps) for operator rollback.
    Rebuilt {
        /// Total user-table rows verified identical before/after.
        rows_verified: u64,
        /// `state.db` size before the rebuild.
        bytes_before: u64,
        /// `state.db` size after the rebuild.
        bytes_after: u64,
        /// Where the prior database file was preserved.
        backup_path: std::path::PathBuf,
    },
    /// The store already uses `auto_vacuum=INCREMENTAL`.
    AlreadyIncremental {
        /// Current `state.db` size.
        bytes: u64,
    },
    /// Dry-run: nothing was modified.
    DryRun {
        /// Current `auto_vacuum` mode name.
        auto_vacuum_mode: String,
    },
}

/// Result of [`rebuild_incremental_vacuum`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VacuumRebuildReport {
    pub outcome: VacuumRebuildOutcome,
}

/// Result of [`full_vacuum`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FullVacuumReport {
    pub dry_run: bool,
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub freelist_pages_before: u64,
    pub freelist_pages_after: u64,
}

// Locks held for the duration of a vacuum operation. A tick
// holds the scheduler leadership lock (`scheduler.lock`, via
// `LeaderToken`) for its whole run and takes `daemon.lock`
// only briefly inside individual steps; a long-lived loop
// process additionally holds `loop.lock` between iterations,
// when the tick-scoped leadership lock is dropped but its
// workers and cached lease-store connection still have the
// store open. The rebuild — which renames `state.db` — must
// exclude all three to never swap the file under a live
// store user. All are try-acquired: contention refuses the
// operation instead of blocking.
struct VacuumLocks {
    _leader: crate::scheduler::LeaderToken,
    _daemon: crate::state::DaemonLock,
    _loop: crate::state::LoopLock,
}

fn vacuum_lock(state_dir: &Path, action: &'static str) -> CaduceusResult<VacuumLocks> {
    let leader = crate::scheduler::LeaderToken::try_acquire(state_dir)?.ok_or_else(|| {
        CaduceusError::Queue {
            context: action,
            stderr: "a tick holds scheduler.lock; refusing to vacuum the SQLite store".to_string(),
        }
    })?;
    let daemon =
        crate::state::DaemonLock::try_acquire(state_dir)?.ok_or_else(|| CaduceusError::Queue {
            context: action,
            stderr: "another tick holds daemon.lock; refusing to vacuum the SQLite store"
                .to_string(),
        })?;
    let loop_lock =
        crate::state::LoopLock::try_acquire(state_dir)?.ok_or_else(|| CaduceusError::Queue {
            context: action,
            stderr: "a long-lived loop holds loop.lock; refusing to vacuum the SQLite store"
                .to_string(),
        })?;
    Ok(VacuumLocks {
        _leader: leader,
        _daemon: daemon,
        _loop: loop_lock,
    })
}

fn require_store(state_dir: &Path, action: &str) -> CaduceusResult<std::path::PathBuf> {
    let db_path = state_dir.join(store::DB_FILENAME);
    if !db_path.exists() {
        return Err(CaduceusError::StateCorrupt {
            path: db_path,
            message: format!(
                "no SQLite store to {action}; run `caduceus migrate-state --to-sqlite` first"
            ),
        });
    }
    Ok(db_path)
}

fn user_table_counts(
    conn: &rusqlite::Connection,
    state_dir: &Path,
) -> CaduceusResult<BTreeMap<String, i64>> {
    let mut stmt = conn
        .prepare(
            "SELECT name FROM sqlite_master WHERE type='table' \
             AND name NOT LIKE 'sqlite_%' ORDER BY name",
        )
        .map_err(|e| CaduceusError::StateCorrupt {
            path: state_dir.join(store::DB_FILENAME),
            message: format!("cannot list tables: {e}"),
        })?;
    let names: Vec<String> = stmt
        .query_map([], |row| row.get(0))
        .map_err(|e| CaduceusError::StateCorrupt {
            path: state_dir.join(store::DB_FILENAME),
            message: format!("cannot list tables: {e}"),
        })?
        .collect::<Result<_, _>>()
        .map_err(|e| CaduceusError::StateCorrupt {
            path: state_dir.join(store::DB_FILENAME),
            message: format!("cannot list tables: {e}"),
        })?;
    drop(stmt);
    let mut counts = BTreeMap::new();
    for name in names {
        counts.insert(name.clone(), table_row_count(conn, state_dir, &name)?);
    }
    Ok(counts)
}

fn verify_rebuilt_store(
    rebuilt_path: &Path,
    expected: &BTreeMap<String, i64>,
    state_dir: &Path,
) -> CaduceusResult<()> {
    let corrupt = |message: String| CaduceusError::StateCorrupt {
        path: rebuilt_path.to_path_buf(),
        message,
    };
    let conn = rusqlite::Connection::open(rebuilt_path)
        .map_err(|e| corrupt(format!("cannot open rebuilt store for verification: {e}")))?;
    let mode: i64 = conn
        .query_row("PRAGMA auto_vacuum", [], |row| row.get(0))
        .map_err(|e| corrupt(format!("cannot read rebuilt auto_vacuum: {e}")))?;
    if mode != 2 {
        return Err(corrupt(format!(
            "rebuilt store reports auto_vacuum={mode}, expected 2 (INCREMENTAL)"
        )));
    }
    let mut stmt = conn
        .prepare("PRAGMA quick_check")
        .map_err(|e| corrupt(format!("cannot prepare quick_check: {e}")))?;
    let checks: Vec<String> = stmt
        .query_map([], |row| row.get(0))
        .map_err(|e| corrupt(format!("quick_check failed: {e}")))?
        .collect::<Result<_, _>>()
        .map_err(|e| corrupt(format!("quick_check failed: {e}")))?;
    drop(stmt);
    if checks.len() != 1 || checks[0] != "ok" {
        return Err(corrupt(format!(
            "rebuilt store failed quick_check: {checks:?}"
        )));
    }
    let actual = user_table_counts(&conn, state_dir)?;
    if actual != *expected {
        return Err(corrupt(format!(
            "rebuilt store row counts differ from source: expected {expected:?}, got {actual:?}"
        )));
    }
    Ok(())
}

// Fold the WAL fully into the main file, refusing when a reader
// blocks truncation. The rebuild hard-links only `state.db` and
// unlinks `-wal`, so any frame still in the WAL at that point
// would be lost — including from the preserved backup if a
// later verification failure restores it.
fn checkpoint_truncate_complete(state_dir: &Path, busy_timeout_ms: u32) -> CaduceusResult<()> {
    let db_path = state_dir.join(store::DB_FILENAME);
    let conn = store::open_in_with_busy_timeout_ms(state_dir, busy_timeout_ms)?;
    let (busy, log_frames, checkpointed_frames): (i64, i64, i64) = conn
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .map_err(|e| CaduceusError::StateCorrupt {
            path: db_path.clone(),
            message: format!("wal_checkpoint(TRUNCATE) failed: {e}"),
        })?;
    if busy != 0 || checkpointed_frames < log_frames {
        return Err(CaduceusError::StateCorrupt {
            path: db_path,
            message: format!(
                "WAL checkpoint incomplete (busy={busy}, checkpointed {checkpointed_frames}/{log_frames} frames); \
                 a reader blocks truncation — refusing vacuum operation"
            ),
        });
    }
    Ok(())
}

/// Retrofit `auto_vacuum=INCREMENTAL` onto an existing store by
/// rebuilding it with `VACUUM INTO` (the pragma set on the source
/// connection before the copy becomes the destination file
/// format) and swapping the rebuilt file in.
///
/// Neither the scheduler leadership lock, the loop lock, nor
/// the daemon lock may be held by another process — any of them
/// refuses the rebuild, so the file swap never runs against a
/// live tick or loop process (a tick holds the leadership lock
/// for its whole run, `daemon.lock` only briefly per step, and
/// a loop holds `loop.lock` shared between iterations; see
/// [`vacuum_lock`]).
/// The prior inode is hard-linked to
/// `state.db.backup-<ts>.<pid>.pre-vacuum` (the operator-backup class
/// the retention sweeps never prune) and the rebuilt file is
/// renamed over the live path, so the live path is never
/// missing and no opener can create a fresh empty database in
/// a rename gap. Any failed install — including the
/// post-install row-count verification, which compares against
/// the preserved backup rather than the pre-swap snapshot —
/// renames the backup back over the live path. Row counts for
/// every user table plus a `quick_check` are verified on the
/// rebuilt file before the swap and again after it.
pub fn rebuild_incremental_vacuum(
    state_dir: &Path,
    dry_run: bool,
) -> CaduceusResult<VacuumRebuildReport> {
    rebuild_incremental_vacuum_inner(state_dir, dry_run, store::DEFAULT_BUSY_TIMEOUT_MS)
}

#[cfg(feature = "test-seams")]
#[doc(hidden)]
pub fn rebuild_incremental_vacuum_with_busy_timeout_for_tests(
    state_dir: &Path,
    dry_run: bool,
    busy_timeout_ms: u32,
) -> CaduceusResult<VacuumRebuildReport> {
    rebuild_incremental_vacuum_inner(state_dir, dry_run, busy_timeout_ms)
}

fn rebuild_incremental_vacuum_inner(
    state_dir: &Path,
    dry_run: bool,
    busy_timeout_ms: u32,
) -> CaduceusResult<VacuumRebuildReport> {
    let db_path = require_store(state_dir, "rebuild")?;

    // Dry-run takes the same locks as the real swap: its report
    // must not come from a store a live tick/loop is mid-write on.
    let _lock = vacuum_lock(state_dir, "vacuum-rebuild")?;

    if dry_run {
        let report = store::store_report(state_dir)?;
        return Ok(VacuumRebuildReport {
            outcome: VacuumRebuildOutcome::DryRun {
                auto_vacuum_mode: report.auto_vacuum_mode,
            },
        });
    }

    let before = store::store_report(state_dir)?;
    if before.auto_vacuum_mode == "incremental" {
        return Ok(VacuumRebuildReport {
            outcome: VacuumRebuildOutcome::AlreadyIncremental {
                bytes: before.db_bytes,
            },
        });
    }

    let tmp_path = state_dir.join(format!(
        "{}-vacuum-{}",
        store::DB_FILENAME,
        std::process::id()
    ));
    let _ = std::fs::remove_file(&tmp_path);

    let conn = store::open_in(state_dir)?;
    let counts_before = user_table_counts(&conn, state_dir)?;
    let rebuild = conn
        .execute_batch("PRAGMA auto_vacuum=INCREMENTAL;")
        .and_then(|()| {
            conn.execute(
                &format!(
                    "VACUUM INTO '{}'",
                    tmp_path.display().to_string().replace('\'', "''")
                ),
                [],
            )
            .map(|_| ())
        });
    if let Err(e) = rebuild {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(CaduceusError::StateCorrupt {
            path: db_path.clone(),
            message: format!("VACUUM INTO rebuild failed: {e}"),
        });
    }
    if let Err(e) = verify_rebuilt_store(&tmp_path, &counts_before, state_dir) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }

    // Release the source connection, then fold the WAL fully
    // into the main file before the hard-link/swap below.
    drop(conn);
    if let Err(e) = checkpoint_truncate_complete(state_dir, busy_timeout_ms) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }

    let backup_path = state_dir.join(format!(
        "state.db.backup-{}.{}.pre-vacuum",
        Utc::now().timestamp(),
        std::process::id()
    ));
    // Preserve the prior inode at the backup name (hard-link,
    // copy only if the filesystem refuses) instead of renaming
    // it away: the rename below then atomically replaces the
    // live path, which is never missing in between.
    if std::fs::hard_link(&db_path, &backup_path).is_err()
        && std::fs::copy(&db_path, &backup_path).is_err()
    {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(CaduceusError::StateCorrupt {
            path: db_path.clone(),
            message: "cannot preserve prior store before vacuum swap".to_string(),
        });
    }
    for suffix in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(state_dir.join(format!("{}{suffix}", store::DB_FILENAME)));
    }
    if let Err(e) = std::fs::rename(&tmp_path, &db_path) {
        // Rename is atomic: on failure the live path still names
        // the prior inode, so only the redundant backup goes.
        let _ = std::fs::remove_file(&backup_path);
        return Err(CaduceusError::StateCorrupt {
            path: db_path.clone(),
            message: format!("cannot install rebuilt store: {e}; prior database still in place"),
        });
    }
    #[cfg(unix)]
    if let Ok(dir) = std::fs::File::open(state_dir) {
        let _ = dir.sync_all();
    }

    // Post-install verification. Unlike the pre-swap check this
    // runs against the live path, so any failure must restore
    // the preserved prior database rather than leaving the
    // unverified rebuilt file installed.
    let post_install: CaduceusResult<()> = (|| {
        let conn = store::open_in(state_dir)?;
        let counts_after = user_table_counts(&conn, state_dir)?;
        // Compare against the preserved backup inode, not the
        // pre-swap snapshot: a write that landed on the old inode
        // during the window is present in the backup and so is
        // detected instead of silently lost.
        let backup_conn =
            rusqlite::Connection::open(&backup_path).map_err(|e| CaduceusError::StateCorrupt {
                path: backup_path.clone(),
                message: format!("cannot open preserved backup for verification: {e}"),
            })?;
        let counts_backup = user_table_counts(&backup_conn, state_dir)?;
        if counts_after != counts_backup {
            return Err(CaduceusError::StateCorrupt {
                path: db_path.clone(),
                message: "installed store row counts differ from preserved backup".to_string(),
            });
        }
        drop(backup_conn);
        Ok(())
    })();
    if let Err(cause) = post_install {
        for suffix in ["-wal", "-shm"] {
            let _ = std::fs::remove_file(state_dir.join(format!("{}{suffix}", store::DB_FILENAME)));
        }
        let restored = std::fs::rename(&backup_path, &db_path).is_ok();
        return Err(CaduceusError::StateCorrupt {
            path: db_path.clone(),
            message: format!(
                "post-install verification failed ({cause}); rebuilt store {}",
                if restored {
                    "rolled back: prior database restored in place".to_string()
                } else {
                    format!(
                        "left installed; prior database preserved at {}",
                        backup_path.display()
                    )
                }
            ),
        });
    }

    let after = store::store_report(state_dir)?;
    Ok(VacuumRebuildReport {
        outcome: VacuumRebuildOutcome::Rebuilt {
            rows_verified: counts_before.values().sum::<i64>().max(0) as u64,
            bytes_before: before.db_bytes,
            bytes_after: after.db_bytes,
            backup_path,
        },
    })
}

/// Run a full in-place `VACUUM` (plus `PRAGMA optimize`) on the
/// store, reclaiming the entire freelist immediately on any
/// `auto_vacuum` mode. Operator-opt-in: requires all three vacuum
/// locks free (see [`vacuum_lock`]), like
/// [`rebuild_incremental_vacuum`].
pub fn full_vacuum(state_dir: &Path, dry_run: bool) -> CaduceusResult<FullVacuumReport> {
    full_vacuum_inner(state_dir, dry_run, store::DEFAULT_BUSY_TIMEOUT_MS)
}

#[cfg(feature = "test-seams")]
#[doc(hidden)]
pub fn full_vacuum_with_busy_timeout_for_tests(
    state_dir: &Path,
    dry_run: bool,
    busy_timeout_ms: u32,
) -> CaduceusResult<FullVacuumReport> {
    full_vacuum_inner(state_dir, dry_run, busy_timeout_ms)
}

fn full_vacuum_inner(
    state_dir: &Path,
    dry_run: bool,
    busy_timeout_ms: u32,
) -> CaduceusResult<FullVacuumReport> {
    let db_path = require_store(state_dir, "vacuum")?;
    // Dry-run takes the same locks as the real vacuum (see rebuild).
    let _lock = vacuum_lock(state_dir, "full-vacuum")?;
    let before = store::store_report(state_dir)?;
    if dry_run {
        return Ok(FullVacuumReport {
            dry_run: true,
            bytes_before: before.db_bytes,
            bytes_after: before.db_bytes,
            freelist_pages_before: before.freelist_pages,
            freelist_pages_after: before.freelist_pages,
        });
    }

    checkpoint_truncate_complete(state_dir, busy_timeout_ms)?;
    let conn = store::open_in(state_dir)?;
    conn.execute_batch("VACUUM; PRAGMA optimize;")
        .map_err(|e| CaduceusError::StateCorrupt {
            path: db_path.clone(),
            message: format!("full VACUUM failed: {e}"),
        })?;
    drop(conn);

    let after = store::store_report(state_dir)?;
    Ok(FullVacuumReport {
        dry_run: false,
        bytes_before: before.db_bytes,
        bytes_after: after.db_bytes,
        freelist_pages_before: before.freelist_pages,
        freelist_pages_after: after.freelist_pages,
    })
}
