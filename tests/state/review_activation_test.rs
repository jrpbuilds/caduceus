//! Review-era schema pins at the clean-slate v1: a fresh store
//! carries exactly the v1 tables (review-era tables included, no
//! `checkpoints`, no issue-queue tables), and any other schema
//! version — legacy pre-3.0 or future — is refused without
//! mutation.

use caduceus::store::{open, SCHEMA_VERSION};
use rusqlite::Connection;
use std::fs;
use std::path::PathBuf;

fn temp_dir(tag: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "review-activation-{tag}-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn table_count(conn: &Connection, table: &str) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
        [table],
        |r| r.get(0),
    )
    .unwrap()
}

#[test]
fn legacy_v7_store_is_refused_without_mutation() {
    let dir = temp_dir("sqlite-v7");
    let db_path = dir.join("state.db");
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE schema_version (version INTEGER NOT NULL, migrated_at TEXT NOT NULL);
             INSERT INTO schema_version (version, migrated_at) VALUES (7, '2026-01-01T00:00:00Z');
             CREATE TABLE queue_entries (issue_key TEXT PRIMARY KEY, phase TEXT NOT NULL);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO queue_entries (issue_key, phase) VALUES ('owner/repo#1', 'queued')",
            [],
        )
        .unwrap();
        drop(conn);
    }

    let err = open(&db_path).expect_err("legacy v7 store must be refused");
    match err {
        caduceus::error::CaduceusError::StoreVersionUnsupported {
            backend,
            found,
            supported,
            guidance,
            ..
        } => {
            assert_eq!(backend, "sqlite");
            assert_eq!(found, 7);
            assert_eq!(supported, SCHEMA_VERSION);
            assert!(
                guidance.contains("fresh state directory"),
                "guidance: {guidance}"
            );
        }
        other => panic!("expected StoreVersionUnsupported; got: {other:?}"),
    }

    let conn = Connection::open(&db_path).unwrap();
    let version: i64 = conn
        .query_row("SELECT MAX(version) FROM schema_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, 7, "refusal must not stamp a new version");
    assert_eq!(table_count(&conn, "queue_entries"), 1, "seed table intact");
    for table in ["review_queue_entries", "review_state", "review_history"] {
        assert_eq!(table_count(&conn, table), 0, "{table} must not appear");
    }
    drop(conn);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn future_version_is_refused_structurally() {
    let dir = temp_dir("sqlite-future");
    let db_path = dir.join("state.db");
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE schema_version (version INTEGER NOT NULL, migrated_at TEXT NOT NULL);
             INSERT INTO schema_version (version, migrated_at) VALUES (99, '2026-01-01T00:00:00Z');",
        )
        .unwrap();
        drop(conn);
    }
    let err = open(&db_path).expect_err("v99 rejected");
    match err {
        caduceus::error::CaduceusError::StoreVersionUnsupported {
            backend,
            found,
            supported,
            ..
        } => {
            assert_eq!(backend, "sqlite");
            assert_eq!(found, 99);
            assert_eq!(supported, SCHEMA_VERSION);
        }
        other => panic!("expected StoreVersionUnsupported; got: {other:?}"),
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn fresh_store_has_exactly_the_v1_schema() {
    assert_eq!(SCHEMA_VERSION, 1);
    let dir = temp_dir("v1-exact");
    let db_path = dir.join("state.db");
    let conn = open(&db_path).expect("open fresh v1 store");
    drop(conn);

    let conn = Connection::open(&db_path).unwrap();
    let mut tables: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .filter_map(|r| r.ok())
        .collect();
    tables.sort();
    drop(conn);

    let mut expected: Vec<String> = [
        "schema_version",
        "state_meta",
        "circuit_state",
        "leases",
        "oci_runs",
        "review_queue_entries",
        "review_state",
        "review_history",
        "review_ci_rejections",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    expected.sort();
    assert_eq!(
        tables, expected,
        "fresh store carries exactly the v1 tables"
    );
    let _ = fs::remove_dir_all(&dir);
}
