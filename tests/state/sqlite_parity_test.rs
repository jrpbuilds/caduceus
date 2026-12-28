//! SQLite parity regressions: the review reaper must open the
//! backend the daemon runs, stale-claim revert must revalidate
//! inside the exclusive section, corrupt SQLite meta and negative
//! SQLite counters must fail loads instead of being swallowed or
//! clamped, JSON meta writes must use the hardened atomic
//! primitive under a cross-process lock, status must read the
//! configured backend, and re-running migration must neither
//! snapshot unlocked sidecars nor roll live meta back.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use chrono::{Duration, Utc};
use fs2::FileExt;
use rusqlite::params;

use caduceus::config::Config;
use caduceus::meta::{load, save, MetaStore, StateMeta, TickOutcome, META_VERSION};
use caduceus::migrate_to_sqlite::{migrate_to_sqlite, LockPolicy, SqliteMigrationOutcome};
use caduceus::review::{RepositoryId, ReviewTarget};
use caduceus::state::review::{
    review_claim_digest, review_queue_key, ReviewClaimFileBody, ReviewPhase, ReviewStore,
    REVIEW_CLAIM_FILE_VERSION, REVIEW_LOCK_FILENAME,
};
use caduceus::status::build_report;

#[path = "../fixtures/mod.rs"]
mod fixtures;
use fixtures::tempdir;

const OWNER: &str = "octocat";
const REPO: &str = "hello-world";
const PR: u64 = 42;
const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn target() -> ReviewTarget {
    ReviewTarget {
        repository: RepositoryId {
            owner: OWNER.to_string(),
            repo: REPO.to_string(),
        },
        pull_request: PR,
        head_sha: SHA.to_string(),
        base_sha: "b".repeat(40),
        base_ref: "main".to_string(),
        merge_base: "m".repeat(40),
    }
}

fn full_meta_json(outcome: &str, http_status: u32, last_error: &str) -> String {
    format!(
        r#"{{"version":1,"last_tick_started":"2026-01-01T00:00:00Z","last_tick_finished":"2026-01-01T00:00:01Z","last_outcome":"{outcome}","last_http_status":{http_status},"next_allowed_poll_at":"2026-01-01T00:00:30Z","last_reap_at":null,"last_reaped_count":0,"rate_limit":null,"last_error":"{last_error}","recent_diagnostics":[]}}"#
    )
}

fn claim_path_for(dir: &Path, target: &ReviewTarget) -> PathBuf {
    let digest = review_claim_digest(&review_queue_key(target));
    dir.join("review-claims").join(format!("{digest}.claim"))
}

fn write_stale_claim(
    claim_path: &Path,
    target: &ReviewTarget,
    run_id: &str,
    started_at: chrono::DateTime<Utc>,
) {
    let body = ReviewClaimFileBody {
        version: REVIEW_CLAIM_FILE_VERSION,
        target: target.clone(),
        run_id: run_id.to_string(),
        pid: 999_999_999,
        process_start_identity: "container-killed-daemon".to_string(),
        started_at,
        worktree_path: None,
    };
    fs::write(
        claim_path,
        serde_json::to_string(&body).expect("serialize claim"),
    )
    .expect("write stale claim");
}

fn seeded_sqlite_in_progress(dir: &Path) -> PathBuf {
    let store = ReviewStore::open_sqlite(dir).expect("open sqlite store");
    store.enqueue_review(&target()).expect("seed entry");
    let claimed = store
        .acquire_next_review("run-1", std::process::id(), Utc::now())
        .expect("acquire succeeds")
        .expect("one eligible entry");
    assert_eq!(claimed.entry.phase, ReviewPhase::InProgress);
    claim_path_for(dir, &target())
}

fn raw_conn(dir: &Path) -> rusqlite::Connection {
    rusqlite::Connection::open(dir.join("state.db")).expect("raw sqlite conn")
}

fn entry_for(store: &ReviewStore) -> caduceus::state::review::ReviewQueueEntry {
    let queue = store.review_queue_snapshot().expect("load queue");
    queue
        .entries
        .values()
        .next()
        .expect("entry survives")
        .clone()
}

// ---------------------------------------------------------------------------
// Reaper backend parity
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sqlite_reaper_reverts_live_entry_instead_of_unlinking_as_orphan() {
    let dir = tempdir("parity-reaper-sqlite");
    let claim_path = seeded_sqlite_in_progress(&dir);
    assert!(
        !dir.join("review_queue.json").exists(),
        "seed must exist only in SQLite"
    );
    write_stale_claim(
        &claim_path,
        &target(),
        "run-1",
        Utc::now() - Duration::hours(2),
    );

    let report = caduceus::state::review::reap_stale_review_claims(&dir, Utc::now(), 1, true)
        .await
        .expect("reap succeeds");

    assert_eq!(report.stale_reaped, 1, "{report:?}");
    assert!(!claim_path.exists(), "stale claim unlinked");
    let reopened = ReviewStore::open_sqlite(&dir).expect("reopen sqlite store");
    let entry = entry_for(&reopened);
    assert_eq!(
        entry.phase,
        ReviewPhase::Queued,
        "live SQLite entry reverted, not wedged InProgress"
    );
    assert_eq!(entry.last_run_id, None);
    assert!(
        !dir.join("review_queue.json").exists(),
        "reaper must not fall back to the JSON store"
    );
}

// ---------------------------------------------------------------------------
// In-lock revalidation (TOCTOU refusal)
// ---------------------------------------------------------------------------

#[test]
fn revert_refuses_stale_run_after_reclaim_and_completed_entry() {
    let dir = tempdir("parity-revert-toctou");
    let store = ReviewStore::open(&dir).expect("open store");
    let t0 = Utc::now();
    store.enqueue_review(&target()).expect("seed entry");
    let claimed = store
        .acquire_next_review("run-1", std::process::id(), t0)
        .expect("acquire run-1")
        .expect("one eligible entry");
    let phase = store
        .retry_or_fail_review(claimed.claim, "boom", 5)
        .expect("retry succeeds");
    assert_eq!(phase, ReviewPhase::Queued);
    let claimed = store
        .acquire_next_review("run-2", std::process::id(), t0 + Duration::seconds(301))
        .expect("acquire run-2")
        .expect("one eligible entry");
    assert_eq!(claimed.entry.phase, ReviewPhase::InProgress);
    let key = review_queue_key(&target());

    let reverted = store
        .revert_stale_claims_for_reap(
            &[(key.clone(), "run-1".to_string())],
            t0 + Duration::seconds(302),
        )
        .expect("revert call succeeds");
    assert!(reverted.is_empty(), "superseded run must not revert");
    let entry = entry_for(&store);
    assert_eq!(entry.phase, ReviewPhase::InProgress);
    assert_eq!(entry.last_run_id.as_deref(), Some("run-2"));

    let reverted = store
        .revert_stale_claims_for_reap(
            &[(key.clone(), "run-2".to_string())],
            t0 + Duration::seconds(303),
        )
        .expect("revert call succeeds");
    assert_eq!(reverted, vec![key.clone()]);
    assert_eq!(entry_for(&store).phase, ReviewPhase::Queued);
    assert_eq!(entry_for(&store).last_run_id, None);
    fs::remove_file(claim_path_for(&dir, &target())).expect("unlink reverted claim");

    let claimed = store
        .acquire_next_review("run-3", std::process::id(), t0 + Duration::seconds(304))
        .expect("acquire run-3")
        .expect("one eligible entry");
    let phase = store
        .retry_or_fail_review(claimed.claim, "boom", 1)
        .expect("terminal retry succeeds");
    assert_eq!(phase, ReviewPhase::Failed);
    let reverted = store
        .revert_stale_claims_for_reap(&[(key, "run-3".to_string())], t0 + Duration::seconds(305))
        .expect("revert call succeeds");
    assert!(reverted.is_empty(), "completed entry must not revert");
    assert_eq!(entry_for(&store).phase, ReviewPhase::Failed);
}

#[tokio::test]
async fn reap_does_not_revert_entry_reclaimed_by_newer_run() {
    let dir = tempdir("parity-reap-reclaimed");
    let store = ReviewStore::open(&dir).expect("open store");
    let t0 = Utc::now();
    store.enqueue_review(&target()).expect("seed entry");
    let claimed = store
        .acquire_next_review("run-1", std::process::id(), t0)
        .expect("acquire run-1")
        .expect("one eligible entry");
    store
        .retry_or_fail_review(claimed.claim, "boom", 5)
        .expect("retry succeeds");
    store
        .acquire_next_review("run-2", std::process::id(), t0 + Duration::seconds(301))
        .expect("acquire run-2")
        .expect("one eligible entry");
    drop(store);

    let claim_path = claim_path_for(&dir, &target());
    write_stale_claim(&claim_path, &target(), "run-1", t0 - Duration::hours(2));

    let report = caduceus::state::review::reap_stale_review_claims(&dir, Utc::now(), 1, false)
        .await
        .expect("reap succeeds");
    assert!(report.errors.is_empty(), "{report:?}");

    let reopened = ReviewStore::open(&dir).expect("reopen store");
    let entry = entry_for(&reopened);
    assert_eq!(entry.phase, ReviewPhase::InProgress, "newer run untouched");
    assert_eq!(entry.last_run_id.as_deref(), Some("run-2"));
}

// ---------------------------------------------------------------------------
// Negative / zero SQLite counters
// ---------------------------------------------------------------------------

fn seeded_sqlite_dir(label: &str) -> PathBuf {
    let dir = tempdir(label);
    let store = ReviewStore::open_sqlite(&dir).expect("open sqlite store");
    store.enqueue_review(&target()).expect("seed entry");
    drop(store);
    dir
}

fn expect_sqlite_corrupt(dir: &Path, needle: &str) {
    let err = ReviewStore::open_sqlite(dir).expect_err("corrupt row rejected");
    let msg = format!("{err:?}");
    assert!(msg.contains("StateCorrupt"), "got: {msg}");
    assert!(msg.contains(needle), "expected {needle:?} in: {msg}");
}

#[test]
fn sqlite_load_rejects_negative_and_zero_counters() {
    let cases: &[(&str, &str, &str)] = &[
        (
            "queue-negative-attempts",
            "UPDATE review_queue_entries SET attempts = -1",
            "negative attempts",
        ),
        (
            "queue-negative-generation",
            "UPDATE review_queue_entries SET review_generation = -2",
            "negative review_generation",
        ),
        (
            "queue-zero-generation",
            "UPDATE review_queue_entries SET review_generation = 0",
            "review_generation 0",
        ),
        (
            "state-negative-publication-attempts",
            "UPDATE review_state SET publication_attempt_count = -1",
            "negative publication_attempt_count",
        ),
        (
            "state-negative-check-attempts",
            "UPDATE review_state SET check_attempt_count = -1",
            "negative check_attempt_count",
        ),
        (
            "state-negative-generation",
            "UPDATE review_state SET review_generation = -1",
            "negative review_generation",
        ),
    ];
    for (label, sql, needle) in cases {
        let dir = seeded_sqlite_dir(label);
        raw_conn(&dir).execute(sql, []).expect("mutate row");
        expect_sqlite_corrupt(&dir, needle);
    }

    let dir = seeded_sqlite_dir("history-negative-generation");
    let conn = raw_conn(&dir);
    conn.execute(
        "INSERT INTO review_history
         (review_run_id, owner, repo, pull_request, head_sha, review_generation, completed_at, result_json)
         VALUES (?1, 'octocat', 'hello-world', 42, ?2, -1, '2026-01-01T00:00:00Z', '{}')",
        params!["hist-neg", "a".repeat(40)],
    )
    .expect("insert history row");
    drop(conn);
    expect_sqlite_corrupt(&dir, "negative review_generation");
}

// ---------------------------------------------------------------------------
// SQLite MetaStore corruption
// ---------------------------------------------------------------------------

#[test]
fn sqlite_meta_open_rejects_bad_per_key_json_and_version() {
    let dir = tempdir("parity-meta-corrupt-open");
    {
        let store = MetaStore::open_sqlite(&dir).expect("open sqlite meta");
        store
            .update(|m| {
                m.last_outcome = Some(TickOutcome::Processed);
                m.last_http_status = Some(200);
            })
            .expect("store meta");
    }
    raw_conn(&dir)
        .execute(
            "UPDATE state_meta SET value = '{broken' WHERE key = 'last_outcome'",
            [],
        )
        .expect("corrupt row");
    let err = MetaStore::open_sqlite(&dir).expect_err("bad per-key JSON rejected");
    let msg = format!("{err:?}");
    assert!(msg.contains("StateCorrupt"), "got: {msg}");
    assert!(msg.contains("last_outcome"), "got: {msg}");

    raw_conn(&dir)
        .execute(
            "UPDATE state_meta SET value = '\"processed\"' WHERE key = 'last_outcome'",
            [],
        )
        .expect("restore row");
    raw_conn(&dir)
        .execute(
            "UPDATE state_meta SET value = '999' WHERE key = 'version'",
            [],
        )
        .expect("bump version row");
    let err = MetaStore::open_sqlite(&dir).expect_err("version mismatch rejected");
    let msg = format!("{err:?}");
    assert!(msg.contains("unsupported metadata version"), "got: {msg}");
}

#[test]
fn sqlite_meta_update_refuses_to_overwrite_corrupt_rows() {
    let dir = tempdir("parity-meta-corrupt-update");
    let store = MetaStore::open_sqlite(&dir).expect("open sqlite meta");
    store
        .update(|m| {
            m.last_outcome = Some(TickOutcome::Processed);
            m.last_error = Some("before".to_string());
        })
        .expect("store meta");
    raw_conn(&dir)
        .execute(
            "UPDATE state_meta SET value = '{broken' WHERE key = 'last_outcome'",
            [],
        )
        .expect("corrupt row");

    let err = store
        .update(|m| m.last_error = Some("after".to_string()))
        .expect_err("update over corrupt rows refused");
    assert!(format!("{err:?}").contains("StateCorrupt"), "got: {err:?}");

    let conn = raw_conn(&dir);
    let outcome: String = conn
        .query_row(
            "SELECT value FROM state_meta WHERE key = 'last_outcome'",
            [],
            |row| row.get(0),
        )
        .expect("read outcome row");
    assert_eq!(outcome, "{broken", "corrupt row left untouched");
    let last_error: String = conn
        .query_row(
            "SELECT value FROM state_meta WHERE key = 'last_error'",
            [],
            |row| row.get(0),
        )
        .expect("read last_error row");
    assert_eq!(last_error, "\"before\"");
}

// ---------------------------------------------------------------------------
// JSON MetaStore atomic write + cross-process lock
// ---------------------------------------------------------------------------

#[test]
fn json_meta_updates_reload_across_instances() {
    let dir = tempdir("parity-meta-reload");
    let first = MetaStore::open(&dir).expect("open first");
    let second = MetaStore::open(&dir).expect("open second");
    first
        .update(|m| m.last_outcome = Some(TickOutcome::Processed))
        .expect("first update");
    second
        .update(|m| m.last_reaped_count = 7)
        .expect("second update");

    let loaded = load(&dir).expect("load");
    assert_eq!(loaded.last_outcome, Some(TickOutcome::Processed));
    assert_eq!(loaded.last_reaped_count, 7, "stale cache must not clobber");
}

#[test]
fn json_meta_save_ignores_planted_tmp_symlink() {
    let dir = tempdir("parity-meta-tmp-plant");
    let victim = dir.join("victim.txt");
    fs::write(&victim, "victim-original").expect("seed victim");
    symlink(&victim, dir.join("state_meta.json.tmp")).expect("plant tmp symlink");

    let mut meta = StateMeta::empty();
    meta.version = META_VERSION;
    meta.last_outcome = Some(TickOutcome::Processed);
    save(&dir, &meta).expect("save succeeds despite plant");

    assert_eq!(
        fs::read_to_string(&victim).expect("read victim"),
        "victim-original",
        "planted symlink target must never be written through"
    );
    assert_eq!(
        load(&dir).expect("load").last_outcome,
        Some(TickOutcome::Processed)
    );
}

#[test]
fn json_meta_update_replaces_planted_meta_symlink_without_following() {
    let dir = tempdir("parity-meta-link-plant");
    let victim = dir.join("victim-meta.json");
    fs::write(&victim, full_meta_json("idle_empty", 404, "frozen")).expect("seed victim");
    symlink(&victim, dir.join("state_meta.json")).expect("plant meta symlink");

    let store = MetaStore::open(&dir).expect("open through link");
    store
        .update(|m| m.last_outcome = Some(TickOutcome::Processed))
        .expect("update succeeds");

    assert_eq!(
        fs::read_to_string(&victim).expect("read victim"),
        full_meta_json("idle_empty", 404, "frozen"),
        "symlink target must never be written through"
    );
    let meta_path = dir.join("state_meta.json");
    assert!(
        !fs::symlink_metadata(&meta_path)
            .expect("meta metadata")
            .file_type()
            .is_symlink(),
        "rename replaces the planted link itself"
    );
    assert_eq!(
        load(&dir).expect("load").last_outcome,
        Some(TickOutcome::Processed)
    );
}

// ---------------------------------------------------------------------------
// Status backend parity
// ---------------------------------------------------------------------------

#[test]
fn status_reads_sqlite_meta_on_sqlite_backend() {
    let dir = tempdir("parity-status-sqlite");
    {
        let store = MetaStore::open_sqlite(&dir).expect("open sqlite meta");
        store
            .update(|m| {
                m.last_outcome = Some(TickOutcome::Processed);
                m.last_http_status = Some(201);
            })
            .expect("store live meta");
    }
    fs::write(
        dir.join("state_meta.json"),
        full_meta_json("idle_empty", 404, "frozen"),
    )
    .expect("write frozen JSON meta");

    let (report, diagnostic) = build_report(&dir, "sqlite").expect("status report");
    assert!(diagnostic.is_none(), "{diagnostic:?}");
    assert_eq!(report.last_outcome, Some(TickOutcome::Processed));
    assert_eq!(report.last_http_status, Some(201));

    let (json_report, _) = build_report(&dir, "json").expect("status report");
    assert_eq!(json_report.last_outcome, Some(TickOutcome::IdleEmpty));
    assert_eq!(json_report.last_http_status, Some(404));
}

// ---------------------------------------------------------------------------
// Migration locking, idempotency, config flip
// ---------------------------------------------------------------------------

#[test]
fn remigration_does_not_roll_back_live_sqlite_meta() {
    let dir = tempdir("parity-remigrate-meta");
    fs::write(
        dir.join("state_meta.json"),
        full_meta_json("processed", 200, "migration-day"),
    )
    .expect("write JSON meta");

    let report = migrate_to_sqlite(&dir, false, LockPolicy::Acquire, None).expect("first migrate");
    assert!(
        matches!(report.outcome, SqliteMigrationOutcome::Migrated { .. }),
        "{report:?}"
    );
    {
        let store = MetaStore::open_sqlite(&dir).expect("open sqlite meta");
        store
            .update(|m| {
                m.last_outcome = Some(TickOutcome::IdleEmpty);
                m.last_error = Some("live".to_string());
            })
            .expect("store live meta");
    }

    migrate_to_sqlite(&dir, false, LockPolicy::Acquire, None).expect("second migrate");

    let store = MetaStore::open_sqlite(&dir).expect("reopen sqlite meta");
    let snapshot = store.snapshot();
    assert_eq!(snapshot.last_outcome, Some(TickOutcome::IdleEmpty));
    assert_eq!(snapshot.last_error.as_deref(), Some("live"));
}

#[test]
fn migrate_refuses_while_review_lock_held() {
    let dir = tempdir("parity-migrate-review-lock");
    fs::write(
        dir.join("state_meta.json"),
        full_meta_json("processed", 200, "boom"),
    )
    .expect("write JSON meta");

    let lock_file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(REVIEW_LOCK_FILENAME))
        .expect("open review lock");
    lock_file.lock_exclusive().expect("hold review lock");

    let err = migrate_to_sqlite(&dir, false, LockPolicy::Acquire, None)
        .expect_err("migration refused under review lock");
    assert!(format!("{err:?}").contains("review.lock"), "got: {err:?}");

    lock_file.unlock().expect("release review lock");
    drop(lock_file);
    let report = migrate_to_sqlite(&dir, false, LockPolicy::Acquire, None)
        .expect("migrate succeeds once lock is free");
    assert!(
        matches!(report.outcome, SqliteMigrationOutcome::Migrated { .. }),
        "{report:?}"
    );
}

#[test]
fn migrate_refuses_while_scheduler_lock_held() {
    let dir = tempdir("parity-migrate-scheduler-lock");
    fs::write(
        dir.join("state_meta.json"),
        full_meta_json("processed", 200, "boom"),
    )
    .expect("write JSON meta");

    let _leader = caduceus::scheduler::LeaderToken::try_acquire(&dir)
        .expect("acquire leadership")
        .expect("no one else holds leadership");

    let err = migrate_to_sqlite(&dir, false, LockPolicy::Acquire, None)
        .expect_err("migration refused under scheduler lock");
    assert!(
        format!("{err:?}").contains("scheduler.lock"),
        "got: {err:?}"
    );
}

#[test]
fn config_flip_ignores_planted_tmp_symlink() {
    let root = tempdir("parity-config-flip");
    let state_dir = root.join("state");
    fs::create_dir_all(&state_dir).expect("create state dir");
    fs::write(
        state_dir.join("state_meta.json"),
        full_meta_json("processed", 200, "boom"),
    )
    .expect("write JSON meta");

    let config_path = root.join("config.yaml");
    fs::write(
        &config_path,
        format!(
            "---\npoll_interval_seconds: 120\nstate_dir: \"{}\"\nstate_backend: \"json\"\nsandbox:\n  image: \"caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"\n",
            state_dir.to_string_lossy()
        ),
    )
    .expect("write config");
    let victim = root.join("victim.txt");
    fs::write(&victim, "do-not-touch").expect("seed victim");
    symlink(&victim, root.join("config.yaml.tmp")).expect("plant tmp symlink");

    migrate_to_sqlite(&state_dir, false, LockPolicy::Acquire, Some(&config_path))
        .expect("migration succeeds");

    assert_eq!(
        fs::read_to_string(&victim).expect("read victim"),
        "do-not-touch",
        "planted symlink target must never be written through"
    );
    let cfg = Config::load_from(&config_path).expect("config still loads");
    assert_eq!(cfg.state_backend, "sqlite");
}
