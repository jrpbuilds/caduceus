//! Unit-level tests for the `migrate-state --to-sqlite` path.

use caduceus::migrate_to_sqlite::{
    full_vacuum, full_vacuum_with_busy_timeout_for_tests, migrate_to_sqlite,
    rebuild_incremental_vacuum, rebuild_incremental_vacuum_with_busy_timeout_for_tests, LockPolicy,
    SqliteMigrationOutcome, VacuumRebuildOutcome,
};
use caduceus::store;
use caduceus::DaemonLock;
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
        state_dir.join("state_meta.json"),
        r#"{"last_outcome":"idle_empty"}"#,
    )
    .unwrap();

    let report =
        migrate_to_sqlite(&state_dir, false, LockPolicy::Skip, None).expect("migrate with skip");
    assert!(
        matches!(report.outcome, SqliteMigrationOutcome::Migrated { .. }),
        "expected migrated outcome, got {report:?}"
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
    fs::write(dir.join("state_meta.json"), body).expect("write state_meta.json");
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
        "last_outcome": "idle_empty"
    })
    .to_string();
    write_state_json(&dir, &state_body);

    let report = migrate_to_sqlite(&dir, true, LockPolicy::Skip, None).expect("dry run");
    assert!(
        matches!(report.outcome, SqliteMigrationOutcome::DryRun { .. }),
        "expected dry-run outcome, got {report:?}"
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
        "last_outcome": "idle_empty",
        "last_http_status": 200
    })
    .to_string();
    write_state_json(&dir, &state_body);

    let report = migrate_to_sqlite(&dir, false, LockPolicy::Skip, None).expect("migrate");
    assert!(
        matches!(report.outcome, SqliteMigrationOutcome::Migrated { .. }),
        "expected migrated outcome, got {report:?}"
    );

    assert!(
        dir.join(store::DB_FILENAME).is_file(),
        "SQLite store must exist"
    );
    let conn = store::open_in(&dir).expect("open store");
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM state_meta", [], |row| row.get(0))
        .expect("count meta rows");
    assert!(
        count > 2,
        "full validated envelope must be persisted, got {count} rows"
    );
    drop(conn);

    // The migrated partial file must open through the strict
    // SQLite envelope reader (no defaults on decode).
    let meta = caduceus::meta::MetaStore::open_sqlite(&dir).expect("open migrated meta");
    let snapshot = meta.snapshot();
    assert_eq!(
        snapshot.last_outcome,
        Some(caduceus::meta::TickOutcome::IdleEmpty)
    );
    assert_eq!(snapshot.last_http_status, Some(200));
    assert_eq!(snapshot.version, caduceus::meta::META_VERSION);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn migrate_rolls_back_partial_import() -> Result<(), Box<dyn std::error::Error>> {
    use caduceus::config::Config;
    use caduceus::meta::MetaStore;

    let dir = tempdir("migration-rollback");
    let json = r#"{"last_http_status":201}"#;
    write_state_json(&dir, json);
    let config = dir.join("config.yaml");
    let original = serde_yaml::to_string(&serde_json::json!({
        "state_dir": dir, "state_backend": "json", "review": {}
    }))?;
    fs::write(&config, &original)?;
    let migrate = || migrate_to_sqlite(&dir, false, LockPolicy::Acquire, Some(&config));

    let uuid = MetaStore::open_sqlite(&dir)?.get_or_create_installation_uuid()?;
    // ABORT cancels only the second insert. The migrator must roll back the first.
    store::open_in(&dir)?.execute_batch(
        "CREATE TRIGGER fail_import BEFORE INSERT ON state_meta
         WHEN EXISTS (SELECT 1 FROM state_meta WHERE key != 'installation_uuid')
         BEGIN SELECT RAISE(ABORT, 'second insert blocked'); END;",
    )?;

    let err = migrate().expect_err("second metadata insert must fail");
    let caduceus::CaduceusError::StateCorrupt { path, message } = err else {
        panic!("unexpected migration failure: {err:?}");
    };
    assert_eq!(path, dir.join(store::DB_FILENAME));
    assert!(message.contains("second insert blocked"), "{message}");

    let conn = store::open_in(&dir)?;
    let rows = conn
        .prepare("SELECT key, value FROM state_meta")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<Vec<(String, String)>>>()?;
    assert_eq!(
        rows,
        [("installation_uuid".to_string(), uuid)],
        "partial import survived rollback"
    );
    assert_eq!(fs::read_to_string(dir.join("state_meta.json"))?, json);
    assert_eq!(fs::read_to_string(&config)?, original);

    conn.execute_batch("DROP TRIGGER fail_import")?;
    drop(conn);
    migrate().expect("retry after rollback");
    let imported = MetaStore::open_sqlite(&dir)?.snapshot();
    assert_eq!(imported.last_http_status, Some(201));
    assert_eq!(Config::load_from(&config)?.state_backend, "sqlite");
    Ok(())
}

#[test]
fn migrate_preserves_json_state_files() {
    let dir = state_dir();
    // A legacy queue `state.json` is an ignored fossil;
    // the migrator must still leave it untouched on disk.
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
    fs::write(dir.join("state.json"), &state_body).expect("write legacy state.json");
    write_state_json(&dir, r#"{"last_outcome":"idle_empty"}"#);

    migrate_to_sqlite(&dir, false, LockPolicy::Skip, None).expect("migrate");
    assert!(
        dir.join("state.json").is_file(),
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

/// Seed a default (auto_vacuum=NONE) store with two review-queue rows and
/// a churned review_history: 200 bulky rows inserted, all but the
/// first ten deleted and checkpointed, leaving a tail freelist.
fn seeded_sqlite_store() -> std::path::PathBuf {
    let dir = state_dir();
    let conn = store::open_in(&dir).expect("open store");
    for (key, phase, pr) in [
        ("owner/repo#1", "queued", 1_i64),
        ("owner/repo#2", "in_progress", 2_i64),
    ] {
        conn.execute(
            "INSERT INTO review_queue_entries
             (review_key, owner, repo, pull_request, head_sha, base_sha,
              base_ref, merge_base, phase, queued_at, updated_at)
             VALUES (?1, 'owner', 'repo', ?2, 'aaaa', 'bbbb', 'main', 'cccc', ?3,
                     '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            params![key, pr, phase],
        )
        .expect("seed review entry");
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
    assert!(
        rows_verified >= 12,
        "2 review queue + 10 history rows verified"
    );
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
            "SELECT phase FROM review_queue_entries WHERE review_key = 'owner/repo#1'",
            [],
            |row| row.get(0),
        )
        .expect("spot-check review queue row");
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

#[test]
fn rebuild_refuses_while_tick_connection_is_open() {
    // A live tick holds `scheduler.lock` and keeps the store open;
    // the rebuild must refuse rather than rename `state.db` under
    // that connection (the tick would keep writing the old inode).
    let dir = seeded_sqlite_store();
    let _leader = caduceus::scheduler::LeaderToken::try_acquire(&dir)
        .expect("acquire leadership")
        .expect("no one else holds leadership");
    let tick_conn = store::open_in(&dir).expect("tick-equivalent connection opens");

    let err = rebuild_incremental_vacuum(&dir, false)
        .expect_err("rebuild must refuse while a tick-equivalent connection is open");
    let msg = format!("{err:?}");
    assert!(msg.contains("scheduler.lock"), "got: {msg}");

    // The live path still names the seeded store with its rows.
    assert!(dir.join(store::DB_FILENAME).is_file());
    let history_count: i64 = tick_conn
        .query_row("SELECT COUNT(*) FROM review_history", [], |row| row.get(0))
        .expect("count history rows on the tick connection");
    assert_eq!(history_count, 10);
    drop(tick_conn);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rebuild_backup_preserves_prior_rows_at_backup_path() {
    let dir = seeded_sqlite_store();
    let report = rebuild_incremental_vacuum(&dir, false).expect("rebuild");
    let VacuumRebuildOutcome::Rebuilt { backup_path, .. } = report.outcome else {
        panic!("expected Rebuilt, got {:?}", report.outcome);
    };
    // The backup is a readable copy of the prior store, so a
    // post-install mismatch can be detected against it and an
    // operator can roll back to it.
    let conn = rusqlite::Connection::open(&backup_path).expect("open backup store");
    let history_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM review_history", [], |row| row.get(0))
        .expect("count backup history rows");
    assert_eq!(history_count, 10);
    drop(conn);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rebuild_refuses_while_loop_lock_held() {
    // A `run --loop` process holds loop.lock between iterations
    // (tick lock dropped, store connections still open), so the
    // rebuild must refuse even with no tick running.
    let dir = seeded_sqlite_store();
    let _loop = caduceus::state::LoopLock::try_acquire(&dir)
        .expect("acquire loop lock")
        .expect("no one else holds loop lock");

    let err = rebuild_incremental_vacuum(&dir, false)
        .expect_err("rebuild must refuse while loop.lock is held");
    let msg = format!("{err:?}");
    assert!(msg.contains("loop.lock"), "got: {msg}");

    let report = store::store_report(&dir).expect("report after refusal");
    assert_eq!(report.auto_vacuum_mode, "none", "store untouched");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rebuild_refuses_when_wal_checkpoint_is_busy() {
    // A reader holding a WAL snapshot blocks TRUNCATE; the
    // rebuild hard-links only state.db and unlinks -wal, so it
    // must refuse instead of stranding uncheckpointed frames.
    let dir = seeded_sqlite_store();
    let reader = store::open_in(&dir).expect("reader conn");
    reader.execute_batch("BEGIN;").expect("reader txn");
    let seen: i64 = reader
        .query_row("SELECT COUNT(*) FROM review_history", [], |row| row.get(0))
        .expect("reader snapshot");
    assert_eq!(seen, 10);

    let writer = store::open_in(&dir).expect("writer conn");
    writer
        .execute(
            "INSERT INTO review_history
             (review_run_id, owner, repo, pull_request, head_sha,
              review_generation, completed_at, result_json)
             VALUES ('hist-busy', 'owner', 'r', 42, ?1, 1, '2026-01-01T00:00:00Z', '{}')",
            params!["a".repeat(40)],
        )
        .expect("writer row lands in WAL");

    let err = rebuild_incremental_vacuum_with_busy_timeout_for_tests(&dir, false, 50)
        .expect_err("rebuild must refuse while WAL truncation is busy");
    let msg = format!("{err:?}");
    assert!(msg.contains("WAL checkpoint incomplete"), "got: {msg}");

    assert!(
        dir.join(store::DB_FILENAME).is_file(),
        "live store untouched"
    );
    drop(writer);
    reader.execute_batch("ROLLBACK;").expect("reader rollback");
    drop(reader);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn migrate_rejects_unvalidated_state_meta_without_flipping_backend() {
    // Unknown keys, wrong envelope versions, and non-object
    // metadata must reject before any SQLite store is created.
    for body in [
        r#"{"bogus_key":1}"#,
        r#"{"version":99}"#,
        r#"["not","an","object"]"#,
        r#"{"last_outcome":123}"#,
        // Legacy pre-split outcome name: rejected, never imported
        // into a store the strict envelope reader cannot decode.
        r#"{"last_outcome":"idle"}"#,
    ] {
        let dir = state_dir();
        write_state_json(&dir, body);
        let err = migrate_to_sqlite(&dir, false, LockPolicy::Skip, None)
            .expect_err("invalid state_meta must reject migration");
        assert!(
            format!("{err:?}").contains("state_meta") || format!("{err:?}").contains("metadata"),
            "error must name the metadata problem, got: {err:?}"
        );
        assert!(
            !dir.join(store::DB_FILENAME).exists(),
            "rejected migration must not create the SQLite store for body {body}"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}

#[test]
fn migrate_refuses_while_meta_lock_held() {
    use fs2::FileExt;
    let dir = state_dir();
    write_state_json(&dir, r#"{"last_outcome":"idle_empty"}"#);
    let lock_path = dir.join("state_meta.json.lock");
    let lock_file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .expect("open meta lock file");
    lock_file.lock_exclusive().expect("hold meta lock");

    let err = migrate_to_sqlite(&dir, false, LockPolicy::Acquire, None)
        .expect_err("migration must refuse while the meta writer lock is held");
    assert!(
        format!("{err:?}").contains("state_meta.json.lock"),
        "got: {err:?}"
    );
    lock_file.unlock().expect("release meta lock");
    let _ = fs::remove_dir_all(&dir);
}

fn hold_wal_reader(dir: &Path) -> (rusqlite::Connection, rusqlite::Connection) {
    let reader = store::open_in(dir).expect("reader conn");
    reader.execute_batch("BEGIN;").expect("reader txn");
    let seen: i64 = reader
        .query_row("SELECT COUNT(*) FROM review_history", [], |row| row.get(0))
        .expect("reader snapshot");
    assert_eq!(seen, 10);
    let writer = store::open_in(dir).expect("writer conn");
    writer
        .execute(
            "INSERT INTO review_history
             (review_run_id, owner, repo, pull_request, head_sha,
              review_generation, completed_at, result_json)
             VALUES ('hist-busy', 'owner', 'r', 42, ?1, 1, '2026-01-01T00:00:00Z', '{}')",
            params!["a".repeat(40)],
        )
        .expect("writer row lands in WAL");
    (reader, writer)
}

#[test]
fn full_vacuum_refuses_when_wal_checkpoint_is_busy() {
    let dir = seeded_sqlite_store();
    let (reader, writer) = hold_wal_reader(&dir);

    let err = full_vacuum_with_busy_timeout_for_tests(&dir, false, 50)
        .expect_err("full vacuum must refuse on busy WAL");
    assert!(
        format!("{err:?}").contains("WAL checkpoint incomplete"),
        "got: {err:?}"
    );

    drop(writer);
    reader.execute_batch("ROLLBACK;").expect("reader rollback");
    drop(reader);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn vacuum_dry_runs_refuse_while_loop_lock_held() {
    let dir = seeded_sqlite_store();
    let _loop = caduceus::state::LoopLock::try_acquire(&dir)
        .expect("acquire loop lock")
        .expect("no one else holds loop lock");

    let rebuild_err = rebuild_incremental_vacuum(&dir, true)
        .expect_err("rebuild dry-run must refuse under loop.lock");
    assert!(
        format!("{rebuild_err:?}").contains("loop.lock"),
        "got: {rebuild_err:?}"
    );
    let vacuum_err =
        full_vacuum(&dir, true).expect_err("full vacuum dry-run must refuse under loop.lock");
    assert!(
        format!("{vacuum_err:?}").contains("loop.lock"),
        "got: {vacuum_err:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn migrate_dry_run_refuses_while_meta_lock_held() {
    use fs2::FileExt;
    let dir = state_dir();
    write_state_json(&dir, r#"{"last_outcome":"idle_empty"}"#);
    let lock_file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("state_meta.json.lock"))
        .expect("open meta lock file");
    lock_file.lock_exclusive().expect("hold meta lock");

    let err = migrate_to_sqlite(&dir, true, LockPolicy::Acquire, None)
        .expect_err("dry-run migration must refuse while the meta lock is held");
    assert!(
        format!("{err:?}").contains("state_meta.json.lock"),
        "got: {err:?}"
    );
    lock_file.unlock().expect("release meta lock");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn migrate_dry_run_refuses_while_loop_lock_held() {
    let dir = state_dir();
    write_state_json(&dir, r#"{"last_outcome":"idle_empty"}"#);
    let _loop = caduceus::state::LoopLock::try_acquire(&dir)
        .expect("acquire loop lock")
        .expect("no one else holds loop lock");

    let err = migrate_to_sqlite(&dir, true, LockPolicy::Acquire, None)
        .expect_err("dry-run migration must refuse while loop.lock is held");
    assert!(format!("{err:?}").contains("loop.lock"), "got: {err:?}");
    let _ = fs::remove_dir_all(&dir);
}
