//! Unit tests for the SQLite state store.

use std::fs;
use std::path::PathBuf;

use caduceus::store::{
    checkpoint_wal, incremental_vacuum, open, open_in, store_report, DB_FILENAME, SCHEMA_VERSION,
};
use rusqlite::{params, Connection};

fn db_path() -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("sqlite-test-{}-{}", std::process::id(), n));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir.join("test.db")
}

#[test]
fn open_creates_fresh_database_with_current_version() {
    let path = db_path();
    let conn = open(&path).expect("open fresh db");
    conn.close().expect("close");

    // Re-open and check version.
    let conn = open(&path).expect("re-open");
    let version: i64 = conn
        .query_row("SELECT MAX(version) FROM schema_version", [], |row| {
            row.get(0)
        })
        .expect("read version");
    assert_eq!(SCHEMA_VERSION, 1, "clean-slate schema is v1");
    assert_eq!(version, SCHEMA_VERSION, "schema version must match");
    conn.close().expect("close");
    let _ = fs::remove_file(&path);
}

#[test]
fn open_rejects_future_schema() {
    let path = db_path();
    let conn = open(&path).expect("open fresh db");
    // Manually bump the version.
    let now = chrono::Utc::now().to_rfc3339();
    conn.execute(
        "INSERT INTO schema_version (version, migrated_at) VALUES (?1, ?2)",
        params![SCHEMA_VERSION + 1, now],
    )
    .expect("insert future version");
    drop(conn);

    let result = open(&path);
    assert!(result.is_err(), "must reject future schema version");
    let _ = fs::remove_file(&path);
}

#[test]
fn open_rejects_legacy_v6_without_mutation() {
    let path = db_path();
    let conn = Connection::open(&path).expect("open raw");
    conn.execute_batch(
        "CREATE TABLE schema_version (version INTEGER NOT NULL, migrated_at TEXT NOT NULL);
         INSERT INTO schema_version VALUES (6, '2026-01-01T00:00:00Z');",
    )
    .expect("create v6 fixture");
    drop(conn);

    let err = open(&path).expect_err("legacy v6 must be rejected");
    match err {
        caduceus::error::CaduceusError::StoreVersionUnsupported {
            found,
            supported,
            guidance,
            ..
        } => {
            assert_eq!(found, 6);
            assert_eq!(supported, SCHEMA_VERSION);
            assert!(
                guidance.contains("fresh state directory"),
                "guidance: {guidance}"
            );
        }
        other => panic!("expected StoreVersionUnsupported; got: {other:?}"),
    }

    let conn = Connection::open(&path).expect("reopen raw");
    let version: i64 = conn
        .query_row("SELECT MAX(version) FROM schema_version", [], |row| {
            row.get(0)
        })
        .expect("read unchanged version");
    assert_eq!(version, 6, "rejection must not mutate the store");
    let _ = fs::remove_file(&path);
}

#[test]
fn schema_tables_are_created() {
    let path = db_path();
    let conn = open(&path).expect("open fresh db");

    let tables: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
        .expect("prepare")
        .query_map([], |row| row.get(0))
        .expect("query")
        .filter_map(|r| r.ok())
        .collect();

    // The issue tables never existed at v1, and the dead
    // `checkpoints` table is not created.
    assert!(!tables.contains(&"queue_entries".to_string()));
    assert!(tables.contains(&"state_meta".to_string()));
    assert!(!tables.contains(&"claims".to_string()));
    assert!(!tables.contains(&"checkpoints".to_string()));
    assert!(tables.contains(&"circuit_state".to_string()));
    assert!(tables.contains(&"leases".to_string()));
    assert!(tables.contains(&"oci_runs".to_string()));
    assert!(tables.contains(&"schema_version".to_string()));

    conn.close().expect("close");
    let _ = fs::remove_file(&path);
}

#[test]
fn transactional_rollback_preserves_prior_state() {
    let path = db_path();
    let conn = open(&path).expect("open fresh db");

    // Write a meta entry.
    conn.execute(
        "INSERT INTO state_meta (key, value) VALUES (?1, ?2)",
        params!["owner/repo#1", "queued"],
    )
    .expect("insert");

    // Start a transaction, insert, then roll back.
    let tx = conn.unchecked_transaction().expect("tx");
    tx.execute(
        "INSERT INTO state_meta (key, value) VALUES (?1, ?2)",
        params!["owner/repo#2", "queued"],
    )
    .expect("insert in tx");
    tx.rollback().expect("rollback");

    // Only the first entry should survive.
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM state_meta", [], |row| row.get(0))
        .expect("count");
    assert_eq!(count, 1, "only one entry after rollback");

    conn.close().expect("close");
    let _ = fs::remove_file(&path);
}

#[test]
fn wal_mode_is_enabled() {
    let path = db_path();
    let conn = open(&path).expect("open fresh db");

    let journal: String = conn
        .pragma_query_value(None, "journal_mode", |row| row.get(0))
        .expect("read journal mode");
    assert_eq!(journal.to_lowercase(), "wal", "WAL mode must be enabled");

    conn.close().expect("close");
    let _ = fs::remove_file(&path);
}

#[test]
fn open_in_creates_db_in_state_dir() {
    let dir = std::env::temp_dir().join(format!("sqlite-state-dir-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let conn = open_in(&dir).expect("open in state dir");
    conn.close().expect("close");

    let db_path = dir.join(DB_FILENAME);
    assert!(db_path.is_file(), "database file must exist in state dir");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn reconnect_after_close_works() {
    let path = db_path();
    {
        let conn = open(&path).expect("open");
        conn.close().expect("close");
    }
    {
        let conn = open(&path).expect("re-open");
        let version: i64 = conn
            .query_row("SELECT MAX(version) FROM schema_version", [], |row| {
                row.get(0)
            })
            .expect("read version");
        assert_eq!(version, SCHEMA_VERSION);
        conn.close().expect("close");
    }
    let _ = fs::remove_file(&path);
}

fn raw_db_at_version(version: i64) -> PathBuf {
    let path = db_path();
    let conn = Connection::open(&path).expect("open raw");
    conn.execute_batch(
        "CREATE TABLE schema_version (version INTEGER NOT NULL, migrated_at TEXT NOT NULL);
         CREATE TABLE state_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
    )
    .expect("seed schema");
    conn.execute(
        "INSERT INTO schema_version (version, migrated_at) VALUES (?1, '2026-01-01T00:00:00Z')",
        params![version],
    )
    .expect("seed version");
    conn.execute(
        "INSERT INTO state_meta (key, value) VALUES ('sentinel', 'keep')",
        [],
    )
    .expect("seed sentinel row");
    conn.close().expect("close");
    path
}

fn raw_probe(path: &std::path::Path) -> (i64, String, bool) {
    let conn = Connection::open(path).expect("reopen raw");
    let version: i64 = conn
        .query_row("SELECT MAX(version) FROM schema_version", [], |row| {
            row.get(0)
        })
        .expect("read version");
    let sentinel: String = conn
        .query_row(
            "SELECT value FROM state_meta WHERE key = 'sentinel'",
            [],
            |row| row.get(0),
        )
        .expect("sentinel row survives");
    let review_table: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='review_state'",
            [],
            |row| row.get(0),
        )
        .expect("probe review_state");
    (version, sentinel, review_table > 0)
}

#[test]
fn legacy_versions_fail_closed_without_mutation() {
    for version in [2_i64, 13_i64] {
        let path = raw_db_at_version(version);
        let err = open(&path).expect_err("non-v1 store must be rejected");
        match err {
            caduceus::error::CaduceusError::StoreVersionUnsupported {
                found, supported, ..
            } => {
                assert_eq!(found, version);
                assert_eq!(supported, SCHEMA_VERSION);
            }
            other => panic!("expected StoreVersionUnsupported; got: {other:?}"),
        }
        assert_eq!(
            raw_probe(&path),
            (version, "keep".to_string(), false),
            "rejection must not mutate the v{version} store"
        );
        let _ = fs::remove_file(&path);
    }
}

#[test]
fn v0_store_fails_closed_without_mutation() {
    let path = raw_db_at_version(0);
    let err = open(&path).expect_err("v0 store must be rejected");
    assert!(
        matches!(err, caduceus::error::CaduceusError::StateCorrupt { .. }),
        "expected StateCorrupt; got: {err:?}"
    );
    assert_eq!(
        raw_probe(&path),
        (0, "keep".to_string(), false),
        "rejection must not mutate the v0 store"
    );
    let _ = fs::remove_file(&path);
}

#[test]
fn open_sets_wal_and_busy_timeout() {
    let path = db_path();
    let conn = open(&path).expect("open fresh db");

    let journal_mode: String = conn
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .expect("read journal_mode");
    assert_eq!(journal_mode, "wal");

    let busy_timeout: i64 = conn
        .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
        .expect("read busy_timeout");
    assert_eq!(busy_timeout, 5000, "busy timeout must be 5s");

    conn.close().expect("close");
    let _ = fs::remove_file(&path);
}

#[test]
fn checkpoint_wal_truncates_wal_and_preserves_rows() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("sqlite-ckpt-{}-{}", std::process::id(), n));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("mkdir");
    // checkpoint_wal keys off DB_FILENAME inside the state dir.
    let path = dir.join(DB_FILENAME);
    let wal_path = dir.join(format!("{DB_FILENAME}-wal"));

    let conn = open(&path).expect("open fresh db");
    for n in 0..16 {
        conn.execute(
            "INSERT INTO circuit_state (scope, scope_id, state) VALUES (?1, ?2, 'closed')",
            params!["lease-gc-test", format!("scope-{n}")],
        )
        .expect("insert row");
    }

    // Checkpoint while `conn` is still open (no read transaction
    // held): the TRUNCATE must fold the frames and reset the WAL.
    checkpoint_wal(&dir).expect("checkpoint wal");
    if wal_path.exists() {
        assert_eq!(
            fs::metadata(&wal_path).expect("wal metadata").len(),
            0,
            "wal must be truncated to zero"
        );
    }

    // Rows survive the checkpoint (read back through the still-open
    // connection, then through a fresh one).
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM circuit_state WHERE scope = 'lease-gc-test'",
            [],
            |row| row.get(0),
        )
        .expect("count rows");
    assert_eq!(count, 16);
    conn.close().expect("close");

    // Idempotent: a second checkpoint on a quiet database is fine.
    checkpoint_wal(&dir).expect("second checkpoint wal");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn checkpoint_wal_missing_database_is_noop() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("sqlite-nowal-{}-{}", std::process::id(), n));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("mkdir");

    checkpoint_wal(&dir).expect("checkpoint with no database");
    assert!(
        !dir.join(DB_FILENAME).exists(),
        "checkpoint must not create a database"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn checkpoint_wal_busy_reader_is_ok() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("sqlite-ckpt-busy-{}-{}", std::process::id(), n));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("mkdir");
    let path = dir.join(DB_FILENAME);
    let wal_path = dir.join(format!("{DB_FILENAME}-wal"));

    let writer = open(&path).expect("open writer");
    writer
        .execute(
            "INSERT INTO circuit_state (scope, scope_id, state) VALUES ('busy-test', 's1', 'closed')",
            [],
        )
        .expect("insert row");

    // Reader holds a WAL snapshot via an open read transaction:
    // the TRUNCATE checkpoint must report busy internally but
    // still return Ok (documented contract), folding nothing.
    let reader = open(&path).expect("open reader");
    reader.execute_batch("BEGIN").expect("begin reader");
    let seen: i64 = reader
        .query_row(
            "SELECT COUNT(*) FROM circuit_state WHERE scope = 'busy-test'",
            [],
            |row| row.get(0),
        )
        .expect("reader snapshot query");
    assert_eq!(seen, 1);

    checkpoint_wal(&dir).expect("busy checkpoint is Ok, not an error");

    reader.execute_batch("ROLLBACK").expect("release reader");
    drop(reader);

    // With the reader gone the next checkpoint folds and truncates.
    checkpoint_wal(&dir).expect("checkpoint after reader release");
    if wal_path.exists() {
        assert_eq!(
            fs::metadata(&wal_path).expect("wal metadata").len(),
            0,
            "wal truncated once readers release"
        );
    }

    let count: i64 = writer
        .query_row(
            "SELECT COUNT(*) FROM circuit_state WHERE scope = 'busy-test'",
            [],
            |row| row.get(0),
        )
        .expect("count rows");
    assert_eq!(count, 1, "rows preserved across busy checkpoints");
    writer.close().expect("close writer");
    let _ = fs::remove_dir_all(&dir);
}

fn churned_state_dir(incremental: bool) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(1000);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("sqlite-vacuum-test-{}-{}", std::process::id(), n));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let db = dir.join(DB_FILENAME);
    {
        // `auto_vacuum` is a file-format choice that must be set
        // before any table exists; mirror the migrate-state
        // rebuild recipe (pragma on an empty file, then schema).
        let raw = Connection::open(&db).expect("open raw db");
        if incremental {
            raw.execute_batch("PRAGMA auto_vacuum=INCREMENTAL;")
                .expect("set auto_vacuum");
        }
        raw.execute_batch("PRAGMA journal_mode=WAL;")
            .expect("enable WAL");
    }

    let conn = open_in(&dir).expect("open store");
    conn.execute_batch("CREATE TABLE vacuum_probe (data TEXT NOT NULL);")
        .expect("create probe table");
    let payload = "x".repeat(8192);
    for _ in 0..300 {
        conn.execute(
            "INSERT INTO vacuum_probe (data) VALUES (?1)",
            params![payload],
        )
        .expect("insert probe row");
    }
    drop(conn);
    checkpoint_wal(&dir).expect("checkpoint after inserts");

    // Delete the tail rows so the freed pages sit at the end of
    // the file, where incremental_vacuum can release them.
    let conn = open_in(&dir).expect("reopen store");
    conn.execute_batch("DELETE FROM vacuum_probe WHERE rowid > 10;")
        .expect("delete tail probe rows");
    drop(conn);
    checkpoint_wal(&dir).expect("checkpoint after deletes");
    dir
}

#[test]
fn store_report_on_missing_db_is_absent_not_created() {
    let dir = churned_state_dir(false);
    let absent = dir.join("absent-state");
    fs::create_dir_all(&absent).unwrap();

    let report = store_report(&absent).expect("report missing store");
    assert!(!report.present);
    assert_eq!(report.db_bytes, 0);
    assert_eq!(report.wal_bytes, 0);
    assert_eq!(report.freelist_pages, 0);
    assert_eq!(report.auto_vacuum_mode, "none");
    assert!(
        !absent.join(DB_FILENAME).exists(),
        "reporting must not create a store"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn store_report_describes_incremental_store_with_freelist() {
    let dir = churned_state_dir(true);

    let report = store_report(&dir).expect("report store");
    assert!(report.present);
    assert_eq!(report.auto_vacuum_mode, "incremental");
    assert!(report.db_bytes > 0, "db bytes reported");
    assert!(report.page_count > 0, "page count reported");
    assert!(
        report.freelist_pages > 0,
        "tail deletes must leave freelist pages before any vacuum, got {}",
        report.freelist_pages
    );
    assert!(
        report.quick_check_ok,
        "quick_check must pass on a healthy store"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn incremental_vacuum_shrinks_file_and_reduces_freelist() {
    let dir = churned_state_dir(true);
    let db = dir.join(DB_FILENAME);

    let before = store_report(&dir).expect("report before");
    let size_before = fs::metadata(&db).expect("db metadata").len();

    let freed = incremental_vacuum(&dir).expect("incremental vacuum");
    assert!(freed > 0, "vacuum must release tail freelist pages");

    let after = store_report(&dir).expect("report after");
    let size_after = fs::metadata(&db).expect("db metadata").len();
    assert!(
        after.freelist_pages < before.freelist_pages,
        "freelist must shrink: {} -> {}",
        before.freelist_pages,
        after.freelist_pages
    );
    assert!(
        size_after < size_before,
        "db file must shrink: {size_before} -> {size_after}"
    );
    assert!(after.quick_check_ok);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn incremental_vacuum_on_none_mode_store_is_a_noop() {
    let dir = churned_state_dir(false);

    let before = store_report(&dir).expect("report before");
    assert_eq!(before.auto_vacuum_mode, "none");
    assert!(before.freelist_pages > 0, "fixture needs a freelist");

    let freed = incremental_vacuum(&dir).expect("incremental vacuum");
    assert_eq!(freed, 0, "NONE-mode stores cannot incremental-vacuum");

    let after = store_report(&dir).expect("report after");
    assert_eq!(after.freelist_pages, before.freelist_pages);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn pre_3_0_schema_v1_with_legacy_table_fails_closed_without_mutation() {
    for legacy_table in ["queue_entries", "checkpoints"] {
        let state_dir = temp_dir_path();
        let db = state_dir.join(DB_FILENAME);
        {
            let conn = Connection::open(&db).expect("seed db");
            conn.execute_batch(&format!(
                "CREATE TABLE schema_version (version INTEGER NOT NULL, applied_at TEXT NOT NULL);
                 INSERT INTO schema_version (version, applied_at) VALUES (1, '2026-01-01T00:00:00Z');
                 CREATE TABLE {legacy_table} (id TEXT PRIMARY KEY);"
            ))
            .expect("seed legacy v1 schema");
        }

        let err = open_in(&state_dir).expect_err("legacy v1 store must fail closed");
        assert!(
            matches!(err, caduceus::error::CaduceusError::StateCorrupt { .. }),
            "expected StateCorrupt for {legacy_table}, got: {err:?}"
        );
        assert!(
            err.to_string().contains(legacy_table),
            "error should name '{legacy_table}', got: {err}"
        );

        let conn = Connection::open(&db).expect("reopen raw db");
        let review_state_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'review_state'",
                [],
                |row| row.get(0),
            )
            .expect("inspect sqlite_master");
        assert_eq!(
            review_state_count, 0,
            "open_in must not mutate legacy v1 store containing {legacy_table}"
        );
        let _ = fs::remove_dir_all(&state_dir);
    }
}

fn temp_dir_path() -> PathBuf {
    db_path().parent().expect("db parent dir").to_path_buf()
}

#[test]
fn legacy_table_without_schema_version_fails_closed_without_mutation() {
    for legacy_table in ["queue_entries", "checkpoints"] {
        let state_dir = temp_dir_path();
        let db = state_dir.join(DB_FILENAME);
        {
            let conn = Connection::open(&db).expect("seed db");
            conn.execute_batch(&format!(
                "CREATE TABLE {legacy_table} (id TEXT PRIMARY KEY);"
            ))
            .expect("seed legacy table");
        }

        let err = open_in(&state_dir).expect_err("legacy store must fail closed on first open");
        assert!(
            matches!(err, caduceus::error::CaduceusError::StateCorrupt { .. }),
            "expected StateCorrupt for {legacy_table}, got: {err:?}"
        );
        assert!(
            err.to_string().contains(legacy_table),
            "error should name '{legacy_table}', got: {err}"
        );

        let conn = Connection::open(&db).expect("reopen raw db");
        for table in ["schema_version", "review_state"] {
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                    params![table],
                    |row| row.get(0),
                )
                .expect("inspect sqlite_master");
            assert_eq!(count, 0, "{table} must not be created for {legacy_table}");
        }
        drop(conn);
        let _ = fs::remove_dir_all(&state_dir);
    }
}

#[test]
fn rejected_non_wal_store_is_byte_identical_after_failed_open() {
    let path = db_path();
    {
        let conn = Connection::open(&path).expect("open raw");
        conn.execute_batch("PRAGMA journal_mode=DELETE;")
            .expect("pin DELETE journal mode");
        conn.execute_batch(
            "CREATE TABLE schema_version (version INTEGER NOT NULL, migrated_at TEXT NOT NULL);",
        )
        .expect("seed schema_version");
        conn.execute(
            "INSERT INTO schema_version (version, migrated_at) VALUES (?1, ?2)",
            params![13_i64, "2026-01-01T00:00:00Z"],
        )
        .expect("seed v13");
    }

    let before = fs::read(&path).expect("read seeded bytes");

    let err = open(&path).expect_err("v13 store must be rejected");
    match err {
        caduceus::error::CaduceusError::StoreVersionUnsupported {
            found, supported, ..
        } => {
            assert_eq!(found, 13);
            assert_eq!(supported, SCHEMA_VERSION);
        }
        other => panic!("expected StoreVersionUnsupported; got: {other:?}"),
    }

    let after = fs::read(&path).expect("read bytes after failed open");
    assert_eq!(before, after, "refused open must not mutate the file");

    let conn = Connection::open(&path).expect("reopen raw");
    let journal: String = conn
        .pragma_query_value(None, "journal_mode", |row| row.get(0))
        .expect("read journal mode");
    assert_eq!(journal.to_lowercase(), "delete");
    drop(conn);
    let _ = fs::remove_file(&path);
}
