//! Unit-level tests for the `migrate-state --to-sqlite` path.

use caduceus::migrate_to_sqlite::{
    full_vacuum, migrate_to_sqlite, rebuild_incremental_vacuum, LockPolicy, SqliteMigrationOutcome,
    VacuumRebuildOutcome,
};
use caduceus::queue::DaemonLock;
use caduceus::queue::STATE_FILENAME;
use caduceus::store;
use rusqlite::params;
#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::tempdir;
use std::fs;
use std::path::Path;
use std::thread;

#[test]
fn migrate_with_acquire_rejects_concurrent_daemon_lock() {
    let dir = tempdir("lock-race");
    let state_dir = dir.join("state");
    fs::create_dir_all(&state_dir).unwrap();
    fs::write(
        state_dir.join("state.json"),
        r#"{"version":1,"entries":{"owner/repo#1":{"phase":"queued","ticket_type":"code","attempts":0,"queued_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z"}}}"#,
    )
    .unwrap();

    // Hold the daemon lock from the test thread.
    let _lock = DaemonLock::try_acquire(&state_dir)
        .expect("acquire")
        .expect("no one else holds lock");

    // Migration in another thread must be rejected at the lock.
    let state_dir_for_thread = state_dir.clone();
    let handle = thread::spawn(move || {
        migrate_to_sqlite(&state_dir_for_thread, false, LockPolicy::Acquire, None)
    });

    // The migration should return quickly with a lock-contention error.
    let result = handle
        .join()
        .expect("thread did not panic")
        .expect_err("migration must fail when lock is held");
    let msg = format!("{result:?}");
    assert!(msg.contains("another tick holds daemon.lock"), "got: {msg}");
}

#[test]
fn migrate_skip_does_not_need_lock_and_succeeds() {
    let dir = tempdir("lock-skip");
    let state_dir = dir.join("state");
    fs::create_dir_all(&state_dir).unwrap();
    fs::write(
        state_dir.join("state.json"),
        r#"{"version":1,"entries":{"owner/repo#1":{"phase":"queued","ticket_type":"code","attempts":0,"queued_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z"}}}"#,
    )
    .unwrap();

    let report =
        migrate_to_sqlite(&state_dir, false, LockPolicy::Skip, None).expect("migrate with skip");
    assert!(
        matches!(
            report.outcome,
            SqliteMigrationOutcome::Migrated { entries: 1, .. }
        ),
        "expected migrated one entry, got {report:?}"
    );
}

fn state_dir() -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir =
        std::env::temp_dir().join(format!("sqlite-migrate-test-{}-{}", std::process::id(), n));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_state_json(dir: &Path, body: &str) {
    fs::write(dir.join(STATE_FILENAME), body).expect("write state.json");
}

#[test]
fn migrate_empty_state_is_already_current() {
    let dir = state_dir();
    let report =
        migrate_to_sqlite(&dir, false, LockPolicy::Skip, None).expect("migrate empty state");
    assert_eq!(report.outcome, SqliteMigrationOutcome::AlreadyCurrent);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn migrate_dry_run_reports_count() {
    let dir = state_dir();
    let state_body = serde_json::json!({
        "version": 1,
        "entries": {
            "owner/repo#1": {
                "phase": "queued", "ticket_type": "code", "attempts": 0,
                "queued_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z"
            }
        }
    })
    .to_string();
    write_state_json(&dir, &state_body);

    let report = migrate_to_sqlite(&dir, true, LockPolicy::Skip, None).expect("dry run");
    assert!(
        matches!(
            report.outcome,
            SqliteMigrationOutcome::DryRun {
                would_migrate: 1,
                ..
            }
        ),
        "expected dry-run of one entry, got {report:?}"
    );
    assert!(
        !dir.join(store::DB_FILENAME).exists(),
        "SQLite store must not exist after dry run"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn migrate_populated_state_creates_sqlite_store() {
    let dir = state_dir();
    let state_body = serde_json::json!({
        "version": 1,
        "entries": {
            "owner/repo#1": {
                "phase": "queued", "ticket_type": "code", "attempts": 0,
                "queued_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z"
            },
            "owner/repo#2": {
                "phase": "in_progress", "ticket_type": "investigation", "attempts": 1,
                "last_error": "timeout",
                "queued_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-02T00:00:00Z"
            }
        }
    })
    .to_string();
    write_state_json(&dir, &state_body);

    let report = migrate_to_sqlite(&dir, false, LockPolicy::Skip, None).expect("migrate");
    assert!(
        matches!(
            report.outcome,
            SqliteMigrationOutcome::Migrated { entries: 2, .. }
        ),
        "expected migrated two entries, got {report:?}"
    );

    assert!(
        dir.join(store::DB_FILENAME).is_file(),
        "SQLite store must exist"
    );
    let conn = store::open_in(&dir).expect("open store");
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM queue_entries", [], |row| row.get(0))
        .expect("count entries");
    assert_eq!(count, 2, "must have 2 queue entries in SQLite");

    let phase: String = conn
        .query_row(
            "SELECT phase FROM queue_entries WHERE issue_key = ?1",
            params!["owner/repo#1"],
            |row| row.get(0),
        )
        .expect("read phase");
    assert_eq!(phase, "queued");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn migrate_preserves_json_state_files() {
    let dir = state_dir();
    let state_body = serde_json::json!({
        "version": 1,
        "entries": {
            "owner/repo#1": {
                "phase": "queued", "ticket_type": "code", "attempts": 0,
                "queued_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z"
            }
        }
    })
    .to_string();
    write_state_json(&dir, &state_body);

    migrate_to_sqlite(&dir, false, LockPolicy::Skip, None).expect("migrate");
    assert!(
        dir.join(STATE_FILENAME).is_file(),
        "JSON state must be preserved as backup"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn migrate_when_already_current_is_noop() {
    let dir = state_dir();
    let report = migrate_to_sqlite(&dir, false, LockPolicy::Skip, None).expect("migrate empty");
    assert_eq!(report.outcome, SqliteMigrationOutcome::AlreadyCurrent);
    let _ = fs::remove_dir_all(&dir);
}

/// Seed a default (auto_vacuum=NONE) store with two queue rows and
/// a churned review_history: 200 bulky rows inserted, all but the
/// first ten deleted and checkpointed, leaving a tail freelist.
fn seeded_sqlite_store() -> std::path::PathBuf {
    let dir = state_dir();
    let conn = store::open_in(&dir).expect("open store");
    for (key, phase) in [("owner/repo#1", "queued"), ("owner/repo#2", "in_progress")] {
        conn.execute(
            "INSERT INTO queue_entries
             (issue_key, phase, ticket_type, queued_at, updated_at)
             VALUES (?1, ?2, 'code', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            params![key, phase],
        )
        .expect("seed queue entry");
    }
    let payload = "y".repeat(8192);
    let sha = "a".repeat(40);
    for i in 0..200 {
        conn.execute(
            "INSERT INTO review_history
             (review_run_id, owner, repo, pull_request, head_sha,
              review_generation, completed_at, result_json)
             VALUES (?1, 'owner', 'r', 42, ?2, 1, '2026-01-01T00:00:00Z', ?3)",
            params![format!("hist-{i}"), sha, payload],
        )
        .expect("seed history row");
    }
    conn.execute_batch("DELETE FROM review_history WHERE rowid > 10;")
        .expect("delete tail history rows");
    drop(conn);
    store::checkpoint_wal(&dir).expect("checkpoint churn");
    dir
}

#[test]
fn rebuild_retrofits_incremental_vacuum_and_preserves_rows() {
    let dir = seeded_sqlite_store();
    let before = store::store_report(&dir).expect("report before");
    assert_eq!(before.auto_vacuum_mode, "none");
    assert!(before.freelist_pages > 0, "fixture needs a freelist");

    let report = rebuild_incremental_vacuum(&dir, false).expect("rebuild");
    let VacuumRebuildOutcome::Rebuilt {
        rows_verified,
        bytes_before,
        bytes_after,
        backup_path,
    } = report.outcome
    else {
        panic!("expected Rebuilt, got {:?}", report.outcome);
    };
    assert!(rows_verified >= 12, "2 queue + 10 history rows verified");
    assert!(bytes_before > 0 && bytes_after > 0);
    assert!(
        bytes_after < bytes_before,
        "rebuilt file must drop the freelist: {bytes_before} -> {bytes_after}"
    );
    let backup_name = backup_path
        .file_name()
        .expect("backup name")
        .to_string_lossy();
    assert!(
        backup_name.starts_with("state.db.backup-"),
        "prior database must use the never-pruned backup class, got {backup_name}"
    );
    assert!(
        backup_path.is_file(),
        "prior database preserved for rollback"
    );

    let after = store::store_report(&dir).expect("report after");
    assert_eq!(after.auto_vacuum_mode, "incremental");
    assert_eq!(
        after.freelist_pages, 0,
        "VACUUM INTO output has no freelist"
    );
    assert!(after.quick_check_ok);

    let conn = store::open_in(&dir).expect("reopen rebuilt store");
    let phase: String = conn
        .query_row(
            "SELECT phase FROM queue_entries WHERE issue_key = 'owner/repo#1'",
            [],
            |row| row.get(0),
        )
        .expect("spot-check queue row");
    assert_eq!(phase, "queued");
    let history_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM review_history", [], |row| row.get(0))
        .expect("count history rows");
    assert_eq!(history_count, 10, "history rows preserved across rebuild");

    // A second rebuild is a no-op.
    let again = rebuild_incremental_vacuum(&dir, false).expect("second rebuild");
    assert!(
        matches!(
            again.outcome,
            VacuumRebuildOutcome::AlreadyIncremental { .. }
        ),
        "expected AlreadyIncremental, got {:?}",
        again.outcome
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rebuild_dry_run_changes_nothing() {
    let dir = seeded_sqlite_store();

    let report = rebuild_incremental_vacuum(&dir, true).expect("dry-run rebuild");
    assert_eq!(
        report.outcome,
        VacuumRebuildOutcome::DryRun {
            auto_vacuum_mode: "none".to_string()
        }
    );

    let after = store::store_report(&dir).expect("report after dry-run");
    assert_eq!(after.auto_vacuum_mode, "none");
    let backup_exists = fs::read_dir(&dir)
        .expect("list state dir")
        .flatten()
        .any(|e| e.file_name().to_string_lossy().contains("backup-"));
    assert!(!backup_exists, "dry-run must not create a backup");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rebuild_refuses_while_daemon_lock_held() {
    let dir = seeded_sqlite_store();
    let _lock = DaemonLock::try_acquire(&dir)
        .expect("acquire")
        .expect("no one else holds lock");

    let err = rebuild_incremental_vacuum(&dir, false)
        .expect_err("rebuild must refuse under a held daemon lock");
    let msg = format!("{err:?}");
    assert!(msg.contains("daemon.lock"), "got: {msg}");

    let report = store::store_report(&dir).expect("report after refusal");
    assert_eq!(report.auto_vacuum_mode, "none", "store untouched");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rebuild_without_store_is_an_error() {
    let dir = state_dir();
    let err = rebuild_incremental_vacuum(&dir, false).expect_err("rebuild needs an existing store");
    assert!(
        format!("{err:?}").contains("no SQLite store"),
        "got: {err:?}"
    );
    assert!(
        !dir.join(store::DB_FILENAME).exists(),
        "failed rebuild must not create a store"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn full_vacuum_reclaims_freelist_on_none_mode_store() {
    let dir = seeded_sqlite_store();
    let before = store::store_report(&dir).expect("report before");
    assert!(before.freelist_pages > 0);

    let dry = full_vacuum(&dir, true).expect("dry-run full vacuum");
    assert!(dry.dry_run);
    assert_eq!(dry.bytes_after, dry.bytes_before);
    assert_eq!(dry.freelist_pages_after, dry.freelist_pages_before);

    let report = full_vacuum(&dir, false).expect("full vacuum");
    assert!(!report.dry_run);
    assert!(
        report.bytes_after < report.bytes_before,
        "full VACUUM must shrink the file: {} -> {}",
        report.bytes_before,
        report.bytes_after
    );
    assert_eq!(report.freelist_pages_after, 0);

    let conn = store::open_in(&dir).expect("reopen store");
    let history_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM review_history", [], |row| row.get(0))
        .expect("count history rows");
    assert_eq!(history_count, 10, "rows preserved across full VACUUM");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn full_vacuum_refuses_while_daemon_lock_held() {
    let dir = seeded_sqlite_store();
    let _lock = DaemonLock::try_acquire(&dir)
        .expect("acquire")
        .expect("no one else holds lock");

    let err =
        full_vacuum(&dir, false).expect_err("full vacuum must refuse under a held daemon lock");
    let msg = format!("{err:?}");
    assert!(msg.contains("daemon.lock"), "got: {msg}");

    let report = store::store_report(&dir).expect("report after refusal");
    assert!(
        report.freelist_pages > 0,
        "store must be untouched by the refused vacuum"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rebuild_refuses_while_leadership_held() {
    // A live tick holds the scheduler leadership lock for its
    // whole run while taking daemon.lock only briefly, so the
    // rebuild must refuse on the leadership lock too — otherwise
    // the file swap could strand an in-flight tick on the
    // renamed inode.
    let dir = seeded_sqlite_store();
    let _leader = caduceus::scheduler::LeaderToken::try_acquire(&dir)
        .expect("acquire leadership")
        .expect("no one else holds leadership");

    let err = rebuild_incremental_vacuum(&dir, false)
        .expect_err("rebuild must refuse while leadership is held");
    let msg = format!("{err:?}");
    assert!(msg.contains("scheduler.lock"), "got: {msg}");

    let report = store::store_report(&dir).expect("report after refusal");
    assert_eq!(report.auto_vacuum_mode, "none", "store untouched");
    let _ = fs::remove_dir_all(&dir);
}
