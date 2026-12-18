//! Unit tests for the checkpoint persistence functions.

use caduceus::queue::FinalizationStage;
use caduceus::state::checkpoints::{
    checkpoint_for_run, delete_checkpoints_for_run, delete_checkpoints_for_run_in,
    last_checkpoint_for_run, persist_checkpoint, CheckpointRow,
};
use caduceus::state::store;

#[test]
fn persist_and_read_back() {
    let path = std::env::temp_dir().join(format!("cp-unit-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    let db = path.join("test.db");
    let conn = store::open(&db).expect("open db");

    let run_id = "unit-run-1";
    persist_checkpoint(
        &conn,
        run_id,
        FinalizationStage::Committed,
        None,
        None,
        None,
    )
    .expect("persist");
    persist_checkpoint(&conn, run_id, FinalizationStage::Pushed, None, None, None)
        .expect("persist");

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
    persist_checkpoint(
        &conn,
        run_id,
        FinalizationStage::Pushed,
        Some(r#"{"v":1}"#),
        None,
        None,
    )
    .expect("persist v1");
    persist_checkpoint(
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
    persist_checkpoint(
        &conn,
        run_id,
        FinalizationStage::Committed,
        None,
        None,
        None,
    )
    .expect("persist");
    persist_checkpoint(&conn, run_id, FinalizationStage::Pushed, None, None, None)
        .expect("persist");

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
    persist_checkpoint(
        &conn,
        "run-a",
        FinalizationStage::Committed,
        None,
        None,
        None,
    )
    .expect("persist a1");
    persist_checkpoint(
        &conn,
        "run-a",
        FinalizationStage::Pushed,
        None,
        None,
        None,
    )
    .expect("persist a2");
    persist_checkpoint(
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
