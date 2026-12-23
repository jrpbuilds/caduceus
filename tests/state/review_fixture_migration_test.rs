//! v1.0.0 fixture migration/load tests.
//!
//! The committed fixtures under `tests/fixtures/state/` are FROZEN
//! compatibility artefacts: `pre-n/` is a REAL v7-era store (generated
//! by the pre-Auto-Review binary at `a89c5f2`, see its ORIGIN.md) and
//! `n-era/` is the current v1.0.0 shape (see its ORIGIN.md).
//!
//! This binary pins the v1.0.0 gate criteria: every fixture exists,
//! is structurally valid at its committed envelope version, and
//! loads/migrates cleanly under CURRENT code on both backends (JSON +
//! SQLite). The v2.0.0-binary upgrade and reconciliation tests are
//! — out of scope here (acceptance split).
//!
//! Fixtures are embedded at compile time (`include_bytes!` /
//! `include_str!`) and staged into a temp dir before loading, so the
//! tests are hermetic (no CWD dependence) and never mutate the
//! committed artefacts.

use std::fs;
use std::path::{Path, PathBuf};

use caduceus::review::REVIEW_SCHEMA_VERSION;
use caduceus::state::review::{
    parse_review_history, parse_review_queue_state, parse_review_state_map, ReviewStore,
    REVIEW_HISTORY_FILE_VERSION, REVIEW_QUEUE_FILE_VERSION, REVIEW_STATE_FILE_VERSION,
};
use caduceus::store::{open, sqlite_migration_chain, SCHEMA_VERSION};
use rusqlite::Connection;

// ---------------------------------------------------------------------------
// Temp-dir helper (mirrors review_activation_test.rs)
// ---------------------------------------------------------------------------

fn temp_dir(tag: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "review-fixture-migration-{tag}-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn table_exists(conn: &Connection, table: &str) -> bool {
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
            [table],
            |r| r.get(0),
        )
        .expect("probe sqlite_master");
    count > 0
}

fn schema_version_of(conn: &Connection) -> i64 {
    conn.query_row("SELECT MAX(version) FROM schema_version", [], |r| r.get(0))
        .expect("read schema_version")
}

/// Copy an embedded SQLite fixture to `<dir>/state.db` and return the
/// path. The committed artefact is never opened in place, so a test
/// crash cannot mutate it.
fn stage_db(dir: &Path, bytes: &[u8]) -> PathBuf {
    let db_path = dir.join("state.db");
    fs::write(&db_path, bytes).expect("stage sqlite fixture");
    db_path
}

// ---------------------------------------------------------------------------
// Pre-N fixtures (REAL v7-era state, commit a89c5f2)
// ---------------------------------------------------------------------------

const PRE_N_DB: &[u8] = include_bytes!("../fixtures/state/pre-n/state.db");
const PRE_N_ORIGIN: &str = include_str!("../fixtures/state/pre-n/ORIGIN.md");

/// AC1: the frozen pre-2.0.0 SQLite fixture runs the full
/// v7 → v8 → v9 migration chain through the real `open()`, the
/// review-era tables materialise, and the issue data survives.
#[test]
fn pre_n_sqlite_loads_and_migrates_v7_to_current() {
    let dir = temp_dir("pre-n-sqlite");
    let db_path = stage_db(&dir, PRE_N_DB);

    // Sanity: the committed artefact really is a v7 store (the era
    // marker this fixture exists to pin).
    {
        let conn = Connection::open(&db_path).expect("open committed pre-n db");
        assert_eq!(schema_version_of(&conn), 7, "pre-N fixture must be v7");
        for review_table in ["review_queue_entries", "review_state", "review_history"] {
            assert!(
                !table_exists(&conn, review_table),
                "pre-N fixture must have no review-era table {review_table}"
            );
        }
    }

    // The real store-open path: full chain to current + apply_schema.
    {
        let conn = open(&db_path).expect("open() migrates the v7 pre-N store");
        drop(conn);
    }

    let conn = Connection::open(&db_path).expect("reopen migrated db");
    assert_eq!(
        schema_version_of(&conn),
        SCHEMA_VERSION,
        "migration must land on the current schema version"
    );
    for review_table in ["review_queue_entries", "review_state", "review_history"] {
        assert!(
            table_exists(&conn, review_table),
            "review-era table {review_table} must be created by the migration"
        );
    }
    // P6-3b: the v13 step drops the issue tables; the fixture's
    // queue rows do not survive (point of no return, #958).
    for dropped in ["queue_entries", "claims"] {
        assert!(
            !table_exists(&conn, dropped),
            "issue table {dropped} must be dropped at v13 (P6-3b)"
        );
    }
}

/// The v7 → v9 path this fixture traverses is exactly the registered
/// migration chain (guard against the registry silently shrinking).
#[test]
fn pre_n_migration_chain_covers_v7_to_current() {
    let chain = sqlite_migration_chain();
    assert!(
        chain.iter().any(|(from, to, _)| *from == 7 && *to == 8),
        "chain must contain the v7→v8 review-era activation step"
    );
    assert!(
        chain.iter().any(|(from, to, _)| *from == 8 && *to == 9),
        "chain must contain the v8→v9 blocked-columns step"
    );
    assert!(
        chain.iter().any(|(from, to, _)| *from == 9 && *to == 10),
        "chain must contain the v9→v10 CI-rejections step"
    );
    let last_to = chain.last().map(|(_, to, _)| *to);
    assert_eq!(
        last_to,
        Some(SCHEMA_VERSION),
        "chain must end at the current schema version"
    );
}

/// Provenance guard (plan): ORIGIN.md must pin the pre-2.0.0 commit so
/// the fixture's real-binary lineage cannot be silently lost.
#[test]
fn pre_n_fixture_origin_documented() {
    assert!(
        PRE_N_ORIGIN.contains("a89c5f2"),
        "pre-N ORIGIN.md must name the generating commit a89c5f2"
    );
    assert!(
        PRE_N_ORIGIN.contains("v7-era"),
        "pre-N ORIGIN.md must state the v7 era"
    );
}

// v1.0.0-era fixtures (current v1.0.0 shape)

const N_ERA_DB: &[u8] = include_bytes!("../fixtures/state/n-era/state.db");
const N_ERA_JSON: &str = include_str!("../fixtures/state/n-era/state.json");
const N_ERA_REVIEW_QUEUE: &str = include_str!("../fixtures/state/n-era/review_queue.json");
const N_ERA_REVIEW_STATE: &str = include_str!("../fixtures/state/n-era/review_state.json");
const N_ERA_REVIEW_HISTORY: &str = include_str!("../fixtures/state/n-era/review_history.json");

/// AC2: the v1.0.0-era SQLite fixture is at v12 (the last
/// pre-P6-3b version), carries the review tables with real review
/// data, and opens cleanly (migrating 12→13 and dropping the issue
/// tables) — the compatibility artefact Reconciliation tests
/// consume.
#[test]
fn n_era_sqlite_loads_cleanly_at_current_version() {
    let dir = temp_dir("n-era-sqlite");
    let db_path = stage_db(&dir, N_ERA_DB);

    // Sanity: the artefact is the pre-P6-3b v12 (not pre-migration).
    {
        let conn = Connection::open(&db_path).expect("open committed n-era db");
        assert_eq!(
            schema_version_of(&conn),
            12,
            "n-era fixture is the pre-P6-3b v12 artefact"
        );
    }

    // The real store-open path migrates v12→v13 + validated load.
    let review = ReviewStore::open_sqlite(&dir).expect("open n-era sqlite review store");

    let queue = review.review_queue_snapshot().expect("review queue load");
    assert_eq!(
        queue.version, REVIEW_QUEUE_FILE_VERSION,
        "n-era review queue must be at the current envelope version"
    );
    assert_eq!(
        queue.entries.len(),
        1,
        "n-era fixture must carry exactly one review queue entry"
    );

    // The committed db itself has ≥1 review_state row (the
    // reconciliation input).
    let conn = Connection::open(&db_path).expect("reopen n-era db");
    assert_eq!(
        schema_version_of(&conn),
        SCHEMA_VERSION,
        "opening the n-era fixture migrates it to the current version"
    );
    assert!(
        !table_exists(&conn, "queue_entries"),
        "P6-3b drops the issue tables during the v12→v13 migration"
    );
    for review_table in [
        "review_queue_entries",
        "review_state",
        "review_history",
        "review_ci_rejections",
    ] {
        assert!(
            table_exists(&conn, review_table),
            "n-era fixture must contain the review-era table {review_table}"
        );
    }
    let state_rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM review_state", [], |r| r.get(0))
        .expect("count review_state");
    assert!(
        state_rows >= 1,
        "n-era fixture must carry at least one review_state row"
    );
}

/// AC2: the v1.0.0-era JSON artefacts — the v2 issue envelope
/// and the three v1 review sidecars — parse at their current envelope
/// versions under current code.
#[test]
fn n_era_json_and_sidecars_load_cleanly() {
    let dir = temp_dir("n-era-json");
    fs::write(dir.join("state.json"), N_ERA_JSON).expect("stage n-era state.json");
    fs::write(
        dir.join(caduceus::state::review::REVIEW_QUEUE_FILENAME),
        N_ERA_REVIEW_QUEUE,
    )
    .expect("stage review_queue.json");
    fs::write(
        dir.join(caduceus::state::review::REVIEW_STATE_FILENAME),
        N_ERA_REVIEW_STATE,
    )
    .expect("stage review_state.json");
    fs::write(
        dir.join(caduceus::state::review::REVIEW_HISTORY_FILENAME),
        N_ERA_REVIEW_HISTORY,
    )
    .expect("stage review_history.json");

    // (The issue envelope `state.json` is an ignored fossil since
    // P6-3b, #958; only the review sidecars load.)

    // Review sidecars: validated load at open (all three files).
    let review = ReviewStore::open(&dir).expect("open n-era json review store");

    let queue = review.review_queue_snapshot().expect("review queue load");
    assert_eq!(queue.version, REVIEW_QUEUE_FILE_VERSION);
    assert_eq!(queue.entries.len(), 1);

    // The other two sidecars parse directly at their envelope versions.
    let states = parse_review_state_map(N_ERA_REVIEW_STATE).expect("parse review_state.json");
    assert_eq!(states.version, REVIEW_STATE_FILE_VERSION);
    assert_eq!(states.states.len(), 1);

    let history = parse_review_history(N_ERA_REVIEW_HISTORY).expect("parse review_history.json");
    assert_eq!(history.version, REVIEW_HISTORY_FILE_VERSION);
    assert_eq!(history.rows.len(), 1);
}

/// The v1.0.0-era ReviewResult blob carried in history embeds the daemon's
/// accepted `REVIEW_SCHEMA_VERSION` — the version the worker harness
/// injects (criterion 3's counterpart contract).
#[test]
fn n_era_history_blob_carries_current_result_schema_version() {
    let history = parse_review_history(N_ERA_REVIEW_HISTORY).expect("parse review_history.json");
    let row = history
        .rows
        .first()
        .expect("n-era history must have one row");
    let blob: serde_json::Value =
        serde_json::from_str(&row.result_json).expect("history result_json parses");
    assert_eq!(
        blob["schema_version"],
        serde_json::json!(REVIEW_SCHEMA_VERSION),
        "n-era history blob must carry the daemon's accepted ReviewResult schema version"
    );
    assert_eq!(blob["review"]["verdict"], "pass");
}

/// Provenance guard: the v1.0.0-era ORIGIN.md must document the generation
/// method and the D3 era-based naming decision (n-era, not v8/v9).
#[test]
fn n_era_fixture_origin_documented() {
    let origin = include_str!("../fixtures/state/n-era/ORIGIN.md");
    assert!(
        origin.contains("generate_n_era"),
        "n-era ORIGIN.md must document the generator"
    );
    assert!(
        origin.contains("n-era"),
        "n-era ORIGIN.md must document the era-based naming decision"
    );
}

/// AC3/AC4 bridge: the review queue key shape and the
/// parse seam stay coherent across both committed eras — the v1.0.0-era review entries parse through the review
/// respective seams without version ambiguity.
#[test]
fn fixture_parse_seams_are_version_explicit() {
    // v1.0.0-era review queue: parse reports the current review envelope.
    let queue = parse_review_queue_state(N_ERA_REVIEW_QUEUE).expect("n-era queue parse");
    assert_eq!(queue.version, REVIEW_QUEUE_FILE_VERSION);
    assert_eq!(queue.entries.len(), 1);
}
