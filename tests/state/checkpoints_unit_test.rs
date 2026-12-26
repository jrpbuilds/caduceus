//! Unit tests for the checkpoint persistence functions.

use caduceus::state::checkpoints::FinalizationStage;
use caduceus::state::checkpoints::{
    checkpoint_for_run, delete_checkpoints_for_run, delete_checkpoints_for_run_in,
    last_checkpoint_for_run, CheckpointRow,
};
use caduceus::state::store;

/// Seed a checkpoint row directly (the production write seam was
/// pruned; these tests pin the read/delete paths).
fn seed_checkpoint(
    conn: &rusqlite::Connection,
    run_id: &str,
    stage: FinalizationStage,
    checkpoint_data: Option<&str>,
    operation_id: Option<&str>,
    remote_marker: Option<&str>,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO checkpoints (run_id, stage, checkpoint_data, created_at, operation_id, remote_marker) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        rusqlite::params![
            run_id,
            stage.as_str(),
            checkpoint_data,
            chrono::Utc::now().to_rfc3339(),
            operation_id,
            remote_marker
        ],
    )?;
    Ok(())
}

#[test]
fn seed_and_read_back() {
    let path = std::env::temp_dir().join(format!("cp-unit-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    let db = path.join("test.db");
    let conn = store::open(&db).expect("open db");

    let run_id = "unit-run-1";
    seed_checkpoint(
        &conn,
        run_id,
        FinalizationStage::Committed,
        None,
        None,
        None,
    )
    .expect("persist");
    seed_checkpoint(&conn, run_id, FinalizationStage::Pushed, None, None, None).expect("persist");

    let rows: Vec<CheckpointRow> = checkpoint_for_run(&conn, run_id).expect("query");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].stage, "committed");
    assert_eq!(rows[1].stage, "pushed");

    let last = last_checkpoint_for_run(&conn, run_id)
        .expect("query")
        .expect("must have last");
    assert_eq!(last.stage, "pushed");

    let _ = std::fs::remove_dir_all(&path);
}

#[test]
fn last_checkpoint_is_none_for_empty_run() {
    let path = std::env::temp_dir().join(format!("cp-unit-none-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    let db = path.join("test.db");
    let conn = store::open(&db).expect("open db");

    let result = last_checkpoint_for_run(&conn, "no-such-run").expect("query");
    assert!(result.is_none(), "must be None for unknown run");

    let _ = std::fs::remove_dir_all(&path);
}

#[test]
fn overwrite_same_stage() {
    let path = std::env::temp_dir().join(format!("cp-unit-over-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    let db = path.join("test.db");
    let conn = store::open(&db).expect("open db");

    let run_id = "unit-run-overwrite";
    seed_checkpoint(
        &conn,
        run_id,
        FinalizationStage::Pushed,
        Some(r#"{"v":1}"#),
        None,
        None,
    )
    .expect("persist v1");
    seed_checkpoint(
        &conn,
        run_id,
        FinalizationStage::Pushed,
        Some(r#"{"v":2}"#),
        None,
        None,
    )
    .expect("persist v2");

    let rows: Vec<CheckpointRow> = checkpoint_for_run(&conn, run_id).expect("query");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].checkpoint_data.as_deref(), Some(r#"{"v":2}"#));

    let _ = std::fs::remove_dir_all(&path);
}

#[test]
fn delete_checkpoints_for_run_test() {
    let path = std::env::temp_dir().join(format!("cp-unit-del-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    let db = path.join("test.db");
    let conn = store::open(&db).expect("open db");

    let run_id = "unit-run-del";
    seed_checkpoint(
        &conn,
        run_id,
        FinalizationStage::Committed,
        None,
        None,
        None,
    )
    .expect("persist");
    seed_checkpoint(&conn, run_id, FinalizationStage::Pushed, None, None, None).expect("persist");

    delete_checkpoints_for_run(&conn, run_id).expect("delete");

    let rows: Vec<CheckpointRow> = checkpoint_for_run(&conn, run_id).expect("query");
    assert!(rows.is_empty(), "all checkpoints deleted");

    let _ = std::fs::remove_dir_all(&path);
}

#[test]
fn delete_for_run_in_removes_only_target_run_rows() {
    let path = std::env::temp_dir().join(format!("cp-unit-delin-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();

    let conn = store::open_in(&path).expect("open store in state dir");
    seed_checkpoint(
        &conn,
        "run-a",
        FinalizationStage::Committed,
        None,
        None,
        None,
    )
    .expect("persist a1");
    seed_checkpoint(&conn, "run-a", FinalizationStage::Pushed, None, None, None)
        .expect("persist a2");
    seed_checkpoint(
        &conn,
        "run-b",
        FinalizationStage::Committed,
        None,
        None,
        None,
    )
    .expect("persist b1");
    drop(conn);

    let removed = delete_checkpoints_for_run_in(&path, "run-a").expect("delete in");
    assert_eq!(removed, 2, "both run-a rows removed");

    let conn = store::open_in(&path).expect("reopen store");
    let rows_a: Vec<CheckpointRow> = checkpoint_for_run(&conn, "run-a").expect("query a");
    assert!(rows_a.is_empty(), "run-a rows gone");
    let rows_b: Vec<CheckpointRow> = checkpoint_for_run(&conn, "run-b").expect("query b");
    assert_eq!(rows_b.len(), 1, "other run's rows untouched");
    drop(conn);

    // Idempotent: deleting again removes nothing.
    let removed_again = delete_checkpoints_for_run_in(&path, "run-a").expect("delete again");
    assert_eq!(removed_again, 0);

    let _ = std::fs::remove_dir_all(&path);
}

#[test]
fn last_checkpoint_is_furthest_stage_not_latest_write() {
    // `INSERT OR REPLACE` refreshes `created_at` on re-persist,
    // so ordering by `created_at DESC` alone promotes a
    // re-persisted early stage over the furthest stage reached.
    // Simulate the refresh (and clock skew) by rewriting
    // timestamps directly: newest write = committed, furthest
    // stage = pr_created. Resume must see pr_created.
    let path = std::env::temp_dir().join(format!("cp-unit-order-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    let db = path.join("test.db");
    let conn = store::open(&db).expect("open db");

    let run_id = "unit-run-order";
    for stage in [
        FinalizationStage::Committed,
        FinalizationStage::Pushed,
        FinalizationStage::PrCreated,
    ] {
        seed_checkpoint(&conn, run_id, stage, None, None, None).expect("persist");
    }
    conn.execute(
        "UPDATE checkpoints SET created_at = '2999-01-01T00:00:00Z' WHERE run_id = ?1 AND stage = 'committed'",
        [run_id],
    )
    .expect("age committed write");
    conn.execute(
        "UPDATE checkpoints SET created_at = '2020-01-01T00:00:00Z' WHERE run_id = ?1 AND stage IN ('pushed', 'pr_created')",
        [run_id],
    )
    .expect("age later stages");

    let last = last_checkpoint_for_run(&conn, run_id)
        .expect("query")
        .expect("must have last");
    assert_eq!(last.stage, "pr_created", "furthest stage reached wins");

    let rows = checkpoint_for_run(&conn, run_id).expect("query all");
    let stages: Vec<&str> = rows.iter().map(|r| r.stage.as_str()).collect();
    assert_eq!(
        stages,
        ["committed", "pushed", "pr_created"],
        "list ordering follows stage progression"
    );

    let _ = std::fs::remove_dir_all(&path);
}

#[test]
fn last_checkpoint_propagates_decode_error() {
    // A row that fails to decode (here: BLOB in the TEXT
    // `checkpoint_data` column) must surface as an error, not
    // collapse into Ok(None) — resume would otherwise treat a
    // corrupt/transient read as "no checkpoint" and StartFresh,
    // re-dispatching external effects.
    let path = std::env::temp_dir().join(format!("cp-unit-decode-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    let db = path.join("test.db");
    let conn = store::open(&db).expect("open db");

    conn.execute(
        "INSERT INTO checkpoints (run_id, stage, checkpoint_data, created_at, operation_id, remote_marker) \
         VALUES ('unit-run-decode', 'committed', x'00ff', '2024-01-01T00:00:00Z', NULL, NULL)",
        [],
    )
    .expect("seed undecodable row");

    let result = last_checkpoint_for_run(&conn, "unit-run-decode");
    assert!(
        result.is_err(),
        "undecodable row must error, got {result:?}"
    );
    let listed = checkpoint_for_run(&conn, "unit-run-decode");
    assert!(
        listed.is_err(),
        "list must not silently drop undecodable rows, got {listed:?}"
    );

    let _ = std::fs::remove_dir_all(&path);
}
