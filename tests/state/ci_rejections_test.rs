//! CI-rejection store round-trip.

use std::collections::BTreeMap;

use caduceus::review::RepositoryId;
use caduceus::state::review::{
    parse_review_ci_rejections, prune_expired_ci_rejections, serialize_review_ci_rejections,
    CiRejection, ReviewStore, MAX_CI_REJECTIONS_PER_PR, REVIEW_CI_REJECTIONS_FILE_VERSION,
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
    assert!(row.pr_updated_at.is_none());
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
        "pr_updated_at",
    ] {
        assert!(cols.iter().any(|c| c == name), "missing {name}: {cols:?}");
    }
    let store = ReviewStore::open_sqlite(dir.path()).expect("store");
    let row = store
        .ci_rejection(&repo(), 7, "deadbeef")
        .expect("read")
        .expect("legacy row");
    assert!(row.next_recheck_at.is_none());
    assert!(row.pr_updated_at.is_none());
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
        Some(t0 + chrono::Duration::minutes(2))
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
        Some(t1 + chrono::Duration::minutes(5))
    );

    let t2 = t1 + chrono::Duration::minutes(16);
    store
        .record_ci_rejection_at(&r, 7, "abc123", t2)
        .expect("third");
    let third = store.ci_rejection(&r, 7, "abc123").unwrap().unwrap();
    assert_eq!(third.recheck_count, 2);
    assert_eq!(
        third.next_recheck_at,
        Some(t2 + chrono::Duration::minutes(15))
    );

    let t3 = t2 + chrono::Duration::minutes(31);
    store
        .record_ci_rejection_at(&r, 7, "abc123", t3)
        .expect("fourth");
    let fourth = store.ci_rejection(&r, 7, "abc123").unwrap().unwrap();
    assert_eq!(fourth.recheck_count, 3);
    assert_eq!(
        fourth.next_recheck_at,
        Some(t3 + chrono::Duration::minutes(30))
    );

    let t4 = t3 + chrono::Duration::minutes(61);
    store
        .record_ci_rejection_at(&r, 7, "abc123", t4)
        .expect("fifth");
    let fifth = store.ci_rejection(&r, 7, "abc123").unwrap().unwrap();
    assert_eq!(fifth.recheck_count, 4);
    assert_eq!(
        fifth.next_recheck_at,
        Some(t4 + chrono::Duration::minutes(30))
    );
}

fn ts(text: &str) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339(text)
        .unwrap()
        .with_timezone(&chrono::Utc)
}

#[test]
fn pr_updated_at_round_trips_json_and_sqlite() {
    let t0 = ts("2026-01-01T00:00:00Z");
    let updated = ts("2026-01-01T01:00:00Z");
    let r = repo();

    let dir = tempdir().expect("tempdir");
    let store = ReviewStore::open(dir.path()).expect("open");
    store
        .record_ci_rejection_with_pr_updated_at(&r, 7, "abc123", t0, Some(updated))
        .expect("record");
    let row = store.ci_rejection(&r, 7, "abc123").unwrap().expect("row");
    assert_eq!(row.pr_updated_at, Some(updated));
    let body = std::fs::read_to_string(dir.path().join("review_ci_rejections.json"))
        .expect("file written");
    assert!(body.contains("pr_updated_at"), "{body}");
    let parsed = parse_review_ci_rejections(&body).expect("parse");
    assert_eq!(parsed.rejections[0].pr_updated_at, Some(updated));

    let dir = tempdir().expect("tempdir");
    let store = ReviewStore::open_sqlite(dir.path()).expect("open sqlite");
    store
        .record_ci_rejection_with_pr_updated_at(&r, 7, "abc123", t0, Some(updated))
        .expect("record");
    let row = store.ci_rejection(&r, 7, "abc123").unwrap().expect("row");
    assert_eq!(row.pr_updated_at, Some(updated));
    let conn = caduceus::state::store::open_in(dir.path()).expect("reopen");
    let raw: Option<String> = conn
        .query_row(
            "SELECT pr_updated_at FROM review_ci_rejections WHERE pull_request = 7",
            [],
            |row| row.get(0),
        )
        .expect("raw column");
    assert_eq!(raw.as_deref(), Some(updated.to_rfc3339().as_str()));
}

#[test]
fn legacy_eight_field_json_and_sqlite_upgrade_without_pr_updated_at() {
    let body = r#"{"version":1,"rejections":[{"repository":{"owner":"owner","repo":"r"},"pull_request":7,"head_sha":"abc123","first_rejected_at":"2026-01-01T00:00:00Z","last_checked_at":"2026-01-01T00:10:00Z","recheck_count":2,"next_recheck_at":"2026-01-01T00:25:00Z"}]}"#;
    let parsed = parse_review_ci_rejections(body).expect("legacy parse");
    let row = &parsed.rejections[0];
    assert!(row.pr_updated_at.is_none());
    assert_eq!(row.recheck_count, 2);
    assert_eq!(row.next_recheck_at, Some(ts("2026-01-01T00:25:00Z")));

    let dir = tempdir().expect("tempdir");
    let db_path = dir.path().join("state.db");
    {
        let conn = Connection::open(&db_path).expect("create");
        conn.execute_batch(
            "CREATE TABLE schema_version (version INTEGER NOT NULL, migrated_at TEXT NOT NULL);
             INSERT INTO schema_version (version, migrated_at) VALUES (1, '2026-01-01T00:00:00Z');
             CREATE TABLE review_ci_rejections (
                owner TEXT NOT NULL, repo TEXT NOT NULL,
                pull_request INTEGER NOT NULL, head_sha TEXT NOT NULL,
                first_rejected_at TEXT, last_checked_at TEXT,
                recheck_count INTEGER NOT NULL DEFAULT 0, next_recheck_at TEXT,
                PRIMARY KEY (owner, repo, pull_request, head_sha)
             );
             INSERT INTO review_ci_rejections
               (owner, repo, pull_request, head_sha, first_rejected_at,
                last_checked_at, recheck_count, next_recheck_at)
             VALUES ('owner', 'r', 7, 'deadbeef', '2026-01-01T00:00:00Z',
                     '2026-01-01T00:10:00Z', 2, '2026-01-01T00:25:00Z');",
        )
        .expect("seed pre-pr_updated_at table");
    }
    let _ = open(&db_path).expect("open upgrades columns");
    let store = ReviewStore::open_sqlite(dir.path()).expect("store");
    let row = store
        .ci_rejection(&repo(), 7, "deadbeef")
        .expect("read")
        .expect("legacy row");
    assert!(row.pr_updated_at.is_none());
    assert_eq!(row.recheck_count, 2);
    assert_eq!(row.next_recheck_at, Some(ts("2026-01-01T00:25:00Z")));
}

#[test]
fn backoff_active_for_respects_pr_updated_at_and_legacy_fallback() {
    let t0 = ts("2026-01-01T00:00:00Z");
    let now = t0 + chrono::Duration::minutes(30);
    let base = CiRejection {
        repository: RepositoryId {
            owner: "owner".to_string(),
            repo: "r".to_string(),
        },
        pull_request: 7,
        head_sha: "abc123".to_string(),
        first_rejected_at: Some(t0),
        last_checked_at: Some(t0 + chrono::Duration::minutes(10)),
        recheck_count: 1,
        next_recheck_at: Some(t0 + chrono::Duration::minutes(60)),
        pr_updated_at: Some(t0),
    };
    assert!(base.backoff_active_for(now, None));
    assert!(base.backoff_active_for(now, Some(t0)));
    assert!(!base.backoff_active_for(now, Some(t0 + chrono::Duration::minutes(5))));
    assert!(base.backoff_active_for(now, Some(t0 - chrono::Duration::minutes(1))));
    assert!(!base.backoff_active_for(
        t0 + chrono::Duration::minutes(61),
        Some(t0 - chrono::Duration::minutes(1))
    ));

    let legacy = CiRejection {
        pr_updated_at: None,
        ..base.clone()
    };
    assert!(!legacy.backoff_active_for(now, Some(t0 + chrono::Duration::minutes(11))));
    assert!(legacy.backoff_active_for(now, Some(t0 + chrono::Duration::minutes(10))));
    assert!(legacy.backoff_active_for(now, None));

    let untracked = CiRejection {
        pr_updated_at: None,
        last_checked_at: None,
        ..base
    };
    assert!(untracked.backoff_active_for(now, Some(t0 + chrono::Duration::days(1))));
}

fn seed_prune_fixture(store: &ReviewStore) {
    let r = repo();
    let other = RepositoryId {
        owner: "other".to_string(),
        repo: "x".to_string(),
    };
    for (repo_id, pr, head) in [
        (&r, 7, "open-head"),
        (&r, 7, "stale-head"),
        (&r, 8, "closed-head"),
        (&r, 9, "unknown-head"),
        (&other, 7, "other-head"),
    ] {
        store
            .record_ci_rejection(repo_id, pr, head)
            .expect("seed rejection");
    }
}

fn assert_prune_fixture(store: &ReviewStore, stage: u8) {
    let r = repo();
    let other = RepositoryId {
        owner: "other".to_string(),
        repo: "x".to_string(),
    };
    let has = |repo_id: &RepositoryId, pr: u64, head: &str| {
        store
            .ci_rejection(repo_id, pr, head)
            .expect("read")
            .is_some()
    };
    assert!(has(&r, 7, "open-head"), "open head retained");
    assert!(has(&r, 9, "unknown-head"), "unknown head retained");
    assert!(has(&other, 7, "other-head"), "other repo retained");
    assert!(!has(&r, 7, "stale-head"), "superseded head pruned");
    assert_eq!(
        has(&r, 8, "closed-head"),
        stage == 1,
        "closed head retained only while missing-PR pruning is disabled"
    );
}

#[test]
fn prune_for_repo_open_prs_json_and_sqlite() {
    let r = repo();
    let mut open_pr_heads: BTreeMap<u64, Option<String>> = BTreeMap::new();
    open_pr_heads.insert(7, Some("open-head".to_string()));
    open_pr_heads.insert(9, None);

    let dir = tempdir().expect("tempdir");
    let store = ReviewStore::open(dir.path()).expect("open");
    seed_prune_fixture(&store);
    assert_eq!(
        store
            .prune_ci_rejections_for_repo(&r, &open_pr_heads, false)
            .expect("prune"),
        1
    );
    assert_prune_fixture(&store, 1);
    assert_eq!(
        store
            .prune_ci_rejections_for_repo(&r, &open_pr_heads, true)
            .expect("prune"),
        1
    );
    assert_prune_fixture(&store, 2);
    assert_eq!(
        store
            .prune_ci_rejections_for_repo(&r, &open_pr_heads, true)
            .expect("prune is idempotent"),
        0
    );

    let dir = tempdir().expect("tempdir");
    let store = ReviewStore::open_sqlite(dir.path()).expect("open sqlite");
    seed_prune_fixture(&store);
    assert_eq!(
        store
            .prune_ci_rejections_for_repo(&r, &open_pr_heads, false)
            .expect("prune"),
        1
    );
    assert_prune_fixture(&store, 1);
    assert_eq!(
        store
            .prune_ci_rejections_for_repo(&r, &open_pr_heads, true)
            .expect("prune"),
        1
    );
    assert_prune_fixture(&store, 2);
}

#[test]
fn prune_expired_ci_rejections_json_sqlite_and_cold_dir() {
    let now = ts("2026-02-15T00:00:00Z");
    let r = repo();

    let cold_root = tempdir().expect("tempdir");
    let cold = cold_root.path().join("cold");
    assert_eq!(
        prune_expired_ci_rejections(&cold, now, 30, false).expect("cold json"),
        0
    );
    assert!(!cold.exists(), "cold json prune must not create files");
    assert_eq!(
        prune_expired_ci_rejections(&cold, now, 30, true).expect("cold sqlite"),
        0
    );
    assert!(!cold.exists(), "cold sqlite prune must not create files");

    // Existing-but-empty state dir: no backing file, so neither
    // backend may create review-claims/, a lock file, or a database.
    let empty_root = tempdir().expect("tempdir");
    let empty_dir = empty_root.path().join("state");
    std::fs::create_dir_all(&empty_dir).expect("mkdir empty state");
    assert_eq!(
        prune_expired_ci_rejections(&empty_dir, now, 30, false).expect("empty json"),
        0
    );
    assert_eq!(
        prune_expired_ci_rejections(&empty_dir, now, 30, true).expect("empty sqlite"),
        0
    );
    assert!(!empty_dir.join("review-claims").exists());
    assert!(!empty_dir.join("review.lock").exists());
    assert!(!empty_dir.join("state.db").exists());

    // Hand-written single JSON file (never opened as a full store):
    // the direct prune rewrites it without creating review-claims/.
    let hand_dir = tempdir().expect("tempdir");
    std::fs::write(
        hand_dir.path().join("review_ci_rejections.json"),
        r#"{"version":1,"rejections":[{"repository":{"owner":"owner","repo":"r"},"pull_request":7,"head_sha":"old-head","first_rejected_at":"2026-01-01T00:00:00Z","last_checked_at":"2026-01-01T00:00:00Z","recheck_count":0,"next_recheck_at":"2026-01-01T00:02:00Z"}]}"#,
    )
    .expect("write hand-seeded rejections");
    assert_eq!(
        prune_expired_ci_rejections(hand_dir.path(), now, 30, false).expect("hand prune"),
        1
    );
    let body = std::fs::read_to_string(hand_dir.path().join("review_ci_rejections.json"))
        .expect("read pruned file");
    assert!(parse_review_ci_rejections(&body)
        .expect("parse")
        .rejections
        .is_empty());
    assert!(!hand_dir.path().join("review-claims").exists());

    let dir = tempdir().expect("tempdir");
    let store = ReviewStore::open(dir.path()).expect("open");
    store
        .record_ci_rejection_at(&r, 7, "old-head", now - chrono::Duration::days(40))
        .expect("seed old");
    store
        .record_ci_rejection_at(&r, 7, "fresh-head", now - chrono::Duration::days(1))
        .expect("seed fresh");
    assert_eq!(
        prune_expired_ci_rejections(dir.path(), now, 36_501, false).expect("oversized"),
        0
    );
    assert!(store.ci_rejection(&r, 7, "old-head").unwrap().is_some());
    assert_eq!(
        prune_expired_ci_rejections(dir.path(), now, 30, false).expect("prune"),
        1
    );
    assert!(store.ci_rejection(&r, 7, "old-head").unwrap().is_none());
    assert!(store.ci_rejection(&r, 7, "fresh-head").unwrap().is_some());

    let dir = tempdir().expect("tempdir");
    let store = ReviewStore::open_sqlite(dir.path()).expect("open sqlite");
    store
        .record_ci_rejection_at(&r, 7, "old-head", now - chrono::Duration::days(40))
        .expect("seed old");
    store
        .record_ci_rejection_at(&r, 7, "fresh-head", now - chrono::Duration::days(1))
        .expect("seed fresh");
    assert_eq!(
        prune_expired_ci_rejections(dir.path(), now, 30, true).expect("prune"),
        1
    );
    assert!(store.ci_rejection(&r, 7, "old-head").unwrap().is_none());
    assert!(store.ci_rejection(&r, 7, "fresh-head").unwrap().is_some());
}
