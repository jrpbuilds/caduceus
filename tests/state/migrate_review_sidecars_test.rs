//! Review sidecar import for `migrate-state --to-sqlite`.

use caduceus::migrate_to_sqlite::{
    migrate_to_sqlite, LockPolicy, ReviewMigrationCounts, SqliteMigrationOutcome,
};
use caduceus::store;
use std::fs;
use std::path::{Path, PathBuf};

fn state_dir() -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "sqlite-migrate-review-{}-{}",
        std::process::id(),
        n
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

// One queue entry, one state row, and one history row, in the
// sidecar envelope shapes the JSON backend writes. The history
// blob is a v1 result (the migrator copies blobs verbatim).
const REVIEW_QUEUE_JSON: &str = r#"{"version":1,"entries":{"owner/r#7@bbbb2222bbbb2222bbbb2222bbbb2222bbbb2222":{"target":{"repository":{"owner":"owner","repo":"r"},"pull_request":7,"head_sha":"bbbb2222bbbb2222bbbb2222bbbb2222bbbb2222","base_sha":"aaaa1111aaaa1111aaaa1111aaaa1111aaaa1111","base_ref":"main","merge_base":"aaaa1111aaaa1111aaaa1111aaaa1111aaaa1111"},"phase":"in_progress","attempts":0,"last_error":null,"last_run_id":"01M1WNERA0000000000000000000000","next_attempt_at":null,"queued_at":"2026-09-06T20:45:23.183251174Z","updated_at":"2026-09-06T20:45:23.197982244Z","review_generation":1,"blocked_source":null,"blocked_recovery_hint":null}}}"#;
const REVIEW_STATE_JSON: &str = r#"{"version":1,"states":{"owner/r#7":{"repository":{"owner":"owner","repo":"r"},"pull_request":7,"last_reviewed_head_sha":"bbbb2222bbbb2222bbbb2222bbbb2222bbbb2222","last_verdict":"pass","last_reviewed_at":"2026-09-06T20:45:23.222326356Z","sticky_comment_id":424242,"last_run_id":"01M1WNERA0000000000000000000000","review_generation":1,"publication_state":"published","publication_attempt_count":0,"next_publish_at":null,"last_publish_error":null}}}"#;
const REVIEW_HISTORY_JSON: &str = r#"{"version":1,"rows":[{"review_run_id":"01M1WNERA0000000000000000000000","repository":{"owner":"owner","repo":"r"},"pull_request":7,"head_sha":"bbbb2222bbbb2222bbbb2222bbbb2222bbbb2222","review_generation":1,"completed_at":"2026-09-06T20:45:23.216243359Z","result_json":"{\"review\":{\"findings\":[],\"summary\":\"Clean change; no findings.\",\"verdict\":\"pass\"},\"schema_version\":1,\"status\":\"success\"}"}]}"#;

fn copy_review_sidecars(dest: &Path) {
    for (name, body) in [
        ("review_queue.json", REVIEW_QUEUE_JSON),
        ("review_state.json", REVIEW_STATE_JSON),
        ("review_history.json", REVIEW_HISTORY_JSON),
    ] {
        fs::write(dest.join(name), body).unwrap_or_else(|e| {
            panic!("write {name}: {e}");
        });
    }
    fs::write(
        dest.join("review_ci_rejections.json"),
        r#"{"version":1,"rejections":[{"repository":{"owner":"owner","repo":"r"},"pull_request":7,"head_sha":"deadbeefdeadbeefdeadbeefdeadbeefdeadbeef"}]}"#,
    )
    .expect("write ci rejections");
}

fn count_table(conn: &rusqlite::Connection, table: &str) -> i64 {
    conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
        row.get(0)
    })
    .unwrap_or_else(|e| panic!("count {table}: {e}"))
}

#[test]
fn review_only_state_is_not_already_current() {
    let dir = state_dir();
    copy_review_sidecars(&dir);

    let report = migrate_to_sqlite(&dir, false, LockPolicy::Skip, None).expect("migrate");
    match report.outcome {
        SqliteMigrationOutcome::Migrated {
            review,
            skipped_review_tables,
        } => {
            assert_eq!(
                review,
                ReviewMigrationCounts {
                    queue: 1,
                    state: 1,
                    history: 1,
                    ci_rejections: 1,
                }
            );
            assert!(skipped_review_tables.is_empty());
        }
        other => panic!("expected Migrated, got {other:?}"),
    }

    let conn = store::open_in(&dir).expect("open");
    assert_eq!(count_table(&conn, "review_queue_entries"), 1);
    assert_eq!(count_table(&conn, "review_state"), 1);
    assert_eq!(count_table(&conn, "review_history"), 1);
    assert_eq!(count_table(&conn, "review_ci_rejections"), 1);
    let sha: String = conn
        .query_row(
            "SELECT head_sha FROM review_ci_rejections LIMIT 1",
            [],
            |row| row.get(0),
        )
        .expect("migrated sha");
    assert_eq!(sha, "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef");
    let store = caduceus::state::review::ReviewStore::open_sqlite(&dir).expect("sqlite store");
    let repo = caduceus::review::RepositoryId {
        owner: "owner".to_string(),
        repo: "r".to_string(),
    };
    let row = store
        .ci_rejection(&repo, 7, "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef")
        .expect("read migrated rejection")
        .expect("row");
    assert_eq!(row.recheck_count, 0);
    assert!(row.next_recheck_at.is_none());

    let head: String = conn
        .query_row(
            "SELECT last_reviewed_head_sha FROM review_state LIMIT 1",
            [],
            |row| row.get(0),
        )
        .expect("head sha");
    assert_eq!(head, "bbbb2222bbbb2222bbbb2222bbbb2222bbbb2222");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn dry_run_reports_review_counts_and_writes_nothing() {
    let dir = state_dir();
    copy_review_sidecars(&dir);

    let report = migrate_to_sqlite(&dir, true, LockPolicy::Skip, None).expect("dry run");
    match report.outcome {
        SqliteMigrationOutcome::DryRun { review } => {
            assert_eq!(review.total(), 4);
        }
        other => panic!("expected DryRun, got {other:?}"),
    }
    assert!(
        !dir.join(store::DB_FILENAME).exists(),
        "dry-run must not create state.db"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn second_run_skips_non_empty_review_tables() {
    let dir = state_dir();
    copy_review_sidecars(&dir);

    migrate_to_sqlite(&dir, false, LockPolicy::Skip, None).expect("first migrate");

    // Mutate SQLite so a wipe-and-reload would be observable, then re-run.
    {
        let conn = store::open_in(&dir).expect("open");
        conn.execute(
            "UPDATE review_state SET last_reviewed_head_sha = ?1",
            ["ffffffffffffffffffffffffffffffffffffffff"],
        )
        .expect("mutate");
    }

    let report = migrate_to_sqlite(&dir, false, LockPolicy::Skip, None).expect("second migrate");
    match report.outcome {
        SqliteMigrationOutcome::Migrated {
            review,
            skipped_review_tables,
            ..
        } => {
            assert_eq!(review.total(), 0, "no review rows should re-import");
            assert!(
                skipped_review_tables.contains(&"review_queue_entries".to_string())
                    && skipped_review_tables.contains(&"review_state".to_string())
                    && skipped_review_tables.contains(&"review_history".to_string())
                    && skipped_review_tables.contains(&"review_ci_rejections".to_string()),
                "expected all four tables skipped, got {skipped_review_tables:?}"
            );
        }
        other => panic!("expected Migrated with skips, got {other:?}"),
    }

    let conn = store::open_in(&dir).expect("reopen");
    let head: String = conn
        .query_row(
            "SELECT last_reviewed_head_sha FROM review_state LIMIT 1",
            [],
            |row| row.get(0),
        )
        .expect("head sha");
    assert_eq!(
        head, "ffffffffffffffffffffffffffffffffffffffff",
        "second migrate must not reload JSON over existing SQLite rows"
    );

    let _ = fs::remove_dir_all(&dir);
}
