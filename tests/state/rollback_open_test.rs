//! P6-3a (#957) rollback-open pins: stop-use leaves the schema
//! untouched, so a store written before stop-use (the old
//! binary's format) still opens under the new binary with its
//! version, DDL, and issue rows preserved verbatim — rollback
//! stays open until the P6-3b schema bump. The JSON side pins
//! that opening the queue store never rewrites entries or
//! claim files.

use std::collections::BTreeMap;

use caduceus::issue::IssueKey;
use caduceus::queue::{
    serialize_queue_state, Phase, QueueEntry, QueueState, StateStore, TicketType,
};
use caduceus::state::store::{open_in, SCHEMA_VERSION};
use chrono::Utc;

fn key(number: u64) -> IssueKey {
    IssueKey {
        owner: "owner".to_string(),
        repo: "repo".to_string(),
        number,
    }
}

fn entry(key: IssueKey, phase: Phase) -> QueueEntry {
    let now = Utc::now();
    QueueEntry {
        key,
        phase,
        ticket_type: TicketType::Code,
        attempts: 0,
        last_error: None,
        last_run_id: None,
        next_attempt_at: None,
        finalization: None,
        queued_at: now,
        updated_at: now,
        generation: 0,
        blocked_source: None,
        blocked_recovery_hint: None,
    }
}

fn ddl_snapshot(conn: &rusqlite::Connection) -> Vec<(String, String, Option<String>)> {
    let mut stmt = conn
        .prepare("SELECT type, name, sql FROM sqlite_master ORDER BY name, type")
        .expect("prepare ddl snapshot");
    let rows = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .expect("query ddl snapshot");
    rows.collect::<Result<_, _>>().expect("collect ddl rows")
}

fn max_schema_version(conn: &rusqlite::Connection) -> i64 {
    conn.query_row("SELECT MAX(version) FROM schema_version", [], |row| {
        row.get(0)
    })
    .expect("read schema version")
}

#[test]
fn sqlite_store_reopens_with_schema_and_issue_rows_preserved() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_dir = dir.path().to_path_buf();

    let (ddl_before, version_before) = {
        let conn = open_in(&state_dir).expect("create store");
        conn.execute(
            "INSERT INTO queue_entries (issue_key, phase, ticket_type, queued_at, updated_at) \
             VALUES ('owner/repo#1', 'queued', 'code', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            [],
        )
        .expect("seed queue entry");
        conn.execute(
            "INSERT INTO claims (claim_id, issue_key, token, claimed_at, expires_at) \
             VALUES ('c1', 'owner/repo#1', 'tok', '2026-01-01T00:00:00Z', '2026-01-02T00:00:00Z')",
            [],
        )
        .expect("seed claim row");
        conn.execute(
            "INSERT INTO checkpoints (run_id, stage, created_at) \
             VALUES ('run-1', 'result_validated', '2026-01-01T00:00:00Z')",
            [],
        )
        .expect("seed checkpoint row");
        (ddl_snapshot(&conn), max_schema_version(&conn))
    };
    assert_eq!(version_before, SCHEMA_VERSION);

    // Reopen raw: identical DDL + version, rows intact.
    let conn = open_in(&state_dir).expect("reopen raw store");
    assert_eq!(ddl_snapshot(&conn), ddl_before, "DDL unchanged on reopen");
    assert_eq!(max_schema_version(&conn), SCHEMA_VERSION);
    let phase: String = conn
        .query_row(
            "SELECT phase FROM queue_entries WHERE issue_key = 'owner/repo#1'",
            [],
            |row| row.get(0),
        )
        .expect("queue row survives reopen");
    assert_eq!(phase, "queued");
    let claim_rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM claims", [], |row| row.get(0))
        .expect("count claim rows");
    assert_eq!(claim_rows, 1);
    let checkpoint_rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM checkpoints", [], |row| row.get(0))
        .expect("count checkpoint rows");
    assert_eq!(checkpoint_rows, 1);
    drop(conn);

    // And through the StateStore door the seeded entry is visible
    // and untouched (no migration, no rewrite).
    let store = StateStore::open_sqlite(&state_dir).expect("store opens");
    let snap = store.snapshot().expect("snapshot");
    let seeded = snap.entry(&key(1)).expect("seeded entry visible");
    assert_eq!(seeded.phase, Phase::Queued);
    assert_eq!(seeded.last_error, None);
}

#[test]
fn json_store_open_preserves_entries_and_claim_files() {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_dir = dir.path().to_path_buf();

    let mut entries: BTreeMap<String, QueueEntry> = BTreeMap::new();
    for e in [entry(key(1), Phase::Queued), entry(key(2), Phase::Done)] {
        entries.insert(e.key.display_key(), e);
    }
    let state = QueueState {
        version: caduceus::queue::QUEUE_FILE_VERSION,
        entries,
    };
    let body = serialize_queue_state(&state).expect("serialise queue");
    std::fs::write(state_dir.join("state.json"), &body).expect("write queue file");

    let claims_dir = state_dir.join("claims");
    std::fs::create_dir_all(&claims_dir).expect("claims dir");
    let claim_path = claims_dir.join("stale.claim");
    let claim_bytes = br#"{"version":1,"key":{"owner":"owner","repo":"repo","number":1},"run_id":"stale-run","pid":4000001,"process_start_identity":"<boot>:0","started_at":"2001-01-01T00:00:00Z","worktree_path":null}"#;
    std::fs::write(&claim_path, claim_bytes).expect("write claim file");

    // Opening (twice) is read-only for entries and claim files:
    // the ignored tables keep their exact pre-stop-use contents.
    for _ in 0..2 {
        let store = StateStore::open(&state_dir).expect("store opens");
        let snap = store.snapshot().expect("snapshot");
        let seeded = snap.entry(&key(1)).expect("queued entry visible");
        assert_eq!(seeded.phase, Phase::Queued);
        assert_eq!(seeded.last_error, None);
        let terminal = snap.entry(&key(2)).expect("terminal entry visible");
        assert_eq!(terminal.phase, Phase::Done);
        assert_eq!(
            std::fs::read(&claim_path).expect("read claim file back"),
            claim_bytes,
            "claim file bytes untouched by open"
        );
    }
}
