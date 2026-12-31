//! CI-rejection store round-trip.

use caduceus::review::RepositoryId;
use caduceus::state::review::{
    parse_review_ci_rejections, serialize_review_ci_rejections, ReviewStore,
    MAX_CI_REJECTIONS_PER_PR, REVIEW_CI_REJECTIONS_FILE_VERSION,
};
use caduceus::store::{open, SCHEMA_VERSION};
use rusqlite::Connection;
use tempfile::tempdir;

fn repo() -> RepositoryId {
    RepositoryId {
        owner: "Owner".to_string(),
        repo: "R".to_string(),
    }
}

#[test]
fn json_round_trip_and_idempotent_insert() {
    let dir = tempdir().expect("tempdir");
    let store = ReviewStore::open(dir.path()).expect("open");
    let r = repo();
    store.record_ci_rejection(&r, 7, "abc123").expect("record");
    store
        .record_ci_rejection(&r, 7, "abc123")
        .expect("re-failure");
    let shas = store.ci_rejected_head_shas(&r, 7).expect("read");
    assert_eq!(shas, vec!["abc123".to_string()]);
    let bumped = store
        .ci_rejection(&r, 7, "abc123")
        .expect("lookup")
        .expect("row");
    assert_eq!(bumped.recheck_count, 1);

    let path = dir.path().join("review_ci_rejections.json");
    let body = std::fs::read_to_string(&path).expect("file written");
    let parsed = parse_review_ci_rejections(&body).expect("parse");
    assert_eq!(parsed.version, REVIEW_CI_REJECTIONS_FILE_VERSION);
    assert_eq!(parsed.rejections.len(), 1);
    assert_eq!(parsed.rejections[0].repository.owner, "owner");
    assert_eq!(parsed.rejections[0].repository.repo, "r");
    let again = serialize_review_ci_rejections(&parsed).expect("serialize");
    let reparsed = parse_review_ci_rejections(&again).expect("reparse");
    assert_eq!(reparsed, parsed);
}

#[test]
fn missing_file_is_empty() {
    let dir = tempdir().expect("tempdir");
    let store = ReviewStore::open(dir.path()).expect("open");
    let shas = store.ci_rejected_head_shas(&repo(), 1).expect("read");
    assert!(shas.is_empty());
}

#[test]
fn sqlite_round_trip() {
    let dir = tempdir().expect("tempdir");
    let store = ReviewStore::open_sqlite(dir.path()).expect("open sqlite");
    let r = repo();
    store
        .record_ci_rejection(&r, 3, "deadbeef")
        .expect("record");
    let shas = store.ci_rejected_head_shas(&r, 3).expect("read");
    assert_eq!(shas, vec!["deadbeef".to_string()]);
    // Case-normalised owner/repo on read.
    let other = RepositoryId {
        owner: "owner".to_string(),
        repo: "r".to_string(),
    };
    let shas2 = store.ci_rejected_head_shas(&other, 3).expect("read");
    assert_eq!(shas2, vec!["deadbeef".to_string()]);
}

#[test]
fn per_pr_cap_drops_oldest_json() {
    let dir = tempdir().expect("tempdir");
    let store = ReviewStore::open(dir.path()).expect("open");
    let r = repo();
    let other = RepositoryId {
        owner: "other".to_string(),
        repo: "x".to_string(),
    };
    // Unrelated PR must not be pruned by this PR's cap.
    store
        .record_ci_rejection(&other, 1, "keepme")
        .expect("other");
    for i in 0..(MAX_CI_REJECTIONS_PER_PR + 3) {
        let sha = format!("sha{i:04x}");
        store.record_ci_rejection(&r, 7, &sha).expect("record");
    }
    let shas = store.ci_rejected_head_shas(&r, 7).expect("read");
    assert_eq!(shas.len(), MAX_CI_REJECTIONS_PER_PR);
    assert!(!shas.iter().any(|s| s == "sha0000"));
    assert!(shas.iter().any(|s| s == "sha0022")); // 0..35 → keep 3..34
    let other_shas = store.ci_rejected_head_shas(&other, 1).expect("other read");
    assert_eq!(other_shas, vec!["keepme".to_string()]);
}

#[test]
fn sqlite_keyed_read_isolates_prs() {
    let dir = tempdir().expect("tempdir");
    let store = ReviewStore::open_sqlite(dir.path()).expect("open sqlite");
    let r = repo();
    let other = RepositoryId {
        owner: "other".to_string(),
        repo: "x".to_string(),
    };
    store.record_ci_rejection(&r, 7, "aaa").expect("a");
    store.record_ci_rejection(&r, 8, "bbb").expect("b");
    store.record_ci_rejection(&other, 7, "ccc").expect("c");
    assert_eq!(
        store.ci_rejected_head_shas(&r, 7).expect("r7"),
        vec!["aaa".to_string()]
    );
    assert_eq!(
        store.ci_rejected_head_shas(&r, 8).expect("r8"),
        vec!["bbb".to_string()]
    );
}

#[test]
fn v1_store_open_creates_ci_rejections_table() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("state.db");
    {
        let conn = Connection::open(&db_path).expect("create");
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE schema_version (version INTEGER NOT NULL, migrated_at TEXT NOT NULL);
             INSERT INTO schema_version (version, migrated_at) VALUES (1, '2026-01-01T00:00:00Z');
             CREATE TABLE review_queue_entries (
                review_key TEXT PRIMARY KEY, owner TEXT NOT NULL, repo TEXT NOT NULL,
                pull_request INTEGER NOT NULL, head_sha TEXT NOT NULL, base_sha TEXT NOT NULL,
                base_ref TEXT NOT NULL, merge_base TEXT NOT NULL, phase TEXT NOT NULL,
                attempts INTEGER NOT NULL DEFAULT 0, last_error TEXT, last_run_id TEXT,
                next_attempt_at TEXT, queued_at TEXT NOT NULL, updated_at TEXT NOT NULL,
                review_generation INTEGER NOT NULL DEFAULT 1,
                blocked_source TEXT, blocked_recovery_hint TEXT
             );
             CREATE TABLE review_state (
                owner TEXT NOT NULL, repo TEXT NOT NULL, pull_request INTEGER NOT NULL,
                last_reviewed_head_sha TEXT, last_verdict TEXT, last_reviewed_at TEXT,
                sticky_comment_id INTEGER, last_run_id TEXT,
                review_generation INTEGER NOT NULL DEFAULT 1,
                publication_state TEXT NOT NULL DEFAULT 'pending',
                publication_attempt_count INTEGER NOT NULL DEFAULT 0,
                next_publish_at TEXT, last_publish_error TEXT,
                PRIMARY KEY (owner, repo, pull_request)
             );
             CREATE TABLE review_history (
                review_run_id TEXT PRIMARY KEY, owner TEXT NOT NULL, repo TEXT NOT NULL,
                pull_request INTEGER NOT NULL, head_sha TEXT NOT NULL,
                review_generation INTEGER NOT NULL, completed_at TEXT NOT NULL,
                result_json TEXT NOT NULL
             );",
        )
        .expect("seed v1 store");
    }
    let _ = open(&db_path).expect("open applies missing tables idempotently");
    let conn = Connection::open(&db_path).expect("reopen");
    let version: i64 = conn
        .query_row("SELECT MAX(version) FROM schema_version", [], |r| r.get(0))
        .expect("version");
    assert_eq!(version, SCHEMA_VERSION);
    let table: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='review_ci_rejections'",
            [],
            |r| r.get(0),
        )
        .expect("probe");
    assert_eq!(table, 1);
}

#[test]
fn legacy_four_field_json_parses() {
    let body = r#"{"version":1,"rejections":[{"repository":{"owner":"owner","repo":"r"},"pull_request":7,"head_sha":"abc123"}]}"#;
    let parsed = parse_review_ci_rejections(body).expect("legacy parse");
    assert_eq!(parsed.rejections.len(), 1);
    let row = &parsed.rejections[0];
    assert_eq!(row.head_sha, "abc123");
    assert!(row.first_rejected_at.is_none());
    assert!(row.last_checked_at.is_none());
    assert_eq!(row.recheck_count, 0);
    assert!(row.next_recheck_at.is_none());
    assert!(
        !row.backoff_active(chrono::Utc::now()),
        "legacy rows stay immediately eligible"
    );
}

#[test]
fn sqlite_alter_adds_backoff_columns_without_bumping_schema() {
    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("state.db");
    {
        let conn = Connection::open(&db_path).expect("create");
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE schema_version (version INTEGER NOT NULL, migrated_at TEXT NOT NULL);
             INSERT INTO schema_version (version, migrated_at) VALUES (1, '2026-01-01T00:00:00Z');
             CREATE TABLE review_ci_rejections (
                owner TEXT NOT NULL, repo TEXT NOT NULL,
                pull_request INTEGER NOT NULL, head_sha TEXT NOT NULL,
                PRIMARY KEY (owner, repo, pull_request, head_sha)
             );
             INSERT INTO review_ci_rejections (owner, repo, pull_request, head_sha)
             VALUES ('owner', 'r', 7, 'deadbeef');",
        )
        .expect("seed 4-column table");
    }
    let conn = open(&db_path).expect("open upgrades columns");
    let version: i64 = conn
        .query_row("SELECT MAX(version) FROM schema_version", [], |r| r.get(0))
        .expect("version");
    assert_eq!(version, SCHEMA_VERSION);
    let mut stmt = conn
        .prepare("PRAGMA table_info(review_ci_rejections)")
        .expect("pragma");
    let cols: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .expect("cols")
        .map(|c| c.expect("name"))
        .collect();
    for name in [
        "first_rejected_at",
        "last_checked_at",
        "recheck_count",
        "next_recheck_at",
    ] {
        assert!(cols.iter().any(|c| c == name), "missing {name}: {cols:?}");
    }
    let store = ReviewStore::open_sqlite(dir.path()).expect("store");
    let row = store
        .ci_rejection(&repo(), 7, "deadbeef")
        .expect("read")
        .expect("legacy row");
    assert!(row.next_recheck_at.is_none());
    assert_eq!(row.recheck_count, 0);
}

#[test]
fn record_failure_schedules_tiered_backoff() {
    let dir = tempdir().expect("tempdir");
    let store = ReviewStore::open(dir.path()).expect("open");
    let r = repo();
    let t0 = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    store
        .record_ci_rejection_at(&r, 7, "abc123", t0)
        .expect("first");
    let first = store.ci_rejection(&r, 7, "abc123").unwrap().unwrap();
    assert_eq!(first.recheck_count, 0);
    assert_eq!(
        first.next_recheck_at,
        Some(t0 + chrono::Duration::minutes(5))
    );

    let t1 = t0 + chrono::Duration::minutes(6);
    store
        .record_ci_rejection_at(&r, 7, "abc123", t1)
        .expect("second");
    let second = store.ci_rejection(&r, 7, "abc123").unwrap().unwrap();
    assert_eq!(second.recheck_count, 1);
    assert_eq!(second.first_rejected_at, first.first_rejected_at);
    assert_eq!(
        second.next_recheck_at,
        Some(t1 + chrono::Duration::minutes(15))
    );

    let t2 = t1 + chrono::Duration::minutes(16);
    store
        .record_ci_rejection_at(&r, 7, "abc123", t2)
        .expect("third");
    let third = store.ci_rejection(&r, 7, "abc123").unwrap().unwrap();
    assert_eq!(third.recheck_count, 2);
    assert_eq!(
        third.next_recheck_at,
        Some(t2 + chrono::Duration::minutes(30))
    );

    let t3 = t2 + chrono::Duration::minutes(31);
    store
        .record_ci_rejection_at(&r, 7, "abc123", t3)
        .expect("fourth");
    let fourth = store.ci_rejection(&r, 7, "abc123").unwrap().unwrap();
    assert_eq!(fourth.recheck_count, 3);
    assert_eq!(
        fourth.next_recheck_at,
        Some(t3 + chrono::Duration::minutes(60))
    );

    let t4 = t3 + chrono::Duration::minutes(61);
    store
        .record_ci_rejection_at(&r, 7, "abc123", t4)
        .expect("fifth");
    let fifth = store.ci_rejection(&r, 7, "abc123").unwrap().unwrap();
    assert_eq!(fifth.recheck_count, 4);
    assert_eq!(
        fifth.next_recheck_at,
        Some(t4 + chrono::Duration::minutes(60))
    );
}
