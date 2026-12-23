//! P6-3b (#958) upgrade rehearsal.
//!
//! The v12 → v13 step drops the issue-queue tables
//! (`queue_entries`, `claims`) — the Phase 6 point of no return.
//! These tests rehearse every pre-v13 shape an operator store can
//! be in: a hand-built v12 store with seeded keeper rows, a copied
//! real v12 fixture (`n-era`), a JSON-only fossil directory
//! (`n-era-investigation`), and a future-version store (refused —
//! the same structural gate a pre-P6-3b binary applies to a v13
//! store, closing rollback across the bump).

use std::fs;
use std::path::{Path, PathBuf};

use caduceus::error::CaduceusError;
use caduceus::store::{open_in, SCHEMA_VERSION};
use rusqlite::Connection;

fn temp_dir(tag: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "upgrade-rehearsal-{tag}-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn table_exists(conn: &Connection, name: &str) -> bool {
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
            [name],
            |r| r.get(0),
        )
        .expect("probe table");
    count > 0
}

fn version_of(conn: &Connection) -> i64 {
    conn.query_row("SELECT MAX(version) FROM schema_version", [], |r| r.get(0))
        .expect("read schema version")
}

/// Frozen v12 DDL (the last pre-P6-3b shape) plus seeded rows in
/// both the doomed tables and the keeper tables.
fn build_v12_store(dir: &Path) {
    let conn = Connection::open(dir.join("state.db")).expect("open raw v12 db");
    conn.execute_batch(
        "CREATE TABLE schema_version (version INTEGER NOT NULL, migrated_at TEXT NOT NULL);
         INSERT INTO schema_version (version, migrated_at) VALUES (12, '2026-01-01T00:00:00Z');
         CREATE TABLE queue_entries (
             issue_key TEXT PRIMARY KEY, phase TEXT NOT NULL, ticket_type TEXT NOT NULL,
             attempts INTEGER NOT NULL DEFAULT 0, last_error TEXT, last_run_id TEXT,
             next_attempt_at TEXT, finalization TEXT, queued_at TEXT NOT NULL,
             updated_at TEXT NOT NULL, generation INTEGER NOT NULL DEFAULT 1,
             blocked_source TEXT, blocked_recovery_hint TEXT);
         CREATE TABLE claims (
             claim_id TEXT PRIMARY KEY, issue_key TEXT NOT NULL, worker_pid INTEGER,
             token TEXT NOT NULL, claimed_at TEXT NOT NULL, expires_at TEXT NOT NULL,
             FOREIGN KEY (issue_key) REFERENCES queue_entries(issue_key));
         CREATE TABLE checkpoints (
             run_id TEXT NOT NULL, stage TEXT NOT NULL, checkpoint_data TEXT,
             created_at TEXT NOT NULL, operation_id TEXT, remote_marker TEXT,
             PRIMARY KEY (run_id, stage));
         CREATE TABLE state_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
         CREATE TABLE circuit_state (
             scope TEXT NOT NULL, scope_id TEXT NOT NULL,
             state TEXT NOT NULL DEFAULT 'closed',
             consecutive_failures INTEGER NOT NULL DEFAULT 0,
             last_failure_at INTEGER, opened_at INTEGER, last_probe_at INTEGER,
             PRIMARY KEY (scope, scope_id));
         CREATE TABLE leases (
             issue_key TEXT PRIMARY KEY, owner_id TEXT NOT NULL,
             fencing_token INTEGER NOT NULL, expires_at INTEGER NOT NULL,
             state TEXT NOT NULL CHECK(state IN ('held', 'released', 'expired')));
         CREATE TABLE oci_runs (
             run_id TEXT PRIMARY KEY, container_id TEXT, state TEXT NOT NULL,
             engine TEXT NOT NULL, created_at TEXT NOT NULL, updated_at TEXT NOT NULL,
             daemon_id TEXT NOT NULL, issue_id TEXT NOT NULL,
             worker_command_sha256 TEXT NOT NULL);
         CREATE TABLE review_queue_entries (
             review_key TEXT PRIMARY KEY, owner TEXT NOT NULL, repo TEXT NOT NULL,
             pull_request INTEGER NOT NULL, head_sha TEXT NOT NULL, base_sha TEXT NOT NULL,
             base_ref TEXT NOT NULL, merge_base TEXT NOT NULL, phase TEXT NOT NULL,
             attempts INTEGER NOT NULL DEFAULT 0, last_error TEXT, last_run_id TEXT,
             next_attempt_at TEXT, queued_at TEXT NOT NULL, updated_at TEXT NOT NULL,
             review_generation INTEGER NOT NULL DEFAULT 1,
             blocked_source TEXT, blocked_recovery_hint TEXT);
         CREATE TABLE review_state (
             owner TEXT NOT NULL, repo TEXT NOT NULL, pull_request INTEGER NOT NULL,
             last_reviewed_head_sha TEXT, last_verdict TEXT, last_published_verdict TEXT,
             last_reviewed_at TEXT, sticky_comment_id INTEGER, last_run_id TEXT,
             review_generation INTEGER NOT NULL DEFAULT 1,
             publication_state TEXT NOT NULL DEFAULT 'pending',
             publication_attempt_count INTEGER NOT NULL DEFAULT 0,
             next_publish_at TEXT, last_publish_error TEXT,
             check_state TEXT NOT NULL DEFAULT 'never_started', check_head_sha TEXT,
             check_run_id INTEGER, check_review_generation INTEGER, check_conclusion TEXT,
             check_last_error TEXT, check_last_error_class TEXT,
             check_attempt_count INTEGER NOT NULL DEFAULT 0, check_next_attempt_at TEXT,
             PRIMARY KEY (owner, repo, pull_request));
         CREATE TABLE review_history (
             review_run_id TEXT PRIMARY KEY, owner TEXT NOT NULL, repo TEXT NOT NULL,
             pull_request INTEGER NOT NULL, head_sha TEXT NOT NULL,
             review_generation INTEGER NOT NULL, completed_at TEXT NOT NULL,
             result_json TEXT NOT NULL);
         CREATE TABLE review_ci_rejections (
             owner TEXT NOT NULL, repo TEXT NOT NULL, pull_request INTEGER NOT NULL,
             head_sha TEXT NOT NULL,
             PRIMARY KEY (owner, repo, pull_request, head_sha));",
    )
    .expect("create v12 tables");
    conn.execute(
        "INSERT INTO queue_entries (issue_key, phase, ticket_type, attempts, queued_at, updated_at, generation)
         VALUES ('owner/repo#1', 'queued', 'code', 0, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', 1)",
        [],
    )
    .expect("seed queue row");
    conn.execute(
        "INSERT INTO claims (claim_id, issue_key, worker_pid, token, claimed_at, expires_at)
         VALUES ('claim-1', 'owner/repo#1', 4242, 'tok', '2026-01-01T00:00:00Z', '2026-01-01T01:00:00Z')",
        [],
    )
    .expect("seed claim row");
    conn.execute(
        "INSERT INTO checkpoints (run_id, stage, checkpoint_data, created_at, operation_id, remote_marker)
         VALUES ('keep-run', 'stage1', 'keep-data', '2026-01-01T00:00:00Z', NULL, NULL)",
        [],
    )
    .expect("seed checkpoint row");
    conn.execute(
        "INSERT INTO state_meta (key, value) VALUES ('last_outcome', 'idle')",
        [],
    )
    .expect("seed meta row");
    conn.execute(
        "INSERT INTO review_queue_entries
         (review_key, owner, repo, pull_request, head_sha, base_sha, base_ref, merge_base, phase, queued_at, updated_at)
         VALUES ('owner/repo#7', 'owner', 'repo', 7, 'headsha', 'basesha', 'main', 'mergebase', 'queued',
                 '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
        [],
    )
    .expect("seed review queue row");
    conn.execute(
        "INSERT INTO review_state (owner, repo, pull_request) VALUES ('owner', 'repo', 7)",
        [],
    )
    .expect("seed review state row");
    drop(conn);
}

#[test]
fn handbuilt_v12_store_drops_issue_tables_and_keeps_keepers() {
    let dir = temp_dir("v12-handbuilt");
    build_v12_store(&dir);

    let conn = open_in(&dir).expect("open v12 store migrates to v13");
    drop(conn);

    let conn = Connection::open(dir.join("state.db")).expect("reopen raw");
    assert_eq!(version_of(&conn), SCHEMA_VERSION);
    assert_eq!(SCHEMA_VERSION, 13, "rehearsal pins the v13 bump");
    for dropped in ["queue_entries", "claims"] {
        assert!(
            !table_exists(&conn, dropped),
            "issue table {dropped} must be dropped at v13"
        );
    }
    // Keeper rows survive the drop.
    let data: Option<String> = conn
        .query_row(
            "SELECT checkpoint_data FROM checkpoints WHERE run_id = 'keep-run'",
            [],
            |r| r.get(0),
        )
        .expect("read checkpoint");
    assert_eq!(data.as_deref(), Some("keep-data"));
    let meta: String = conn
        .query_row(
            "SELECT value FROM state_meta WHERE key = 'last_outcome'",
            [],
            |r| r.get(0),
        )
        .expect("read meta");
    assert_eq!(meta, "idle");
    let review_rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM review_state", [], |r| r.get(0))
        .expect("count review_state");
    assert_eq!(review_rows, 1, "review keeper row preserved");
    drop(conn);

    // Idempotent: a second open is a clean no-op at v13.
    let conn = open_in(&dir).expect("second open at v13");
    assert_eq!(version_of(&conn), SCHEMA_VERSION);
    drop(conn);
    let _ = fs::remove_dir_all(&dir);
}

const N_ERA_DB: &[u8] = include_bytes!("../fixtures/state/n-era/state.db");

#[test]
fn copied_n_era_v12_fixture_upgrades_to_v13() {
    let dir = temp_dir("n-era-copy");
    let db_path = dir.join("state.db");
    fs::write(&db_path, N_ERA_DB).expect("stage n-era fixture copy");

    // Sanity: the committed artefact is the v12 shape with the
    // issue tables present.
    {
        let conn = Connection::open(&db_path).expect("open committed fixture copy");
        assert_eq!(version_of(&conn), 12, "n-era fixture must be v12");
        assert!(table_exists(&conn, "queue_entries"));
        assert!(table_exists(&conn, "claims"));
    }

    let conn = open_in(&dir).expect("copied v12 fixture opens at v13");
    drop(conn);

    let conn = Connection::open(&db_path).expect("reopen raw");
    assert_eq!(version_of(&conn), SCHEMA_VERSION);
    for dropped in ["queue_entries", "claims"] {
        assert!(
            !table_exists(&conn, dropped),
            "issue table {dropped} must be dropped at v13"
        );
    }
    for kept in [
        "checkpoints",
        "review_queue_entries",
        "review_state",
        "review_history",
        "oci_runs",
    ] {
        assert!(
            table_exists(&conn, kept),
            "keeper table {kept} must survive"
        );
    }
    let state_rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM review_state", [], |r| r.get(0))
        .expect("count review_state");
    assert!(state_rows >= 1, "review keeper data preserved");
    drop(conn);
    let _ = fs::remove_dir_all(&dir);
}

const INVESTIGATION_JSON: &[u8] =
    include_bytes!("../fixtures/state/n-era-investigation/state.json");

#[test]
fn json_only_state_dir_gets_fresh_v13_store_fossil_untouched() {
    let dir = temp_dir("json-only");
    let fossil_path = dir.join("state.json");
    fs::write(&fossil_path, INVESTIGATION_JSON).expect("stage fossil state.json");

    let conn = open_in(&dir).expect("open_in creates a fresh current store");
    assert_eq!(version_of(&conn), SCHEMA_VERSION);
    assert!(!table_exists(&conn, "queue_entries"));
    drop(conn);

    let after = fs::read(&fossil_path).expect("read fossil back");
    assert_eq!(
        after, INVESTIGATION_JSON,
        "legacy state.json is an inert fossil: byte-identical after open"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn future_version_store_is_refused() {
    let dir = temp_dir("future-version");
    {
        let conn = Connection::open(dir.join("state.db")).expect("open raw");
        conn.execute_batch(
            "CREATE TABLE schema_version (version INTEGER NOT NULL, migrated_at TEXT NOT NULL);
             INSERT INTO schema_version (version, migrated_at) VALUES (99, '2026-01-01T00:00:00Z');",
        )
        .expect("seed v99");
        drop(conn);
    }
    let err = open_in(&dir).expect_err("v99 must be refused");
    match err {
        CaduceusError::StoreVersionUnsupported {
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
