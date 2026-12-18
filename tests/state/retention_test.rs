//! Unit tests for backup retention and state compaction.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use caduceus::retention::{
    prune_backups, prune_oci_run_dirs, prune_quarantine_markers, prune_run_artifacts,
};
use caduceus::state::oci_run::{ContainerRunRow, OciLifecycleState, OciRunDao};

fn set_mtime(path: &Path, when: SystemTime) {
    File::open(path)
        .expect("open for mtime")
        .set_modified(when)
        .expect("set mtime");
}

fn days_ago(days: u64) -> SystemTime {
    SystemTime::now() - Duration::from_secs(days.saturating_mul(86_400))
}

fn dir() -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let d = std::env::temp_dir().join(format!("retention-test-{}-{}", std::process::id(), n));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn prune_removes_old_backups() {
    let d = dir();

    // Create a backup file with an old timestamp.
    let old_backup = d.join("state.json.bak-1000000");
    fs::write(&old_backup, b"old").unwrap();
    // Set its modified time to 30 days ago.
    set_mtime(&old_backup, days_ago(30));

    // Create a recent backup (within retention window).
    let recent_backup = d.join("state.json.bak-9999999999");
    fs::write(&recent_backup, b"recent").unwrap();

    let count = prune_backups(&d, 7).expect("prune");
    assert_eq!(count, 1, "only old backup should be pruned");

    assert!(!old_backup.exists(), "old backup must be removed");
    assert!(recent_backup.exists(), "recent backup must be kept");

    let _ = fs::remove_dir_all(&d);
}

#[test]
fn prune_preserves_active_state() {
    let d = dir();

    // Active state files must never be pruned.
    fs::write(d.join("state.json"), b"active").unwrap();
    fs::write(d.join("state.db"), b"active").unwrap();
    fs::write(d.join("state_meta.json"), b"active").unwrap();

    let count = prune_backups(&d, 7).expect("prune");
    assert_eq!(count, 0, "no backup files to prune");

    let _ = fs::remove_dir_all(&d);
}

#[test]
fn prune_preserves_untimed_corrupt_marker() {
    let d = dir();

    // An untimed corruption marker (no timestamp) must be preserved.
    fs::write(d.join("state.json.corrupt"), b"marker").unwrap();
    // But a timed one can be pruned.
    let old = d.join("state.db.corrupt-1000000");
    fs::write(&old, b"old").unwrap();
    set_mtime(&old, days_ago(30));

    let count = prune_backups(&d, 7).expect("prune");
    assert_eq!(count, 1, "only timed corrupt archive should be pruned");

    assert!(
        d.join("state.json.corrupt").exists(),
        "untimed marker must be kept"
    );

    let _ = fs::remove_dir_all(&d);
}

#[test]
fn prune_empty_dir_returns_zero() {
    let d = dir();
    let count = prune_backups(&d, 7).expect("prune empty");
    assert_eq!(count, 0);
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn prune_removes_meta_corrupt_archive() {
    let d = dir();

    // The meta quarantine writer (src/state/meta.rs:759) produces
    // `state_meta.json.corrupt-<ts>`; the old prefix list never
    // matched it.
    let old = d.join("state_meta.json.corrupt-1000000");
    fs::write(&old, b"old").unwrap();
    set_mtime(&old, days_ago(30));

    let count = prune_backups(&d, 7).expect("prune");
    assert_eq!(count, 1, "meta corrupt archive must be pruned");
    assert!(!old.exists(), "meta corrupt archive must be removed");

    let _ = fs::remove_dir_all(&d);
}

#[test]
fn prune_ignores_state_db_bak_prefix() {
    let d = dir();

    // `state.db.bak-<ts>` has no writer in repo history; operators'
    // manual backups follow the wiki's `.backup-*` convention, which
    // the daemon must never match. The phantom prefix is removed.
    let old = d.join("state.db.bak-1000000");
    fs::write(&old, b"old").unwrap();
    set_mtime(&old, days_ago(30));

    let count = prune_backups(&d, 7).expect("prune");
    assert_eq!(count, 0, "state.db.bak- must no longer be matched");
    assert!(old.exists(), "state.db.bak- must survive the sweep");

    let _ = fs::remove_dir_all(&d);
}

#[test]
fn prune_huge_window_does_not_overflow() {
    let d = dir();

    // A huge retention window must never crash the sweep (the old
    // `retention_days * 86400` overflowed the multiply, and the
    // plain `SystemTime` subtraction panicked). With the fix, a
    // window larger than history prunes nothing.
    let fresh = d.join("state.json.bak-1000000");
    fs::write(&fresh, b"fresh").unwrap();
    let old = d.join("state.json.bak-999999");
    fs::write(&old, b"old").unwrap();
    set_mtime(&old, days_ago(30));

    let count = prune_backups(&d, u64::MAX).expect("prune");
    assert_eq!(count, 0, "huge window must prune nothing");
    assert!(
        fresh.exists() && old.exists(),
        "nothing removed on u64::MAX window"
    );

    let _ = fs::remove_dir_all(&d);
}

fn runs_dir(d: &std::path::Path) -> std::path::PathBuf {
    let r = d.join("runs");
    fs::create_dir_all(&r).unwrap();
    r
}

fn backdate(path: &Path, days: u64) {
    set_mtime(path, days_ago(days));
}

#[test]
fn run_sweep_prunes_old_artifacts_of_all_classes() {
    let d = dir();
    let runs = runs_dir(&d);

    let log = runs.join("old-run.log");
    fs::write(&log, b"old transcript").unwrap();
    backdate(&log, 31);
    let result = runs.join("old-run.result.json");
    fs::write(&result, b"{}").unwrap();
    backdate(&result, 31);
    let preview = runs.join("old-run.preview.json");
    fs::write(&preview, b"{}").unwrap();
    backdate(&preview, 31);
    let dry = runs.join("old-run.dry-run.md");
    fs::write(&dry, b"# old").unwrap();
    backdate(&dry, 31);
    let fresh_log = runs.join("new-run.log");
    fs::write(&fresh_log, b"fresh").unwrap();

    let count = prune_run_artifacts(&d, 7).expect("sweep");
    assert_eq!(count, 4, "one pruned file per artifact class");
    assert!(!log.exists() && !result.exists() && !preview.exists() && !dry.exists());
    assert!(fresh_log.exists(), "fresh transcript must survive");

    let _ = fs::remove_dir_all(&d);
}

#[test]
fn run_sweep_never_prunes_fresh_heartbeat_of_run_with_old_files() {
    let d = dir();
    let runs = runs_dir(&d);

    // The issue's safety pin: the run's OTHER files are old, but
    // the heartbeat is fresh (mtime now) — the in-flight signal
    // gc.rs:319 reads. The heartbeat must survive even though the
    // old log and result are pruned.
    let log = runs.join("live-run.log");
    fs::write(&log, b"old-looking transcript").unwrap();
    backdate(&log, 31);
    let result = runs.join("live-run.result.json");
    fs::write(&result, b"{}").unwrap();
    backdate(&result, 31);
    let heartbeat = runs.join("live-run.heartbeat");
    fs::write(&heartbeat, b"{\"version\":2}").unwrap();

    let count = prune_run_artifacts(&d, 7).expect("sweep");
    assert_eq!(count, 2, "only the old log and result go");
    assert!(heartbeat.exists(), "fresh heartbeat must NEVER be pruned");

    let _ = fs::remove_dir_all(&d);
}

#[test]
fn run_sweep_prunes_stale_heartbeat() {
    let d = dir();
    let runs = runs_dir(&d);

    // A heartbeat older than the GC freshness cutoff is inert for
    // gc.rs (it skips stale heartbeats), so the sweep may retire it.
    let heartbeat = runs.join("dead-run.heartbeat");
    fs::write(&heartbeat, b"{\"version\":2}").unwrap();
    backdate(&heartbeat, 31);

    let count = prune_run_artifacts(&d, 7).expect("sweep");
    assert_eq!(count, 1, "stale heartbeat is pruned");
    assert!(!heartbeat.exists());

    let _ = fs::remove_dir_all(&d);
}

#[test]
fn run_sweep_preserves_foreign_files_dirs_symlinks_and_tmps() {
    let d = dir();
    let runs = runs_dir(&d);

    let notes = runs.join("notes.txt");
    fs::write(&notes, b"operator notes").unwrap();
    backdate(&notes, 31);
    let dir_named_log = runs.join("weird.log");
    fs::create_dir_all(&dir_named_log).unwrap();
    let link = runs.join("link.log");
    std::os::unix::fs::symlink("does-not-exist", &link).unwrap();
    let tmp = runs.join(".crashed-run.log.tmp.123.999");
    fs::write(&tmp, b"partial").unwrap();
    backdate(&tmp, 31);
    let old_log = runs.join("plain-run.log");
    fs::write(&old_log, b"old").unwrap();
    backdate(&old_log, 31);

    let count = prune_run_artifacts(&d, 7).expect("sweep");
    assert_eq!(count, 1, "only the real transcript goes");
    assert!(notes.exists(), "foreign files are never touched");
    assert!(dir_named_log.is_dir(), "directories are never touched");
    assert!(
        link.symlink_metadata().is_ok(),
        "symlinks are never removed"
    );
    assert!(tmp.exists(), "atomic-write temporaries are left alone");
    assert!(!old_log.exists());

    let _ = fs::remove_dir_all(&d);
}

#[test]
fn run_sweep_huge_window_prunes_nothing() {
    let d = dir();
    let runs = runs_dir(&d);

    let old = runs.join("ancient-run.log");
    fs::write(&old, b"old").unwrap();
    backdate(&old, 31);

    let count = prune_run_artifacts(&d, u64::MAX).expect("sweep");
    assert_eq!(count, 0, "window past the epoch prunes nothing");
    assert!(old.exists());

    let _ = fs::remove_dir_all(&d);
}

#[test]
fn run_sweep_zero_window_still_spares_fresh_files() {
    let d = dir();
    let runs = runs_dir(&d);

    // The guard pin, independent of the window: config validation
    // forbids run_retention_days == 0, but the function must be
    // safe anyway. A zero window makes cutoff == now, which would
    // prune EVERYTHING older than the call instant — only the
    // 1-hour freshness floor stands between a just-written
    // heartbeat and deletion. This test fails if the guard is
    // removed (mirrors the bug class the issue calls out).
    let heartbeat = runs.join("guard-run.heartbeat");
    fs::write(&heartbeat, b"{\"version\":2}").unwrap();
    let old_log = runs.join("guard-run.log");
    fs::write(&old_log, b"old").unwrap();
    backdate(&old_log, 31);

    let count = prune_run_artifacts(&d, 0).expect("sweep");
    assert_eq!(count, 1, "only the old transcript goes");
    assert!(heartbeat.exists(), "fresh heartbeat survives a zero window");

    let _ = fs::remove_dir_all(&d);
}

fn empty_oci_dao() -> OciRunDao {
    let conn = rusqlite::Connection::open_in_memory().expect("in-memory db");
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS oci_runs (
  run_id  TEXT PRIMARY KEY,
  container_id  TEXT,
  state  TEXT NOT NULL,
  engine  TEXT NOT NULL,
  created_at  TEXT NOT NULL,
  updated_at  TEXT NOT NULL,
  daemon_id  TEXT NOT NULL,
  issue_id  TEXT NOT NULL,
  worker_command_sha256 TEXT NOT NULL
  );
  CREATE INDEX IF NOT EXISTS idx_oci_runs_container_id ON oci_runs(container_id);
  CREATE INDEX IF NOT EXISTS idx_oci_runs_daemon_id ON oci_runs(daemon_id);
  CREATE INDEX IF NOT EXISTS idx_oci_runs_state ON oci_runs(state);",
    )
    .expect("create oci_runs table");
    OciRunDao::new(conn)
}

fn oci_runs_dir(d: &Path) -> PathBuf {
    let r = d.join("oci-runs");
    fs::create_dir_all(&r).unwrap();
    r
}

fn seed_oci_run_dir(oci_runs: &Path, run_id: &str) -> PathBuf {
    let run_dir = oci_runs.join(run_id);
    fs::create_dir_all(run_dir.join("output")).unwrap();
    fs::write(run_dir.join("engine.log"), b"old engine log").unwrap();
    fs::write(
        run_dir.join("git-shadow"),
        b"gitdir: /caduceus-git-shadow/unavailable\n",
    )
    .unwrap();
    run_dir
}

fn backdate_tree(path: &Path, days: u64) {
    // Depth-first so file mtimes are set after the walk creates them;
    // then backdate every entry including the root.
    let mut stack = vec![path.to_path_buf()];
    let mut visited = Vec::new();
    while let Some(p) = stack.pop() {
        visited.push(p.clone());
        if p.is_dir() {
            if let Ok(entries) = fs::read_dir(&p) {
                for entry in entries.flatten() {
                    stack.push(entry.path());
                }
            }
        }
    }
    for p in visited {
        backdate(&p, days);
    }
}

fn sample_oci_row(run_id: &str, state: OciLifecycleState) -> ContainerRunRow {
    ContainerRunRow {
        run_id: run_id.to_string(),
        container_id: Some("ctr-abc123".to_string()),
        state,
        engine: "docker".to_string(),
        created_at: "2026-07-21T00:00:00Z".to_string(),
        updated_at: "2026-07-21T00:00:00Z".to_string(),
        daemon_id: "daemon-01".to_string(),
        issue_id: "owner/repo#1".to_string(),
        worker_command_sha256: "abcdef".to_string(),
    }
}

#[test]
fn oci_sweep_prunes_old_run_dir_past_window() {
    let d = dir();
    let oci_runs = oci_runs_dir(&d);
    let old = seed_oci_run_dir(&oci_runs, "old-run");
    backdate_tree(&old, 31);
    let fresh = seed_oci_run_dir(&oci_runs, "fresh-run");

    let dao = empty_oci_dao();
    let count = prune_oci_run_dirs(&d, 7, &dao).expect("sweep");
    assert_eq!(count, 1, "only the old run dir is pruned");
    assert!(!old.exists(), "old run dir must be removed");
    assert!(fresh.exists(), "fresh run dir must survive");

    let _ = fs::remove_dir_all(&d);
}

#[test]
fn oci_sweep_run_retention_one_prunes_yesterday_but_spares_recent_engine_log() {
    let d = dir();
    let oci_runs = oci_runs_dir(&d);

    // Fully stale: every mtime older than 25h. With retention_days=1
    // the cutoff is ~24h, so this dir is eligible.
    let stale = seed_oci_run_dir(&oci_runs, "stale-run");
    backdate_tree(&stale, 2);

    // Live-looking: dir tree backdated, but engine.log mtime is now
    // (simulates a container that has been appending for hours).
    let live = seed_oci_run_dir(&oci_runs, "live-run");
    backdate_tree(&live, 2);
    fs::write(live.join("engine.log"), b"fresh append").unwrap();

    let dao = empty_oci_dao();
    let count = prune_oci_run_dirs(&d, 1, &dao).expect("sweep");
    assert_eq!(count, 1, "only the fully-stale dir is pruned");
    assert!(!stale.exists(), "yesterday's terminal dir must go");
    assert!(
        live.exists(),
        "dir whose engine.log was touched in the last hour must survive"
    );

    let _ = fs::remove_dir_all(&d);
}

#[test]
fn oci_sweep_skips_dir_with_non_terminal_row() {
    let d = dir();
    let oci_runs = oci_runs_dir(&d);
    let active = seed_oci_run_dir(&oci_runs, "active-run");
    backdate_tree(&active, 31);

    let dao = empty_oci_dao();
    dao.insert(&sample_oci_row("active-run", OciLifecycleState::Created))
        .expect("insert");

    let count = prune_oci_run_dirs(&d, 7, &dao).expect("sweep");
    assert_eq!(count, 0, "non-terminal row must protect the dir");
    assert!(active.exists(), "in-flight run dir must never be pruned");

    // Flip to terminal and the same dir becomes eligible.
    dao.update_state("active-run", &OciLifecycleState::Removed)
        .expect("update");
    let count = prune_oci_run_dirs(&d, 7, &dao).expect("sweep after terminal");
    assert_eq!(count, 1, "Removed row no longer protects the dir");
    assert!(!active.exists(), "terminal run dir must be pruned");

    let _ = fs::remove_dir_all(&d);
}

#[test]
fn oci_sweep_huge_window_prunes_nothing() {
    let d = dir();
    let oci_runs = oci_runs_dir(&d);
    let old = seed_oci_run_dir(&oci_runs, "ancient-run");
    backdate_tree(&old, 31);

    let dao = empty_oci_dao();
    let count = prune_oci_run_dirs(&d, u64::MAX, &dao).expect("sweep");
    assert_eq!(count, 0, "window past the epoch prunes nothing");
    assert!(old.exists());

    let _ = fs::remove_dir_all(&d);
}

#[test]
fn oci_sweep_missing_dir_returns_zero() {
    let d = dir();
    let dao = empty_oci_dao();
    let count = prune_oci_run_dirs(&d, 7, &dao).expect("sweep");
    assert_eq!(count, 0);
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn oci_sweep_ignores_files_and_symlinks() {
    let d = dir();
    let oci_runs = oci_runs_dir(&d);

    let notes = oci_runs.join("notes.txt");
    fs::write(&notes, b"operator notes").unwrap();
    backdate(&notes, 31);

    let link = oci_runs.join("link-run");
    std::os::unix::fs::symlink("does-not-exist", &link).unwrap();

    let old = seed_oci_run_dir(&oci_runs, "plain-run");
    backdate_tree(&old, 31);

    let dao = empty_oci_dao();
    let count = prune_oci_run_dirs(&d, 7, &dao).expect("sweep");
    assert_eq!(count, 1, "only the real run dir goes");
    assert!(notes.exists(), "foreign files are never touched");
    assert!(
        link.symlink_metadata().is_ok(),
        "symlinks are never removed"
    );
    assert!(!old.exists());

    let _ = fs::remove_dir_all(&d);
}

/// H5 · Capture retention is a registration: aged
/// `run-<ulid>.json` captures under `capture/` prune with
/// the same window and freshness floor as run artifacts;
/// fresh captures and non-capture files stay.
#[test]
fn prune_removes_aged_capture_records() {
    let d = dir();
    let capture_dir = d.join("capture");
    fs::create_dir_all(&capture_dir).expect("capture dir");
    let aged = capture_dir.join("run-01AGED.json");
    fs::write(&aged, b"{}").expect("plant aged capture");
    set_mtime(&aged, days_ago(31));
    let fresh = capture_dir.join("run-01FRESH.json");
    fs::write(&fresh, b"{}").expect("plant fresh capture");
    let other = capture_dir.join("notes.txt");
    fs::write(&other, b"{}").expect("plant non-capture file");
    set_mtime(&other, days_ago(31));

    let count = prune_run_artifacts(&d, 30).expect("prune");
    assert_eq!(count, 1, "only the aged capture prunes");
    assert!(!aged.exists(), "aged capture removed");
    assert!(fresh.exists(), "fresh capture retained");
    assert!(other.exists(), "non-capture files untouched");

    let _ = fs::remove_dir_all(&d);
}

#[test]
fn prune_quarantine_markers_removes_only_old_markers() {
    let d = dir();
    let removed_dir = d.join("fork-quarantine").join(".removed");
    fs::create_dir_all(&removed_dir).unwrap();

    let old_marker = removed_dir.join("1750000000-42@abc123.removed");
    fs::write(&old_marker, b"marker").unwrap();
    set_mtime(&old_marker, days_ago(30));

    let fresh_marker = removed_dir.join("1750000100-42@def456.removed");
    fs::write(&fresh_marker, b"marker").unwrap();

    // Non-marker files and directories never match, however old.
    let operator_file = removed_dir.join("notes.txt");
    fs::write(&operator_file, b"keep").unwrap();
    set_mtime(&operator_file, days_ago(30));
    let marker_dir = removed_dir.join("dir.removed");
    fs::create_dir_all(&marker_dir).unwrap();
    set_mtime(&marker_dir, days_ago(30));

    #[cfg(unix)]
    let link = {
        let link = removed_dir.join("link.removed");
        std::os::unix::fs::symlink(&old_marker, &link).unwrap();
        link
    };

    let count = prune_quarantine_markers(&d, 7).expect("prune");
    assert_eq!(count, 1, "only the aged marker prunes");
    assert!(!old_marker.exists(), "aged marker removed");
    assert!(fresh_marker.exists(), "fresh marker retained");
    assert!(operator_file.exists(), "operator files never match");
    assert!(marker_dir.exists(), "directories are never removed");
    #[cfg(unix)]
    assert!(
        link.symlink_metadata().is_ok(),
        "symlink is never followed or removed"
    );

    let _ = fs::remove_dir_all(&d);
}

#[test]
fn prune_quarantine_markers_missing_dir_and_huge_window() {
    let d = dir();
    assert_eq!(
        prune_quarantine_markers(&d, 7).expect("prune missing dir"),
        0,
        "missing .removed dir prunes nothing"
    );

    let removed_dir = d.join("fork-quarantine").join(".removed");
    fs::create_dir_all(&removed_dir).unwrap();
    let old_marker = removed_dir.join("1750000000-42@abc123.removed");
    fs::write(&old_marker, b"marker").unwrap();
    set_mtime(&old_marker, days_ago(30));

    assert_eq!(
        prune_quarantine_markers(&d, u64::MAX).expect("prune huge window"),
        0,
        "epoch-reaching window prunes nothing"
    );
    assert!(old_marker.exists(), "marker retained under huge window");

    let _ = fs::remove_dir_all(&d);
}
