//! Checkpoint prefix matrix plus a true-crash SIGKILL pilot.
//!
//! The `crash_*` tests below simulate crash points by persisting
//! checkpoint prefixes and querying `last_checkpoint_for_run` — no
//! process is crashed in those tests, so they pin prefix-read
//! semantics only, not recovery after an abrupt mid-stage death.
//!
//! The two `sigkill_pilot_*` tests re-enter this test binary as a
//! child process, SIGKILL it at a persistence boundary, then reopen
//! the store and assert only acked/persisted state survived.
//! SIGKILL is not power loss: the page cache survives, so fsync
//! durability is out of scope here and must not be read into these
//! results.
//!
//! 22 prefix tests: 7 stages × 3 crash points + 1 empty-run test,
//! plus the 2 SIGKILL pilot cases.
//!
//! Acceptance checks:
//!
//! **PHASE-04-AC-01** — Persisting a checkpoint and then querying
//! `last_checkpoint_for_run` returns exactly one row for that stage;
//! persisting all seven stages returns seven distinct rows; no
//! duplicate stage rows exist for the same run.

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use caduceus::state::checkpoints::FinalizationStage;
use caduceus::state::checkpoints::{checkpoint_for_run, last_checkpoint_for_run};

/// Seed a checkpoint row directly (the production write seam was
/// pruned; these tests pin the read paths).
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

// Helpers

fn db_path() -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!("cp-crash-{}-{}", std::process::id(), n));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir.join("test.db")
}

fn seed_slice(conn: &rusqlite::Connection, run_id: &str, stages: &[FinalizationStage]) {
    for stage in stages {
        seed_checkpoint(conn, run_id, *stage, None, None, None).expect("persist checkpoint");
    }
}

/// The seven stages in canonical order.
const ALL_STAGES: &[FinalizationStage] = &[
    FinalizationStage::ResultValidated,
    FinalizationStage::Committed,
    FinalizationStage::Pushed,
    FinalizationStage::PrCreated,
    FinalizationStage::Commented,
    FinalizationStage::AwaitingReview,
    FinalizationStage::Done,
];

// Empty run — no checkpoints at all

/// `last_checkpoint_for_run`, proving recovery starts fresh.
#[test]
fn crash_before_any_checkpoint_returns_none() {
    let path = db_path();
    let conn = caduceus::state::store::open(&path).expect("open db");

    let result = last_checkpoint_for_run(&conn, "no-checkpoints-run").expect("query");
    assert!(
        result.is_none(),
        "no checkpoints → last_checkpoint_for_run must return None"
    );

    conn.close().expect("close");
    let _ = fs::remove_file(&path);
}

// Crash-matrix: per-stage tests (7 stages × 3 crash points = 21 tests)
//
// Each stage has three crash-point tests:
//
// 1. crash_before_checkpoint_{stage} — no checkpoint persisted for this
//  stage → last_checkpoint returns an earlier stage (or None for the
//  first stage). This proves the crash happened before this stage's
//  checkpoint was written.
//
// 2. crash_between_checkpoint_and_effect_{stage} — the checkpoint for
//  this stage IS persisted (without previous stages), proving the
//  checkpoint survived the crash so recovery can resume from here.
//
// 3. crash_after_effect_{stage} — all stages up to and including this
//  one are persisted. last_checkpoint returns this stage, proving
//  the checkpoint is durable and recovery can skip it.

// --- ResultValidated (index 0) ---

#[test]
fn crash_before_checkpoint_result_validated() {
    let path = db_path();
    let conn = caduceus::state::store::open(&path).expect("open db");
    let run_id = "crash-before-rv";

    // No previous stages exist before ResultValidated → persist nothing.
    let result = last_checkpoint_for_run(&conn, run_id).expect("query");
    assert!(result.is_none(), "no stages persisted → last must be None");
    // Verify the current stage is NOT present.
    let rows = checkpoint_for_run(&conn, run_id).expect("query");
    assert!(rows.is_empty(), "no checkpoint exists for ResultValidated");

    conn.close().expect("close");
    let _ = fs::remove_file(&path);
}

#[test]
fn crash_between_checkpoint_and_effect_result_validated() {
    let path = db_path();
    let conn = caduceus::state::store::open(&path).expect("open db");
    let run_id = "crash-between-rv";

    seed_checkpoint(
        &conn,
        run_id,
        FinalizationStage::ResultValidated,
        None,
        None,
        None,
    )
    .expect("persist checkpoint");

    let last = last_checkpoint_for_run(&conn, run_id)
        .expect("query")
        .expect("must have a checkpoint");
    assert_eq!(last.stage, "result_validated");

    let rows = checkpoint_for_run(&conn, run_id).expect("query");
    assert_eq!(rows.len(), 1, "exactly one checkpoint for ResultValidated");

    conn.close().expect("close");
    let _ = fs::remove_file(&path);
}

#[test]
fn crash_after_effect_result_validated() {
    let path = db_path();
    let conn = caduceus::state::store::open(&path).expect("open db");
    let run_id = "crash-after-rv";

    // Persist up to and including ResultValidated.
    seed_slice(&conn, run_id, &ALL_STAGES[..=0]);

    let last = last_checkpoint_for_run(&conn, run_id)
        .expect("query")
        .expect("must have a checkpoint");
    assert_eq!(last.stage, "result_validated");

    let rows = checkpoint_for_run(&conn, run_id).expect("query");
    assert_eq!(rows.len(), 1);

    conn.close().expect("close");
    let _ = fs::remove_file(&path);
}

// --- Committed (index 1) ---

#[test]
fn crash_before_checkpoint_committed() {
    let path = db_path();
    let conn = caduceus::state::store::open(&path).expect("open db");
    let run_id = "crash-before-cm";

    // Persist only stages before Committed: [ResultValidated]
    seed_slice(&conn, run_id, &ALL_STAGES[..1]);

    let last = last_checkpoint_for_run(&conn, run_id)
        .expect("query")
        .expect("must have checkpoint from earlier stage");
    assert_eq!(
        last.stage, "result_validated",
        "crash before Committed → last must be ResultValidated"
    );
    assert_ne!(
        last.stage, "committed",
        "crash happened before Committed was persisted"
    );

    conn.close().expect("close");
    let _ = fs::remove_file(&path);
}

#[test]
fn crash_between_checkpoint_and_effect_committed() {
    let path = db_path();
    let conn = caduceus::state::store::open(&path).expect("open db");
    let run_id = "crash-between-cm";

    seed_checkpoint(
        &conn,
        run_id,
        FinalizationStage::Committed,
        None,
        None,
        None,
    )
    .expect("persist checkpoint");

    let last = last_checkpoint_for_run(&conn, run_id)
        .expect("query")
        .expect("must have a checkpoint");
    assert_eq!(last.stage, "committed");

    conn.close().expect("close");
    let _ = fs::remove_file(&path);
}

#[test]
fn crash_after_effect_committed() {
    let path = db_path();
    let conn = caduceus::state::store::open(&path).expect("open db");
    let run_id = "crash-after-cm";

    // Persist up to and including Committed.
    seed_slice(&conn, run_id, &ALL_STAGES[..=1]);

    let last = last_checkpoint_for_run(&conn, run_id)
        .expect("query")
        .expect("must have a checkpoint");
    assert_eq!(last.stage, "committed");

    let rows = checkpoint_for_run(&conn, run_id).expect("query");
    assert_eq!(rows.len(), 2);

    conn.close().expect("close");
    let _ = fs::remove_file(&path);
}

// --- Pushed (index 2) ---

#[test]
fn crash_before_checkpoint_pushed() {
    let path = db_path();
    let conn = caduceus::state::store::open(&path).expect("open db");
    let run_id = "crash-before-ps";

    // Persist only stages before Pushed: [ResultValidated, Committed]
    seed_slice(&conn, run_id, &ALL_STAGES[..2]);

    let last = last_checkpoint_for_run(&conn, run_id)
        .expect("query")
        .expect("must have checkpoint from earlier stage");
    assert_eq!(
        last.stage, "committed",
        "crash before Pushed → last must be Committed"
    );
    assert_ne!(
        last.stage, "pushed",
        "crash happened before Pushed was persisted"
    );

    conn.close().expect("close");
    let _ = fs::remove_file(&path);
}

#[test]
fn crash_between_checkpoint_and_effect_pushed() {
    let path = db_path();
    let conn = caduceus::state::store::open(&path).expect("open db");
    let run_id = "crash-between-ps";

    seed_checkpoint(&conn, run_id, FinalizationStage::Pushed, None, None, None)
        .expect("persist checkpoint");

    let last = last_checkpoint_for_run(&conn, run_id)
        .expect("query")
        .expect("must have a checkpoint");
    assert_eq!(last.stage, "pushed");

    conn.close().expect("close");
    let _ = fs::remove_file(&path);
}

#[test]
fn crash_after_effect_pushed() {
    let path = db_path();
    let conn = caduceus::state::store::open(&path).expect("open db");
    let run_id = "crash-after-ps";

    // Persist up to and including Pushed.
    seed_slice(&conn, run_id, &ALL_STAGES[..=2]);

    let last = last_checkpoint_for_run(&conn, run_id)
        .expect("query")
        .expect("must have a checkpoint");
    assert_eq!(last.stage, "pushed");

    let rows = checkpoint_for_run(&conn, run_id).expect("query");
    assert_eq!(rows.len(), 3);

    conn.close().expect("close");
    let _ = fs::remove_file(&path);
}

// --- PrCreated (index 3) ---

#[test]
fn crash_before_checkpoint_pr_created() {
    let path = db_path();
    let conn = caduceus::state::store::open(&path).expect("open db");
    let run_id = "crash-before-prc";

    seed_slice(&conn, run_id, &ALL_STAGES[..3]);

    let last = last_checkpoint_for_run(&conn, run_id)
        .expect("query")
        .expect("must have checkpoint from earlier stage");
    assert_eq!(
        last.stage, "pushed",
        "crash before PrCreated → last must be Pushed"
    );
    assert_ne!(
        last.stage, "pr_created",
        "crash happened before PrCreated was persisted"
    );

    conn.close().expect("close");
    let _ = fs::remove_file(&path);
}

#[test]
fn crash_between_checkpoint_and_effect_pr_created() {
    let path = db_path();
    let conn = caduceus::state::store::open(&path).expect("open db");
    let run_id = "crash-between-prc";

    seed_checkpoint(
        &conn,
        run_id,
        FinalizationStage::PrCreated,
        None,
        None,
        None,
    )
    .expect("persist checkpoint");

    let last = last_checkpoint_for_run(&conn, run_id)
        .expect("query")
        .expect("must have a checkpoint");
    assert_eq!(last.stage, "pr_created");

    conn.close().expect("close");
    let _ = fs::remove_file(&path);
}

#[test]
fn crash_after_effect_pr_created() {
    let path = db_path();
    let conn = caduceus::state::store::open(&path).expect("open db");
    let run_id = "crash-after-prc";

    seed_slice(&conn, run_id, &ALL_STAGES[..=3]);

    let last = last_checkpoint_for_run(&conn, run_id)
        .expect("query")
        .expect("must have a checkpoint");
    assert_eq!(last.stage, "pr_created");

    let rows = checkpoint_for_run(&conn, run_id).expect("query");
    assert_eq!(rows.len(), 4);

    conn.close().expect("close");
    let _ = fs::remove_file(&path);
}

// --- Commented (index 4) ---

#[test]
fn crash_before_checkpoint_commented() {
    let path = db_path();
    let conn = caduceus::state::store::open(&path).expect("open db");
    let run_id = "crash-before-co";

    seed_slice(&conn, run_id, &ALL_STAGES[..4]);

    let last = last_checkpoint_for_run(&conn, run_id)
        .expect("query")
        .expect("must have checkpoint from earlier stage");
    assert_eq!(
        last.stage, "pr_created",
        "crash before Commented → last must be PrCreated"
    );
    assert_ne!(
        last.stage, "commented",
        "crash happened before Commented was persisted"
    );

    conn.close().expect("close");
    let _ = fs::remove_file(&path);
}

#[test]
fn crash_between_checkpoint_and_effect_commented() {
    let path = db_path();
    let conn = caduceus::state::store::open(&path).expect("open db");
    let run_id = "crash-between-co";

    seed_checkpoint(
        &conn,
        run_id,
        FinalizationStage::Commented,
        None,
        None,
        None,
    )
    .expect("persist checkpoint");

    let last = last_checkpoint_for_run(&conn, run_id)
        .expect("query")
        .expect("must have a checkpoint");
    assert_eq!(last.stage, "commented");

    conn.close().expect("close");
    let _ = fs::remove_file(&path);
}

#[test]
fn crash_after_effect_commented() {
    let path = db_path();
    let conn = caduceus::state::store::open(&path).expect("open db");
    let run_id = "crash-after-co";

    seed_slice(&conn, run_id, &ALL_STAGES[..=4]);

    let last = last_checkpoint_for_run(&conn, run_id)
        .expect("query")
        .expect("must have a checkpoint");
    assert_eq!(last.stage, "commented");

    let rows = checkpoint_for_run(&conn, run_id).expect("query");
    assert_eq!(rows.len(), 5);

    conn.close().expect("close");
    let _ = fs::remove_file(&path);
}

// --- AwaitingReview (index 5) ---

#[test]
fn crash_before_checkpoint_awaiting_review() {
    let path = db_path();
    let conn = caduceus::state::store::open(&path).expect("open db");
    let run_id = "crash-before-ar";

    seed_slice(&conn, run_id, &ALL_STAGES[..5]);

    let last = last_checkpoint_for_run(&conn, run_id)
        .expect("query")
        .expect("must have checkpoint from earlier stage");
    assert_eq!(
        last.stage, "commented",
        "crash before AwaitingReview → last must be Commented"
    );
    assert_ne!(
        last.stage, "awaiting_review",
        "crash happened before AwaitingReview was persisted"
    );

    conn.close().expect("close");
    let _ = fs::remove_file(&path);
}

#[test]
fn crash_between_checkpoint_and_effect_awaiting_review() {
    let path = db_path();
    let conn = caduceus::state::store::open(&path).expect("open db");
    let run_id = "crash-between-ar";

    seed_checkpoint(
        &conn,
        run_id,
        FinalizationStage::AwaitingReview,
        None,
        None,
        None,
    )
    .expect("persist checkpoint");

    let last = last_checkpoint_for_run(&conn, run_id)
        .expect("query")
        .expect("must have a checkpoint");
    assert_eq!(last.stage, "awaiting_review");

    conn.close().expect("close");
    let _ = fs::remove_file(&path);
}

#[test]
fn crash_after_effect_awaiting_review() {
    let path = db_path();
    let conn = caduceus::state::store::open(&path).expect("open db");
    let run_id = "crash-after-ar";

    seed_slice(&conn, run_id, &ALL_STAGES[..=5]);

    let last = last_checkpoint_for_run(&conn, run_id)
        .expect("query")
        .expect("must have a checkpoint");
    assert_eq!(last.stage, "awaiting_review");

    let rows = checkpoint_for_run(&conn, run_id).expect("query");
    assert_eq!(rows.len(), 6);

    conn.close().expect("close");
    let _ = fs::remove_file(&path);
}

// --- Done (index 6) ---

#[test]
fn crash_before_checkpoint_done() {
    let path = db_path();
    let conn = caduceus::state::store::open(&path).expect("open db");
    let run_id = "crash-before-dn";

    seed_slice(&conn, run_id, &ALL_STAGES[..6]);

    let last = last_checkpoint_for_run(&conn, run_id)
        .expect("query")
        .expect("must have checkpoint from earlier stage");
    assert_eq!(
        last.stage, "awaiting_review",
        "crash before Done → last must be AwaitingReview"
    );
    assert_ne!(
        last.stage, "done",
        "crash happened before Done was persisted"
    );

    conn.close().expect("close");
    let _ = fs::remove_file(&path);
}

#[test]
fn crash_between_checkpoint_and_effect_done() {
    let path = db_path();
    let conn = caduceus::state::store::open(&path).expect("open db");
    let run_id = "crash-between-dn";

    seed_checkpoint(&conn, run_id, FinalizationStage::Done, None, None, None)
        .expect("persist checkpoint");

    let last = last_checkpoint_for_run(&conn, run_id)
        .expect("query")
        .expect("must have a checkpoint");
    assert_eq!(last.stage, "done");

    conn.close().expect("close");
    let _ = fs::remove_file(&path);
}

#[test]
fn crash_after_effect_done() {
    let path = db_path();
    let conn = caduceus::state::store::open(&path).expect("open db");
    let run_id = "crash-after-dn";

    // Persist all seven stages.
    seed_slice(&conn, run_id, ALL_STAGES);

    let last = last_checkpoint_for_run(&conn, run_id)
        .expect("query")
        .expect("must have a checkpoint");
    assert_eq!(last.stage, "done");

    let rows = checkpoint_for_run(&conn, run_id).expect("query");
    assert_eq!(rows.len(), 7);

    conn.close().expect("close");
    let _ = fs::remove_file(&path);
}

// --- True-crash SIGKILL pilot (2 cases) ---
//
// The child is this same test binary re-entered with `--exact <test>`
// and a role env var. It prints a line-buffered marker at the exact
// persistence boundary and parks with a bounded self-timeout; the
// parent reads to the marker, SIGKILLs the child (`Child::kill` — no
// destructors, no graceful close), waits, reopens the same store, and
// asserts only acked/persisted state survived. SIGKILL is not power
// loss (the page cache survives), so fsync durability is out of scope.
// These tests are deliberately not `#[ignore]`: an ignored crash test
// silently stops testing, and two fast cases are cheap enough to gate.

const PILOT_ENV_DB: &str = "CADUCEUS_CRASH_PILOT_DB";
const PILOT_ENV_RUN: &str = "CADUCEUS_CRASH_PILOT_RUN";
const PILOT_ENV_STAGE: &str = "CADUCEUS_CRASH_PILOT_STAGE";
const PILOT_ENV_MODE: &str = "CADUCEUS_CRASH_PILOT_MODE";
const PILOT_MARKER: &str = "CADUCEUS_CRASH_PILOT_MARKER";
const PILOT_CHILD_PARK: Duration = Duration::from_secs(60);
const PILOT_MARKER_DEADLINE: Duration = Duration::from_secs(30);

fn pilot_stage_by_name(name: &str) -> FinalizationStage {
    match name {
        "result_validated" => FinalizationStage::ResultValidated,
        "committed" => FinalizationStage::Committed,
        "pushed" => FinalizationStage::Pushed,
        "pr_created" => FinalizationStage::PrCreated,
        "commented" => FinalizationStage::Commented,
        "awaiting_review" => FinalizationStage::AwaitingReview,
        "done" => FinalizationStage::Done,
        other => panic!("unknown pilot stage {other:?}"),
    }
}

/// Child-side entry: when the pilot env vars are set, act out the
/// crash-point role and park until the parent SIGKILLs us. Returns
/// immediately in the parent process (no env vars set).
fn pilot_child_if_requested() {
    let Some(db) = std::env::var_os(PILOT_ENV_DB) else {
        return;
    };
    let run_id = std::env::var(PILOT_ENV_RUN).expect("pilot run id env");
    let stage_name = std::env::var(PILOT_ENV_STAGE).expect("pilot stage env");
    let mode = std::env::var(PILOT_ENV_MODE).expect("pilot mode env");
    let conn = caduceus::state::store::open(Path::new(&db)).expect("child open db");

    if mode == "before_persist" {
        println!("{PILOT_MARKER} before_persist stage={stage_name}");
        use std::io::Write as _;
        let _ = std::io::stdout().flush();
        pilot_park_child();
    }

    seed_checkpoint(
        &conn,
        &run_id,
        pilot_stage_by_name(&stage_name),
        None,
        None,
        None,
    )
    .expect("child persist checkpoint");
    println!("{PILOT_MARKER} persisted={stage_name}");
    use std::io::Write as _;
    let _ = std::io::stdout().flush();
    pilot_park_child();
}

/// Park until SIGKILLed, with a bounded self-timeout so a leaked
/// child can never hang the gate.
fn pilot_park_child() -> ! {
    let deadline = Instant::now() + PILOT_CHILD_PARK;
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    std::process::exit(0);
}

/// Kills and reaps the child on every exit path, including panics.
struct PilotChildGuard(Option<Child>);

impl Drop for PilotChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn pilot_spawn(
    test_name: &str,
    db: &Path,
    run_id: &str,
    stage: &str,
    mode: &str,
) -> (PilotChildGuard, mpsc::Receiver<String>) {
    let exe = std::env::current_exe().expect("current exe");
    let mut child = Command::new(exe)
        .args(["--exact", test_name, "--nocapture"])
        .env(PILOT_ENV_DB, db)
        .env(PILOT_ENV_RUN, run_id)
        .env(PILOT_ENV_STAGE, stage)
        .env(PILOT_ENV_MODE, mode)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn pilot child");
    let stdout = child.stdout.take().expect("child stdout");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines() {
            match line {
                Ok(line) => {
                    if tx.send(line).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    (PilotChildGuard(Some(child)), rx)
}

/// Read child stdout until the marker line, bounded by a deadline.
fn pilot_read_marker(rx: &mpsc::Receiver<String>) -> String {
    let deadline = Instant::now() + PILOT_MARKER_DEADLINE;
    loop {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .expect("pilot marker deadline exceeded");
        match rx.recv_timeout(remaining) {
            Ok(line) => {
                if line.contains(PILOT_MARKER) {
                    return line;
                }
            }
            Err(e) => panic!("waiting for pilot marker: {e}"),
        }
    }
}

/// SIGKILL the child and assert the abnormal (signal) exit.
fn pilot_kill_and_assert_sigkill(guard: &mut PilotChildGuard) {
    let mut child = guard.0.take().expect("pilot child still owned");
    child.kill().expect("SIGKILL pilot child");
    let status = child.wait().expect("wait pilot child");
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(
            status.signal(),
            Some(9),
            "pilot child must die by SIGKILL, got status {status}"
        );
    }
    #[cfg(not(unix))]
    assert!(!status.success(), "pilot child must not exit cleanly");
}

fn pilot_seed(db: &Path, run_id: &str, stages: &[FinalizationStage]) {
    let conn = caduceus::state::store::open(db).expect("seed open db");
    seed_slice(&conn, run_id, stages);
    conn.close().expect("seed close");
}

fn pilot_reopen_rows(db: &Path, run_id: &str) -> Vec<String> {
    let conn = caduceus::state::store::open(db).expect("reopen db after kill");
    let rows: Vec<String> = checkpoint_for_run(&conn, run_id)
        .expect("query after kill")
        .into_iter()
        .map(|row| row.stage)
        .collect();
    conn.close().expect("reopen close");
    rows
}

#[test]
fn sigkill_pilot_persisted_checkpoint_survives_kill() {
    pilot_child_if_requested();

    let path = db_path();
    let run_id = "sigkill-pilot-after-persist";
    pilot_seed(&path, run_id, &ALL_STAGES[..1]); // ResultValidated

    let (mut guard, rx) = pilot_spawn(
        "sigkill_pilot_persisted_checkpoint_survives_kill",
        &path,
        run_id,
        "committed",
        "after_persist",
    );
    let marker = pilot_read_marker(&rx);
    assert!(
        marker.contains("persisted=committed"),
        "unexpected pilot marker: {marker}"
    );
    pilot_kill_and_assert_sigkill(&mut guard);

    let stages = pilot_reopen_rows(&path, run_id);
    assert_eq!(
        stages,
        vec!["result_validated", "committed"],
        "only acked/persisted checkpoints may survive the SIGKILL"
    );
    assert!(
        !stages.iter().any(|s| s == "pushed"),
        "no phantom effect may appear after the kill: {stages:?}"
    );

    if let Some(dir) = path.parent() {
        let _ = fs::remove_dir_all(dir);
    }
}

#[test]
fn sigkill_pilot_kill_before_persist_keeps_previous_stage() {
    pilot_child_if_requested();

    let path = db_path();
    let run_id = "sigkill-pilot-before-persist";
    pilot_seed(&path, run_id, &ALL_STAGES[..2]); // ResultValidated, Committed

    let (mut guard, rx) = pilot_spawn(
        "sigkill_pilot_kill_before_persist_keeps_previous_stage",
        &path,
        run_id,
        "pushed",
        "before_persist",
    );
    let marker = pilot_read_marker(&rx);
    assert!(
        marker.contains("before_persist stage=pushed"),
        "unexpected pilot marker: {marker}"
    );
    pilot_kill_and_assert_sigkill(&mut guard);

    let stages = pilot_reopen_rows(&path, run_id);
    assert_eq!(
        stages,
        vec!["result_validated", "committed"],
        "previous stage must remain last when killed before persist"
    );
    assert!(
        !stages.iter().any(|s| s == "pushed"),
        "the un-persisted stage must be absent after the kill: {stages:?}"
    );

    if let Some(dir) = path.parent() {
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let _ = fs::remove_file(entry.path());
            }
        }
        let _ = fs::remove_dir(dir);
    }
}
