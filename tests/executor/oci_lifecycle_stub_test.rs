//! Lifecycle wait-cancellation and bounded diagnostic-capture tests
//! driven by a stub OCI engine (tasks 11.1 / 11.3).
//!
//! The lifecycle invokes the engine binary by name (`docker`), so
//! these tests prepend a stub-script directory to `PATH` and drive
//! the canonical lifecycle end-to-end without a real container engine:
//!
//! - wait cancellation from the **watchdog token** falls through
//!   stop → capture → rm and reports disk pressure with no leaked
//!   container (state reaches `Removed`);
//! - wait cancellation from the **daemon shutdown token** reports a
//!   cancelled executor outcome after fresh-token cleanup confirms
//!   removal;
//! - over-cap engine logs are persisted bounded (≤ 1 MiB + marker)
//!   under `<state_dir>/oci-runs/<run_id>/engine.log` with a
//!   truncation marker.
//!
//! Every test mutates the process `PATH`, so all tests in this binary
//! are `#[serial]` (exclusive among themselves; other test binaries
//! run in separate processes with their own environment).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use serial_test::serial;
use tokio_util::sync::CancellationToken;

use caduceus::executor::oci_lifecycle;
use caduceus::executor::sandbox_spec::{resolve, SandboxEngine};
use caduceus::executor::ExecutorSpec;
use caduceus::github::issue::IssueKey;
use caduceus::infra::config::Config;
use caduceus::infra::error::CaduceusResult;
use caduceus::infra::logging::build_test_subscriber;
use caduceus::state::oci_run::{ContainerRunRow, OciLifecycleState, OciRunState};

#[path = "../fixtures/mod.rs"]
mod fixtures;
use fixtures::{tempdir, write_executable_script};

// Shared support module; items unused in this binary are normal.
#[allow(dead_code)]
mod support;

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

struct FakeOciRunState {
    rows: Mutex<Vec<ContainerRunRow>>,
}

impl FakeOciRunState {
    fn new() -> Self {
        Self {
            rows: Mutex::new(Vec::new()),
        }
    }
}

impl OciRunState for FakeOciRunState {
    fn insert(&self, row: &ContainerRunRow) -> CaduceusResult<()> {
        self.rows.lock().unwrap().push(row.clone());
        Ok(())
    }

    fn update_state(&self, run_id: &str, state: &OciLifecycleState) -> CaduceusResult<()> {
        if let Some(row) = self
            .rows
            .lock()
            .unwrap()
            .iter_mut()
            .find(|r| r.run_id == run_id)
        {
            row.state = state.clone();
        }
        Ok(())
    }

    fn update_container_id(&self, run_id: &str, container_id: &str) -> CaduceusResult<()> {
        if let Some(row) = self
            .rows
            .lock()
            .unwrap()
            .iter_mut()
            .find(|r| r.run_id == run_id)
        {
            row.container_id = Some(container_id.to_string());
        }
        Ok(())
    }

    fn list_by_daemon_id(&self, daemon_id: &str) -> CaduceusResult<Vec<ContainerRunRow>> {
        Ok(self
            .rows
            .lock()
            .unwrap()
            .iter()
            .filter(|row| row.daemon_id == daemon_id)
            .cloned()
            .collect())
    }

    fn list_pending_reconciliation(&self) -> CaduceusResult<Vec<ContainerRunRow>> {
        Ok(self
            .rows
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.state == OciLifecycleState::PendingReconciliation)
            .cloned()
            .collect())
    }

    fn get(&self, run_id: &str) -> CaduceusResult<Option<ContainerRunRow>> {
        Ok(self
            .rows
            .lock()
            .unwrap()
            .iter()
            .find(|r| r.run_id == run_id)
            .cloned())
    }

    fn delete(&self, run_id: &str) -> CaduceusResult<()> {
        self.rows.lock().unwrap().retain(|r| r.run_id != run_id);
        Ok(())
    }
}

fn test_spec(run_id: &str) -> ExecutorSpec {
    ExecutorSpec {
        self_exe: Path::new("/usr/bin/caduceus").to_path_buf(),
        target: caduceus::executor::WorkTarget::Issue(caduceus::executor::IssueWorkTarget {
            key: IssueKey::parse("owner/repo#1").expect("valid key"),
            title: "title".to_string(),
            body: "body".to_string(),
            labels: Vec::new(),
            branch_name: "automation/issue-1".to_string(),
        }),
        worktree: Path::new("/tmp/worktree").to_path_buf(),
        run_id: run_id.to_string(),
        context_json: r#"{"x":1}"#.to_string(),
        cancellation: CancellationToken::new(),
    }
}

fn create_argv() -> Vec<String> {
    vec![
        "docker".to_string(),
        "create".to_string(),
        "caduceus-worker@sha256:0000000000000000000000000000000000000000000000000000000000000000"
            .to_string(),
        "bridge.py".to_string(),
    ]
}

async fn run_lifecycle(
    cfg: &Config,
    input: &ExecutorSpec,
    state: Arc<FakeOciRunState>,
    cancel: CancellationToken,
    pressure: CancellationToken,
) -> CaduceusResult<caduceus::executor::SupervisorOutcome> {
    let worktree = cfg
        .workdir_base
        .join("owner")
        .join("repo")
        .join(&input.run_id);
    let facts = support::runtime_facts(cfg, &input.run_id, &worktree);
    let resolved = resolve(cfg.sandbox(), &facts, input).expect("sandbox resolves");
    let adapter = oci_lifecycle::OciAdapter::new(
        SandboxEngine::Docker,
        state,
        cfg.state_dir.clone(),
        facts.daemon_id,
        input.target.display(),
        "test-command-sha".to_string(),
        create_argv(),
        None,
    );
    oci_lifecycle::run_oci_lifecycle(
        &resolved,
        &adapter,
        &oci_lifecycle::LifecycleTimeouts::from_config(cfg),
        cancel,
        pressure,
    )
    .await
}

#[tokio::test]
#[serial]
async fn canonical_lifecycle_runs_end_to_end() {
    let cfg = Config::test_defaults(Path::new("/tmp"));
    let stub = StubEngine::new();
    let state = std::sync::Arc::new(FakeOciRunState::new());
    let input = test_spec("stub-canonical-lifecycle");
    let worktree = cfg
        .workdir_base
        .join("owner")
        .join("repo")
        .join(&input.run_id);
    let facts = support::runtime_facts(&cfg, &input.run_id, &worktree);
    let resolved = resolve(cfg.sandbox(), &facts, &input).expect("sandbox resolves");
    let adapter = oci_lifecycle::OciAdapter::new(
        SandboxEngine::Docker,
        state.clone(),
        cfg.state_dir.clone(),
        "test-daemon".to_string(),
        input.target.display(),
        "test-command-sha".to_string(),
        create_argv(),
        None,
    );

    let outcome = oci_lifecycle::run_oci_lifecycle(
        &resolved,
        &adapter,
        &oci_lifecycle::LifecycleTimeouts::from_config(&cfg),
        CancellationToken::new(),
        CancellationToken::new(),
    )
    .await
    .expect("canonical lifecycle succeeds");
    assert_eq!(outcome.status, 0);
    assert!(stub.removed.exists());
    assert_eq!(
        state.get(&input.run_id).expect("get").expect("row").state,
        OciLifecycleState::Removed
    );
}

#[tokio::test]
#[serial]
async fn container_id_is_persisted_before_start_failure() {
    let cfg = Config::test_defaults(Path::new("/tmp"));
    let _stub = StubEngine::new();
    std::env::set_var("STUB_START_FAIL", "1");
    let state = Arc::new(FakeOciRunState::new());
    let spec = test_spec("stub-start-failure");
    let error = run_lifecycle(
        &cfg,
        &spec,
        state.clone(),
        CancellationToken::new(),
        CancellationToken::new(),
    )
    .await
    .expect_err("start failure must be surfaced");
    assert!(format!("{error:?}").contains("OciStartFailed"));
    assert_eq!(
        state
            .get("stub-start-failure")
            .expect("get")
            .expect("row")
            .container_id
            .as_deref(),
        Some("stub-container-000")
    );
}

/// Blocking commands must exec the sleeper so killing the engine PID also ends the delay.
/// - `STUB_WAIT_SLEEP`: hold the pipes open after writing the status. `Command::output`
///   waits for exit, so cancellation can still win and a normal exit remains parseable.
/// - `STUB_WAIT_EXIT`: exit code `wait` prints (default `0`);
/// - `STUB_WAIT_FAIL`: when set, `wait` prints a marker to stderr
///   and exits 1 (engine CLI failure arm);
/// - `STUB_LOG_TEXT`: line `logs` emits to stderr before any hang
///   (default "stub engine log line");
/// - `STUB_LOG_TAIL_TEXT`: extra line `logs` emits after the bulk
///   output (end-of-log marker for the >cap tail);
/// - `STUB_LOG_BYTES`: byte count `logs` emits (over-feeds the
///   diagnostic capture when large);
/// - `STUB_LOGS_HANG`: hold both pipes open after optional log text instead of bulk output.
/// - `STUB_LOGS_HANG_AFTER_EOF`: close both pipes but keep the child alive.
const STUB_SCRIPT: &str = r#"#!/bin/sh
DIR="$(dirname "$0")"
case "$1" in
  create) echo "stub-container-000" ;;
  start) touch "$DIR/started"; if [ -n "$STUB_START_FAIL" ]; then exit 1; fi ;;
  wait)
    if [ -n "$STUB_WAIT_FAIL" ]; then echo "wait-boom-marker" >&2; exit 1; fi
    echo "${STUB_WAIT_EXIT:-0}"
    if [ -n "$STUB_WAIT_SLEEP" ]; then exec sleep "$STUB_WAIT_SLEEP"; fi ;;
  ps) if [ -n "$STUB_PS_OUTPUT" ]; then printf "%s\n" "$STUB_PS_OUTPUT"; fi ;;
  stop) touch "$DIR/stopped"; printf '%s\n' "$*" >> "$DIR/stop.log"; if [ -n "$STUB_STOP_FAIL" ]; then exit 1; fi ;;
  kill) touch "$DIR/killed"; if [ -n "$STUB_KILL_FAIL" ]; then exit 1; fi ;;
  rm) touch "$DIR/removed"; printf '%s\n' "$*" >> "$DIR/rm.log"; if [ -n "$STUB_RM_FAIL" ]; then exit 1; fi ;;
  inspect)
    if [ -n "$STUB_INSPECT_PRESENT" ]; then echo "container still present"; else echo "container not found" >&2; exit 1; fi ;;
  logs)
    if [ -n "$STUB_LOGS_HANG_AFTER_EOF" ]; then exec sleep 60 1>&- 2>&-; fi
    if [ -n "$STUB_LOG_TEXT" ]; then echo "$STUB_LOG_TEXT" >&2; fi
    if [ -n "$STUB_LOGS_HANG" ]; then exec sleep "$STUB_LOGS_HANG"; fi
    if [ -n "$STUB_LOG_BYTES" ]; then
      if [ "$STUB_LOG_BYTES" -gt 0 ] 2>/dev/null; then
        head -c "$STUB_LOG_BYTES" /dev/zero | tr '\0' 'x'
      fi
    elif [ -z "$STUB_LOG_TEXT" ]; then
      echo "stub engine log line"
    fi
    if [ -n "$STUB_LOG_TAIL_TEXT" ]; then echo "$STUB_LOG_TAIL_TEXT" >&2; fi ;;
  *) exit 0 ;;
esac
"#;

/// Prepends a stub-engine directory to `PATH` and restores the
/// original on drop. Also clears the stub's tuning env vars on drop.
struct StubEngine {
    _dir: tempfile::TempDir,
    started: PathBuf,
    stopped: PathBuf,
    killed: PathBuf,
    removed: PathBuf,
    stop_log: PathBuf,
    rm_log: PathBuf,
}

impl StubEngine {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("stub tempdir");
        write_executable_script(dir.path(), "docker", STUB_SCRIPT);
        let path = std::env::var("PATH").unwrap_or_default();
        std::env::set_var("PATH", format!("{}:{path}", dir.path().display()));
        Self {
            started: dir.path().join("started"),
            stopped: dir.path().join("stopped"),
            killed: dir.path().join("killed"),
            removed: dir.path().join("removed"),
            stop_log: dir.path().join("stop.log"),
            rm_log: dir.path().join("rm.log"),
            _dir: dir,
        }
    }
}

impl Drop for StubEngine {
    fn drop(&mut self) {
        // Rebuild PATH without the stub dir (best-effort restore).
        // The tempdir removal alone already breaks the stub, but a
        // clean PATH keeps later serial tests honest.
        if let Ok(path) = std::env::var("PATH") {
            let stub_dir = self._dir.path().to_string_lossy().to_string();
            let filtered: Vec<&str> = path.split(':').filter(|p| *p != stub_dir).collect();
            std::env::set_var("PATH", filtered.join(":"));
        }
        std::env::remove_var("STUB_WAIT_SLEEP");
        std::env::remove_var("STUB_WAIT_EXIT");
        std::env::remove_var("STUB_WAIT_FAIL");
        std::env::remove_var("STUB_LOG_TEXT");
        std::env::remove_var("STUB_LOG_TAIL_TEXT");
        std::env::remove_var("STUB_LOG_BYTES");
        std::env::remove_var("STUB_LOGS_HANG");
        std::env::remove_var("STUB_LOGS_HANG_AFTER_EOF");
        std::env::remove_var("STUB_STOP_FAIL");
        std::env::remove_var("STUB_START_FAIL");
        std::env::remove_var("STUB_KILL_FAIL");
        std::env::remove_var("STUB_RM_FAIL");
        std::env::remove_var("STUB_INSPECT_PRESENT");
        std::env::remove_var("STUB_PS_OUTPUT");
    }
}

/// Poll for a marker file with a bounded budget (the stub creates
/// markers synchronously, so a couple of seconds is generous). If the
/// lifecycle finishes before the marker appears, panic with its result
/// — that is a real failure, not a timing miss.
async fn wait_for_marker(
    marker: &Path,
    budget: Duration,
    lifecycle_result: &mut tokio::sync::mpsc::Receiver<String>,
) {
    let started = std::time::Instant::now();
    loop {
        if marker.exists() {
            return;
        }
        if let Ok(result) = lifecycle_result.try_recv() {
            panic!("lifecycle finished before the start marker appeared: {result}");
        }
        assert!(
            started.elapsed() < budget,
            "stub engine never reached the start step"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Poll for heartbeat content with a bounded budget. The
/// stub's started marker fires inside the engine `start`
/// command, but the lifecycle writes the initial heartbeat
/// only after `start` returns (state update + dirs +
/// atomic rename), so marker-then-read races under load.
/// When `previous` is set, additionally wait until
/// the content changes (the refresh-cadence write). If the
/// lifecycle finishes first, panic with its result — a real
/// failure, not a timing miss.
async fn wait_for_heartbeat(
    path: &Path,
    previous: Option<&str>,
    budget: Duration,
    lifecycle_result: &mut tokio::sync::mpsc::Receiver<String>,
) -> String {
    let started = std::time::Instant::now();
    loop {
        if let Ok(content) = std::fs::read_to_string(path) {
            if previous != Some(content.as_str()) {
                return content;
            }
        }
        if let Ok(result) = lifecycle_result.try_recv() {
            panic!("lifecycle finished before the heartbeat condition was met: {result}");
        }
        assert!(
            started.elapsed() < budget,
            "heartbeat condition never met at {}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn engine_log_path(cfg: &Config, run_id: &str) -> PathBuf {
    cfg.state_dir
        .join("oci-runs")
        .join(run_id)
        .join("engine.log")
}

#[tokio::test]
#[serial]
async fn heartbeat_refreshes_during_oci_wait_and_stops_after_resolution() {
    let cfg = Config::test_defaults(Path::new("/tmp"));
    let stub = StubEngine::new();
    std::env::set_var("STUB_WAIT_SLEEP", "10");
    let state = std::sync::Arc::new(FakeOciRunState::new());
    let spec = test_spec("stub-heartbeat-refresh");
    let watchdog = CancellationToken::new();

    let (result_tx, mut result_rx) = tokio::sync::mpsc::channel(1);
    let lifecycle = tokio::spawn({
        let cfg = cfg.clone();
        let state = std::sync::Arc::clone(&state);
        let watchdog = watchdog.clone();
        async move {
            let outcome =
                run_lifecycle(&cfg, &spec, state, CancellationToken::new(), watchdog).await;
            let _ = result_tx.send(format!("{outcome:?}")).await;
            outcome
        }
    });

    wait_for_marker(&stub.started, Duration::from_secs(10), &mut result_rx).await;
    let heartbeat = cfg.state_dir.join("runs/stub-heartbeat-refresh.heartbeat");
    let first = wait_for_heartbeat(&heartbeat, None, Duration::from_secs(10), &mut result_rx).await;
    let refreshed = wait_for_heartbeat(
        &heartbeat,
        Some(&first),
        Duration::from_secs(10),
        &mut result_rx,
    )
    .await;
    assert_ne!(
        first, refreshed,
        "OCI heartbeat must refresh at the trusted cadence"
    );

    watchdog.cancel();
    let outcome = lifecycle
        .await
        .expect("lifecycle task joins")
        .expect("cleanup completes");
    assert!(outcome.disk_pressure, "unexpected outcome: {outcome:?}");
    assert!(
        !heartbeat.exists(),
        "heartbeat must stop and be removed after resolution"
    );
}

#[tokio::test]
#[serial]
async fn teardown_escalates_and_requires_confirmed_absence() {
    let cfg = Config::test_defaults(Path::new("/tmp"));
    let stub = StubEngine::new();
    std::env::set_var("STUB_WAIT_SLEEP", "10");
    std::env::set_var("STUB_STOP_FAIL", "1");
    std::env::set_var("STUB_KILL_FAIL", "1");
    let state = std::sync::Arc::new(FakeOciRunState::new());
    let spec = test_spec("stub-teardown-escalation");
    let watchdog = CancellationToken::new();
    let (result_tx, mut result_rx) = tokio::sync::mpsc::channel(1);
    let lifecycle = tokio::spawn({
        let cfg = cfg.clone();
        let state = std::sync::Arc::clone(&state);
        let watchdog = watchdog.clone();
        async move {
            let outcome =
                run_lifecycle(&cfg, &spec, state, CancellationToken::new(), watchdog).await;
            let _ = result_tx.send(format!("{outcome:?}")).await;
            outcome
        }
    });
    wait_for_marker(&stub.started, Duration::from_secs(10), &mut result_rx).await;
    watchdog.cancel();
    let outcome = lifecycle
        .await
        .expect("lifecycle task joins")
        .expect("cleanup completes");
    assert!(outcome.disk_pressure, "unexpected outcome: {outcome:?}");
    assert!(stub.stopped.exists());
    assert!(stub.killed.exists());
    assert!(stub.removed.exists());
    assert_eq!(
        state
            .get("stub-teardown-escalation")
            .expect("get")
            .expect("row")
            .state,
        OciLifecycleState::Removed
    );

    let cfg = Config::test_defaults(Path::new("/tmp"));
    let stub = StubEngine::new();
    std::env::set_var("STUB_WAIT_SLEEP", "10");
    std::env::set_var("STUB_INSPECT_PRESENT", "1");
    let state = std::sync::Arc::new(FakeOciRunState::new());
    let spec = test_spec("stub-teardown-pending");
    let watchdog = CancellationToken::new();
    let (result_tx, mut result_rx) = tokio::sync::mpsc::channel(1);
    let lifecycle = tokio::spawn({
        let cfg = cfg.clone();
        let state = std::sync::Arc::clone(&state);
        let watchdog = watchdog.clone();
        async move {
            let outcome =
                run_lifecycle(&cfg, &spec, state, CancellationToken::new(), watchdog).await;
            let _ = result_tx.send(format!("{outcome:?}")).await;
            outcome
        }
    });
    wait_for_marker(&stub.started, Duration::from_secs(10), &mut result_rx).await;
    watchdog.cancel();
    let outcome = lifecycle
        .await
        .expect("lifecycle task joins")
        .expect("cleanup completes");
    assert!(outcome.disk_pressure, "unexpected outcome: {outcome:?}");
    assert_eq!(
        state
            .get("stub-teardown-pending")
            .expect("get")
            .expect("row")
            .state,
        OciLifecycleState::PendingReconciliation
    );
}

fn reconciliation_row(
    run_id: &str,
    container_id: Option<&str>,
    state: OciLifecycleState,
) -> ContainerRunRow {
    ContainerRunRow {
        run_id: run_id.to_string(),
        container_id: container_id.map(str::to_string),
        state,
        engine: "Docker".to_string(),
        created_at: "2026-01-01T00:00:00Z".to_string(),
        updated_at: "2026-01-01T00:00:00Z".to_string(),
        daemon_id: "test-daemon".to_string(),
        issue_id: "owner/repo#1".to_string(),
        worker_command_sha256: "test-command-sha".to_string(),
    }
}

#[tokio::test]
#[serial]
async fn startup_reconciliation_repairs_rows_and_removes_orphans() {
    let cfg = Config::test_defaults(Path::new("/tmp"));
    let stub = StubEngine::new();
    let state = Arc::new(FakeOciRunState::new());

    // A labeled container without a row is an orphan and must use the
    // same stop -> kill -> rm path as an active lifecycle.
    std::env::set_var(
        "STUB_PS_OUTPUT",
        "orphan-container\ttest-daemon\torphan-run",
    );
    std::env::set_var("STUB_STOP_FAIL", "1");
    std::env::set_var("STUB_KILL_FAIL", "1");
    oci_lifecycle::reconcile_installation(
        &cfg,
        Arc::clone(&state) as Arc<dyn OciRunState>,
        "test-daemon",
        CancellationToken::new(),
    )
    .await
    .expect("orphan reconciliation");
    assert!(stub.stopped.exists(), "orphan stop must be attempted");
    assert!(stub.killed.exists(), "orphan stop must escalate to kill");
    assert!(stub.removed.exists(), "orphan must be force removed");

    // A restarted non-terminal row with no persisted ID adopts the ID
    // from the caduceus.run_id label before teardown.
    std::env::set_var(
        "STUB_PS_OUTPUT",
        "repair-container\ttest-daemon\trepair-run",
    );
    state
        .insert(&reconciliation_row(
            "repair-run",
            None,
            OciLifecycleState::Running,
        ))
        .expect("insert repair row");
    oci_lifecycle::reconcile_installation(
        &cfg,
        Arc::clone(&state) as Arc<dyn OciRunState>,
        "test-daemon",
        CancellationToken::new(),
    )
    .await
    .expect("row repair reconciliation");
    let repaired = state
        .get("repair-run")
        .expect("get repaired row")
        .expect("repaired row exists");
    assert_eq!(repaired.container_id.as_deref(), Some("repair-container"));
    assert_eq!(repaired.state, OciLifecycleState::Removed);
}

#[tokio::test]
#[serial]
async fn reconciliation_confirms_pending_absence_before_resolving() {
    let cfg = Config::test_defaults(Path::new("/tmp"));
    let _stub = StubEngine::new();
    let state = Arc::new(FakeOciRunState::new());
    state
        .insert(&reconciliation_row(
            "pending-confirmation",
            Some("pending-container"),
            OciLifecycleState::PendingReconciliation,
        ))
        .expect("insert pending row");

    // The engine still reports the container: a failed rm must not be
    // interpreted as a confirmed absence, and the row remains pending.
    std::env::set_var("STUB_INSPECT_PRESENT", "1");
    oci_lifecycle::reconcile_installation(
        &cfg,
        Arc::clone(&state) as Arc<dyn OciRunState>,
        "test-daemon",
        CancellationToken::new(),
    )
    .await
    .expect("pending reconciliation");
    assert_eq!(
        state
            .get("pending-confirmation")
            .expect("get pending")
            .expect("pending row")
            .state,
        OciLifecycleState::PendingReconciliation
    );
}

#[tokio::test]
#[serial]
async fn label_round_trip_discovers_only_this_installation() {
    let cfg = Config::test_defaults(Path::new("/tmp"));
    let _stub = StubEngine::new();
    let state = FakeOciRunState::new();
    std::env::set_var(
        "STUB_PS_OUTPUT",
        "own-container\ttest-daemon\town-run\nforeign-container\tother-daemon\tforeign-run\nunlabeled-container\t\tunlabeled-run",
    );

    let orphans = oci_lifecycle::find_orphans(&cfg, &state, "test-daemon")
        .await
        .expect("enumerate labeled containers");
    assert_eq!(orphans, vec!["own-container"]);
    assert_eq!(
        oci_lifecycle::daemon_discovery_template_for_tests(),
        r#"{{.Label "caduceus.daemon_id"}}"#
    );
    assert_eq!(
        oci_lifecycle::discovery_template_for_tests(),
        r#"{{index .Config.Labels "caduceus.run_id"}}"#
    );
    assert_eq!(
        oci_lifecycle::ps_run_template_for_tests(),
        r#"{{.Label "caduceus.run_id"}}"#
    );
}

#[tokio::test]
#[serial]
async fn crash_window_matrix_leaves_reconciliation_safe_residuals() {
    let cfg = Config::test_defaults(Path::new("/tmp"));
    let _stub = StubEngine::new();
    let state = Arc::new(FakeOciRunState::new());
    let cases = [
        ("before-create", None, OciLifecycleState::Created, ""),
        (
            "after-create-before-update",
            None,
            OciLifecycleState::Created,
            "created-container\ttest-daemon\tafter-create-before-update",
        ),
        (
            "during-run",
            Some("running-container"),
            OciLifecycleState::Running,
            "running-container\ttest-daemon\tduring-run",
        ),
        (
            "during-teardown",
            Some("teardown-container"),
            OciLifecycleState::PendingReconciliation,
            "teardown-container\ttest-daemon\tduring-teardown",
        ),
        (
            "after-rm-before-removed",
            Some("removed-container"),
            OciLifecycleState::Running,
            "",
        ),
    ];

    for (run_id, container_id, lifecycle_state, ps_output) in cases {
        state
            .insert(&reconciliation_row(run_id, container_id, lifecycle_state))
            .expect("insert crash residual");
        std::env::set_var("STUB_PS_OUTPUT", ps_output);
        oci_lifecycle::reconcile_installation(
            &cfg,
            Arc::clone(&state) as Arc<dyn OciRunState>,
            "test-daemon",
            CancellationToken::new(),
        )
        .await
        .expect("reconcile crash residual");
        let repaired = state
            .get(run_id)
            .expect("get residual")
            .expect("residual row");
        assert_eq!(repaired.state, OciLifecycleState::Removed);
        if run_id == "after-create-before-update" {
            assert_eq!(repaired.container_id.as_deref(), Some("created-container"));
        }
    }
}

// ---------------------------------------------------------------------------
// Wait cancellation — both token sources through the same stop path
// ---------------------------------------------------------------------------

/// Watchdog-token cancellation mid-wait: the run falls through the
/// stop → capture → rm sequence (never an early return), reports
/// disk pressure, and reaches `Removed` — no container leak.
#[tokio::test]
#[serial]
async fn watchdog_cancellation_proceeds_through_stop_capture_rm() {
    let cfg = Config::test_defaults(Path::new("/tmp"));
    let stub = StubEngine::new();
    std::env::set_var("STUB_WAIT_SLEEP", "10");
    let state = std::sync::Arc::new(FakeOciRunState::new());
    let spec = test_spec("stub-watchdog-cancel");
    let shutdown = CancellationToken::new();
    let watchdog = CancellationToken::new();

    let (result_tx, mut result_rx) = tokio::sync::mpsc::channel(1);
    let lifecycle = tokio::spawn({
        let cfg = cfg.clone();
        let state = std::sync::Arc::clone(&state);
        let shutdown = shutdown.clone();
        let watchdog = watchdog.clone();
        async move {
            let outcome = run_lifecycle(&cfg, &spec, state, shutdown, watchdog).await;
            let _ = result_tx.send(format!("{outcome:?}")).await;
            outcome
        }
    });

    // Deterministic cancel point: the stub's start step creates the
    // marker right before the wait step begins.
    wait_for_marker(&stub.started, Duration::from_secs(10), &mut result_rx).await;
    watchdog.cancel();

    let result = lifecycle
        .await
        .expect("lifecycle task joins")
        .expect("fresh-token cleanup must complete");
    assert!(
        result.disk_pressure,
        "watchdog outcome must remain distinct"
    );

    // Cleanup ran: stop and rm markers exist, state is Removed, and
    // the bounded diagnostic capture was persisted.
    assert!(stub.stopped.exists(), "stop step must run");
    assert!(
        !stub.killed.exists(),
        "kill must be skipped after graceful stop"
    );
    assert!(stub.removed.exists(), "rm step must run after cancellation");
    let row = state
        .get("stub-watchdog-cancel")
        .expect("get")
        .expect("row");
    assert_eq!(row.state, OciLifecycleState::Removed);
    assert!(engine_log_path(&cfg, "stub-watchdog-cancel").exists());
}

/// Daemon-shutdown-token cancellation mid-wait: the run also falls
/// through to the cleanup sequence and reports `Cancelled`. Cleanup
/// runs under a fresh lifecycle token even though the parent token is
/// cancelled.
#[tokio::test]
#[serial]
async fn shutdown_cancellation_falls_through_cleanup_and_reports_cancelled() {
    let cfg = Config::test_defaults(Path::new("/tmp"));
    let stub = StubEngine::new();
    std::env::set_var("STUB_WAIT_SLEEP", "10");
    let state = std::sync::Arc::new(FakeOciRunState::new());
    let spec = test_spec("stub-shutdown-cancel");
    let shutdown = CancellationToken::new();
    let watchdog = CancellationToken::new();

    let (result_tx, mut result_rx) = tokio::sync::mpsc::channel(1);
    let lifecycle = tokio::spawn({
        let cfg = cfg.clone();
        let state = std::sync::Arc::clone(&state);
        let shutdown = shutdown.clone();
        async move {
            let outcome = run_lifecycle(&cfg, &spec, state, shutdown, watchdog).await;
            let _ = result_tx.send(format!("{outcome:?}")).await;
            outcome
        }
    });

    wait_for_marker(&stub.started, Duration::from_secs(10), &mut result_rx).await;
    shutdown.cancel();

    let result = lifecycle
        .await
        .expect("lifecycle task joins")
        .expect("fresh-token cleanup must complete");
    assert!(result.cancelled, "shutdown outcome must remain cancelled");

    // The wait cancellation did not early-return: stop and rm ran on
    // the fresh lifecycle token and removal was confirmed.
    let row = state
        .get("stub-shutdown-cancel")
        .expect("get")
        .expect("row");
    assert_eq!(row.state, OciLifecycleState::Removed);
    assert!(
        stub.removed.exists(),
        "rm must run despite parent cancellation"
    );
}

/// A cancelled run is operator-intended, not a failure: it logs at
/// info (never the abnormal-exit warning) and drops an empty
/// engine.log so cancellation leaves no misleading artefact.
#[tokio::test]
#[serial]
async fn cancelled_run_logs_info_and_drops_empty_engine_log() {
    let root = tempdir("oci-cancel-empty-log");
    let cfg = Config::test_defaults(&root);
    let stub = StubEngine::new();
    std::env::set_var("STUB_WAIT_SLEEP", "10");
    std::env::set_var("STUB_LOG_BYTES", "0");
    let state = Arc::new(FakeOciRunState::new());
    let spec = test_spec("stub-cancel-empty-log");
    let cancel = CancellationToken::new();

    let capture_path = root.join("events.log");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&capture_path)
        .expect("open capture file");
    let subscriber = build_test_subscriber(std::sync::Mutex::new(file));
    let _guard = tracing::subscriber::set_default(subscriber);

    let (result_tx, mut result_rx) = tokio::sync::mpsc::channel(1);
    let lifecycle = tokio::spawn({
        let cfg = cfg.clone();
        let state = Arc::clone(&state);
        let cancel = cancel.clone();
        let spec = spec.clone();
        async move {
            let outcome = run_lifecycle(&cfg, &spec, state, cancel, CancellationToken::new()).await;
            let _ = result_tx.send(format!("{outcome:?}")).await;
            outcome
        }
    });

    wait_for_marker(&stub.started, Duration::from_secs(10), &mut result_rx).await;
    cancel.cancel();
    let outcome = lifecycle
        .await
        .expect("lifecycle task joins")
        .expect("cancelled cleanup completes");
    assert!(
        outcome.cancelled && outcome.status == 130 && outcome.signaled,
        "unexpected outcome: {outcome:?}"
    );
    assert!(
        !engine_log_path(&cfg, &spec.run_id).exists(),
        "empty engine.log must be dropped on cancellation"
    );
    let body = std::fs::read_to_string(&capture_path).expect("read capture");
    assert!(
        body.contains("OCI run cancelled"),
        "cancelled info line missing: {body}"
    );
    assert!(
        body.contains("\"level\":\"INFO\""),
        "expected an INFO-level line: {body}"
    );
    assert!(
        body.contains("\"engine_log_retained\":false"),
        "dropped empty engine.log must record engine_log_retained=false: {body}"
    );
    assert!(
        !body.contains("OCI run ended abnormally"),
        "cancelled run must not warn: {body}"
    );
    assert!(
        !body.contains("\"level\":\"WARN\""),
        "cancelled run must not emit WARN lines: {body}"
    );
}

/// A cancelled run that emitted engine output before the cancel
/// keeps that capture: the pre-cancel log is real diagnostic
/// material, and the run still logs at info without warning.
#[tokio::test]
#[serial]
async fn cancelled_run_retains_non_empty_engine_log_without_warning() {
    let root = tempdir("oci-cancel-kept-log");
    let cfg = Config::test_defaults(&root);
    let stub = StubEngine::new();
    std::env::set_var("STUB_WAIT_SLEEP", "10");
    std::env::set_var("STUB_LOG_TEXT", "pre-cancel-line");
    let state = Arc::new(FakeOciRunState::new());
    let spec = test_spec("stub-cancel-kept-log");
    let cancel = CancellationToken::new();

    let capture_path = root.join("events.log");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&capture_path)
        .expect("open capture file");
    let subscriber = build_test_subscriber(std::sync::Mutex::new(file));
    let _guard = tracing::subscriber::set_default(subscriber);

    let (result_tx, mut result_rx) = tokio::sync::mpsc::channel(1);
    let lifecycle = tokio::spawn({
        let cfg = cfg.clone();
        let state = Arc::clone(&state);
        let cancel = cancel.clone();
        let spec = spec.clone();
        async move {
            let outcome = run_lifecycle(&cfg, &spec, state, cancel, CancellationToken::new()).await;
            let _ = result_tx.send(format!("{outcome:?}")).await;
            outcome
        }
    });

    wait_for_marker(&stub.started, Duration::from_secs(10), &mut result_rx).await;
    cancel.cancel();
    let outcome = lifecycle
        .await
        .expect("lifecycle task joins")
        .expect("cancelled cleanup completes");
    assert!(
        outcome.cancelled && outcome.status == 130 && outcome.signaled,
        "unexpected outcome: {outcome:?}"
    );

    let engine_log = engine_log_path(&cfg, &spec.run_id);
    assert!(
        engine_log.exists(),
        "non-empty pre-cancel engine.log must be retained"
    );
    let log_body = std::fs::read_to_string(&engine_log).expect("read engine.log");
    assert!(
        log_body.contains("pre-cancel-line"),
        "retained engine.log must keep the pre-cancel output: {log_body}"
    );
    let body = std::fs::read_to_string(&capture_path).expect("read capture");
    assert!(
        body.contains("OCI run cancelled"),
        "cancelled info line missing: {body}"
    );
    assert!(
        body.contains("\"level\":\"INFO\""),
        "expected an INFO-level line: {body}"
    );
    assert!(
        body.contains("\"engine_log_retained\":true"),
        "retained engine.log must record engine_log_retained=true: {body}"
    );
    assert!(
        !body.contains("OCI run ended abnormally"),
        "cancelled run must not warn: {body}"
    );
    assert!(
        !body.contains("\"level\":\"WARN\""),
        "cancelled run must not emit WARN lines: {body}"
    );
}

#[tokio::test]
#[serial]
async fn worker_timeout_reports_timed_out_after_cleanup() {
    let mut cfg = Config::test_defaults(Path::new("/tmp"));
    cfg.run_timeout_seconds = 1;
    let stub = StubEngine::new();
    std::env::set_var("STUB_WAIT_SLEEP", "10");
    let state = std::sync::Arc::new(FakeOciRunState::new());
    let spec = test_spec("stub-worker-timeout");
    let result = run_lifecycle(
        &cfg,
        &spec,
        state.clone(),
        CancellationToken::new(),
        CancellationToken::new(),
    )
    .await
    .expect("timeout cleanup must complete");
    assert!(result.timed_out);
    assert!(stub.removed.exists());
    assert_eq!(
        state
            .get("stub-worker-timeout")
            .expect("get")
            .expect("row")
            .state,
        OciLifecycleState::Removed
    );
}

// ---------------------------------------------------------------------------
// Bounded diagnostic capture (task 11.3)
// ---------------------------------------------------------------------------

/// A container emitting > 1 MiB of engine logs yields a persisted
/// diagnostic that (a) exists under
/// `<state_dir>/oci-runs/<run_id>/engine.log`, (b) is bounded at the
/// 1 MiB cap (plus the small truncation marker), and (c) carries the
/// truncation marker when over-fed.
#[tokio::test]
#[serial]
async fn diagnostic_capture_is_bounded_with_truncation_marker() {
    let cfg = Config::test_defaults(Path::new("/tmp"));
    let _stub = StubEngine::new();
    std::env::set_var("STUB_LOG_BYTES", "2097152"); // 2 MiB > 1 MiB cap
    let state = FakeOciRunState::new();
    let spec = test_spec("stub-capture-bounded");

    let outcome = run_lifecycle(
        &cfg,
        &spec,
        Arc::new(state),
        CancellationToken::new(),
        CancellationToken::new(),
    )
    .await
    .expect("stub lifecycle completes");

    assert_eq!(outcome.status, 0, "stub wait prints 0");

    let path = engine_log_path(&cfg, "stub-capture-bounded");
    assert!(path.exists(), "engine.log must be persisted");
    let meta = std::fs::metadata(&path).expect("stat engine.log");
    // Hard cap: the writer's first-N semantics plus the marker stay
    // within the cap plus a small marker allowance.
    assert!(
        meta.len() <= oci_lifecycle::OCI_DIAGNOSTIC_MAX_BYTES + 128,
        "engine.log must be bounded at the 1 MiB cap, got {} bytes",
        meta.len()
    );
    let body = std::fs::read_to_string(&path).expect("read engine.log");
    assert!(
        body.contains("...<truncated"),
        "over-fed capture must carry the truncation marker"
    );
}

/// A hung engine `logs` subprocess must not hang the
/// lifecycle: diagnostics capture is bounded by
/// `kill_timeout`, so the post-timeout path still completes
/// (timed-out outcome, partial diagnostic log kept) instead
/// of draining forever.
#[tokio::test]
#[serial]
async fn diagnostics_capture_hang_is_bounded_by_kill_timeout() {
    let mut cfg = Config::test_defaults(Path::new("/tmp"));
    cfg.run_timeout_seconds = 1;
    if let Some(sandbox) = cfg.sandbox.as_mut() {
        sandbox.kill_timeout_seconds = 1;
        sandbox.stop_timeout_seconds = 1;
    }
    let _stub = StubEngine::new();
    std::env::set_var("STUB_WAIT_SLEEP", "30");
    std::env::set_var("STUB_LOGS_HANG", "30");
    let state = Arc::new(FakeOciRunState::new());
    let spec = test_spec("stub-capture-hang-bound");

    let started = std::time::Instant::now();
    let outcome = run_lifecycle(
        &cfg,
        &spec,
        state,
        CancellationToken::new(),
        CancellationToken::new(),
    )
    .await
    .expect("lifecycle ends despite hung logs capture");
    let elapsed = started.elapsed();

    assert!(outcome.timed_out, "worker timeout must fire: {outcome:?}");
    assert!(
        elapsed < Duration::from_secs(20),
        "post-timeout path must stay bounded (capture <= kill_timeout), elapsed={elapsed:?}"
    );
    assert!(
        engine_log_path(&cfg, &spec.run_id).exists(),
        "partial diagnostic log must be kept"
    );
}

#[tokio::test]
#[serial]
async fn reconcile_without_sandbox_section_skips_instead_of_panicking() {
    // Spec NB1 regression: the documented no-sandbox config
    // (in_process engine under the default oci executor) loads
    // legitimately, but tick-startup reconcile used to panic on
    // `cfg.sandbox()` every tick. Pre-fix this test panics at the
    // sandbox expect inside `for_reconciliation`.
    let mut cfg = Config::test_defaults(Path::new("/tmp"));
    cfg.sandbox = None;
    let state = Arc::new(FakeOciRunState::new());
    oci_lifecycle::reconcile_installation(
        &cfg,
        Arc::clone(&state) as Arc<dyn OciRunState>,
        "test-daemon",
        CancellationToken::new(),
    )
    .await
    .expect("no-sandbox reconcile must skip cleanly, never panic");
}

// ---------------------------------------------------------------------------
// Abnormal-exit cause capture
// ---------------------------------------------------------------------------

/// A container that exits non-zero (the silent LLM-stage failure
/// shape) must produce a warning naming the cause — exit status,
/// run_id, and the bounded engine-log tail — instead of vanishing
/// into a bare missing-result error downstream. The full capture
/// remains in the per-run `engine.log`.
#[tokio::test]
#[serial]
async fn abnormal_exit_logs_cause_with_engine_tail() {
    let cfg = Config::test_defaults(Path::new("/tmp"));
    let _stub = StubEngine::new();
    std::env::set_var("STUB_WAIT_EXIT", "3");
    std::env::set_var("STUB_LOG_TEXT", "llm-stage-boom-marker");
    let state = Arc::new(FakeOciRunState::new());
    let spec = test_spec("stub-abnormal-exit-cause");

    let capture_root = tempdir("oci161-abnormal-exit");
    let capture_path = capture_root.join("events.log");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&capture_path)
        .expect("open capture file");
    let subscriber = build_test_subscriber(std::sync::Mutex::new(file));

    let outcome = {
        let _guard = tracing::subscriber::set_default(subscriber);
        run_lifecycle(
            &cfg,
            &spec,
            state,
            CancellationToken::new(),
            CancellationToken::new(),
        )
        .await
    }
    .expect("stub lifecycle completes");

    assert_eq!(outcome.status, 3, "stub wait prints 3");
    assert!(!outcome.signaled);
    let body = std::fs::read_to_string(&capture_path).expect("read capture");
    assert!(
        body.contains("OCI run ended abnormally"),
        "abnormal-exit warning missing: {body}"
    );
    assert!(
        body.contains("llm-stage-boom-marker"),
        "diagnostic tail missing from warning: {body}"
    );
    assert!(
        body.contains("stub-abnormal-exit-cause"),
        "run_id missing from warning: {body}"
    );
    let log_body = std::fs::read_to_string(engine_log_path(&cfg, "stub-abnormal-exit-cause"))
        .expect("read engine.log");
    assert!(
        log_body.contains("llm-stage-boom-marker"),
        "engine.log must retain the harness stderr line"
    );
}

/// F1: when engine logs exceed the 1 MiB disk cap, `engine.log`
/// keeps the FIRST cap-worth of bytes — the abnormal-exit warning
/// must still carry the in-memory END-of-log tail, not an empty
/// string.
#[tokio::test]
#[serial]
async fn truncation_still_logs_end_of_log_tail() {
    let cfg = Config::test_defaults(Path::new("/tmp"));
    let _stub = StubEngine::new();
    std::env::set_var("STUB_WAIT_EXIT", "3");
    std::env::set_var("STUB_LOG_BYTES", "2097152");
    std::env::set_var("STUB_LOG_TAIL_TEXT", "end-marker-oci161");
    let state = Arc::new(FakeOciRunState::new());
    let spec = test_spec("stub-truncated-tail");

    let capture_root = tempdir("oci161-truncated-tail");
    let capture_path = capture_root.join("events.log");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&capture_path)
        .expect("open capture file");
    let subscriber = build_test_subscriber(std::sync::Mutex::new(file));

    let outcome = {
        let _guard = tracing::subscriber::set_default(subscriber);
        run_lifecycle(
            &cfg,
            &spec,
            state,
            CancellationToken::new(),
            CancellationToken::new(),
        )
        .await
    }
    .expect("stub lifecycle completes");

    assert_eq!(outcome.status, 3, "stub wait prints 3");
    let body = std::fs::read_to_string(&capture_path).expect("read capture");
    assert!(
        body.contains("end-marker-oci161"),
        "end-of-log tail must survive disk truncation: {body}"
    );
}

/// F2: the logged tail passes the scrub boundary — a registered
/// secret value in engine output appears as `<redacted>` in the
/// daemon log, while the on-disk `engine.log` keeps the raw line.
#[tokio::test]
#[serial]
async fn logged_tail_redacts_registered_secret() {
    let cfg = Config::test_defaults(Path::new("/tmp"));
    let _stub = StubEngine::new();
    caduceus::infra::error::register_secret_value("oci161-secret-marker-value");
    std::env::set_var("STUB_WAIT_EXIT", "3");
    std::env::set_var(
        "STUB_LOG_TEXT",
        "failure oci161-secret-marker-value exploded",
    );
    let state = Arc::new(FakeOciRunState::new());
    let spec = test_spec("stub-tail-redaction");

    let capture_root = tempdir("oci161-tail-redaction");
    let capture_path = capture_root.join("events.log");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&capture_path)
        .expect("open capture file");
    let subscriber = build_test_subscriber(std::sync::Mutex::new(file));

    let outcome = {
        let _guard = tracing::subscriber::set_default(subscriber);
        run_lifecycle(
            &cfg,
            &spec,
            state,
            CancellationToken::new(),
            CancellationToken::new(),
        )
        .await
    }
    .expect("stub lifecycle completes");

    assert_eq!(outcome.status, 3, "stub wait prints 3");
    let body = std::fs::read_to_string(&capture_path).expect("read capture");
    assert!(
        body.contains("<redacted>"),
        "registered secret must be redacted in the daemon log: {body}"
    );
    assert!(
        !body.contains("oci161-secret-marker-value"),
        "raw secret must not reach the daemon log: {body}"
    );
    let log_body = std::fs::read_to_string(engine_log_path(&cfg, "stub-tail-redaction"))
        .expect("read engine.log");
    assert!(
        log_body.contains("oci161-secret-marker-value"),
        "disk engine.log keeps the raw capture"
    );
}

/// F4/F5: the wait-command failure arm captures logs before
/// teardown and warns with the wait error, the engine-log tail,
/// and the run correlation.
#[tokio::test]
#[serial]
async fn wait_failure_logs_cause_with_tail() {
    let cfg = Config::test_defaults(Path::new("/tmp"));
    let _stub = StubEngine::new();
    std::env::set_var("STUB_WAIT_FAIL", "1");
    std::env::set_var("STUB_LOG_TEXT", "wait-tail-marker");
    let state = Arc::new(FakeOciRunState::new());
    let spec = test_spec("stub-wait-failure-cause");

    let capture_root = tempdir("oci161-wait-failure");
    let capture_path = capture_root.join("events.log");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&capture_path)
        .expect("open capture file");
    let subscriber = build_test_subscriber(std::sync::Mutex::new(file));

    let result = {
        let _guard = tracing::subscriber::set_default(subscriber);
        run_lifecycle(
            &cfg,
            &spec,
            state,
            CancellationToken::new(),
            CancellationToken::new(),
        )
        .await
    };

    let err = result.expect_err("wait failure must surface");
    assert!(
        format!("{err:?}").contains("OciWaitFailed"),
        "expected OciWaitFailed; got: {err:?}"
    );
    let body = std::fs::read_to_string(&capture_path).expect("read capture");
    assert!(
        body.contains("OCI wait failed"),
        "wait-failure warning missing: {body}"
    );
    assert!(
        body.contains("wait-boom-marker"),
        "wait stderr cause missing from warning: {body}"
    );
    assert!(
        body.contains("wait-tail-marker"),
        "engine-log tail missing from warning: {body}"
    );
    assert!(
        body.contains("stub-wait-failure-cause"),
        "run_id missing from warning: {body}"
    );
}

/// F3: a hung `logs` drain still returns the partial tail read so
/// far, so the abnormal-exit (worker-timeout) warning names what
/// the harness emitted before hanging.
#[tokio::test]
#[serial]
async fn capture_timeout_returns_partial_tail() {
    let mut cfg = Config::test_defaults(Path::new("/tmp"));
    cfg.run_timeout_seconds = 1;
    if let Some(sandbox) = cfg.sandbox.as_mut() {
        sandbox.kill_timeout_seconds = 1;
        sandbox.stop_timeout_seconds = 1;
    }
    let _stub = StubEngine::new();
    std::env::set_var("STUB_WAIT_SLEEP", "30");
    std::env::set_var("STUB_LOGS_HANG", "30");
    std::env::set_var("STUB_LOG_TEXT", "partial-tail-marker");
    let state = Arc::new(FakeOciRunState::new());
    let spec = test_spec("stub-partial-tail");

    let capture_root = tempdir("oci161-partial-tail");
    let capture_path = capture_root.join("events.log");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&capture_path)
        .expect("open capture file");
    let subscriber = build_test_subscriber(std::sync::Mutex::new(file));

    let outcome = {
        let _guard = tracing::subscriber::set_default(subscriber);
        run_lifecycle(
            &cfg,
            &spec,
            state,
            CancellationToken::new(),
            CancellationToken::new(),
        )
        .await
    }
    .expect("stub lifecycle completes despite hung logs capture");

    assert!(outcome.timed_out, "worker timeout must fire: {outcome:?}");
    let body = std::fs::read_to_string(&capture_path).expect("read capture");
    assert!(
        body.contains("partial-tail-marker"),
        "partial tail must survive the capture timeout: {body}"
    );
    assert!(
        body.contains("stub-partial-tail"),
        "run_id missing from warnings: {body}"
    );
}

/// Gen-1 blocking regression: a `logs` child that closes its
/// stdout/stderr and then hangs must not block capture (and thus
/// teardown) forever — the deadline bounds the child wait too.
#[tokio::test]
#[serial]
async fn logs_child_hang_after_eof_stays_bounded() {
    let mut cfg = Config::test_defaults(Path::new("/tmp"));
    if let Some(sandbox) = cfg.sandbox.as_mut() {
        sandbox.kill_timeout_seconds = 1;
        sandbox.stop_timeout_seconds = 1;
    }
    let _stub = StubEngine::new();
    std::env::set_var("STUB_LOGS_HANG_AFTER_EOF", "1");
    let state = Arc::new(FakeOciRunState::new());
    let spec = test_spec("stub-logs-eof-hang");

    let started = std::time::Instant::now();
    let outcome = run_lifecycle(
        &cfg,
        &spec,
        state,
        CancellationToken::new(),
        CancellationToken::new(),
    )
    .await
    .expect("bounded capture completes despite hung logs child");
    let elapsed = started.elapsed();

    assert_eq!(outcome.status, 0, "stub wait prints 0");
    assert!(
        elapsed < Duration::from_secs(20),
        "eof-then-hang logs child must stay bounded by capture_timeout, elapsed={elapsed:?}"
    );
}

#[tokio::test]
#[serial]
async fn reconcile_skips_active_lifecycle_lock_and_cleans_unlocked_orphans() {
    let root = tempdir("oci-reconcile-lifecycle-lock");
    let cfg = Config::test_defaults(&root);
    let stub = StubEngine::new();
    let state = Arc::new(FakeOciRunState::new());

    let active_lock = oci_lifecycle::RunLifecycleLock::try_acquire(&cfg.state_dir, "active-run")
        .expect("active lock I/O")
        .expect("acquire active-run lifecycle.lock");
    let active_creating_lock =
        oci_lifecycle::RunLifecycleLock::try_acquire(&cfg.state_dir, "active-creating-run")
            .expect("active creating lock I/O")
            .expect("acquire active-creating-run lifecycle.lock");
    assert!(
        cfg.state_dir
            .join("oci-runs")
            .join("active-run")
            .join(oci_lifecycle::OCI_LIFECYCLE_LOCK_FILENAME)
            .is_file(),
        "lifecycle.lock must live under <state_dir>/oci-runs/<run_id>/"
    );

    state
        .insert(&reconciliation_row(
            "active-run",
            Some("active-container"),
            OciLifecycleState::Running,
        ))
        .expect("insert active-run");
    state
        .insert(&reconciliation_row(
            "orphan-run",
            Some("orphan-container"),
            OciLifecycleState::Running,
        ))
        .expect("insert orphan-run");
    state
        .insert(&reconciliation_row(
            "active-creating-run",
            None,
            OciLifecycleState::Created,
        ))
        .expect("insert active-creating-run");
    state
        .insert(&reconciliation_row(
            "dead-creating-run",
            None,
            OciLifecycleState::Created,
        ))
        .expect("insert dead-creating-run");

    std::env::set_var(
        "STUB_PS_OUTPUT",
        "active-container\ttest-daemon\tactive-run\n\
         orphan-container\ttest-daemon\torphan-run\n\
         untracked-orphan-container\ttest-daemon\tuntracked-orphan-run",
    );

    oci_lifecycle::reconcile_installation(
        &cfg,
        Arc::clone(&state) as Arc<dyn OciRunState>,
        "test-daemon",
        CancellationToken::new(),
    )
    .await
    .expect("reconcile succeeds");

    let stop_log = std::fs::read_to_string(&stub.stop_log).expect("read stop.log");
    let rm_log = std::fs::read_to_string(&stub.rm_log).expect("read rm.log");
    assert!(
        !stop_log.contains("active-container") && !rm_log.contains("active-container"),
        "reconcile must never stop or remove a container with a held lifecycle.lock: \
         stop={stop_log:?} rm={rm_log:?}"
    );
    assert!(
        stop_log.contains("orphan-container") && rm_log.contains("orphan-container"),
        "unlocked orphan container must be torn down: stop={stop_log:?} rm={rm_log:?}"
    );
    assert!(
        stop_log.contains("untracked-orphan-container")
            && rm_log.contains("untracked-orphan-container"),
        "unlocked untracked orphan container must be torn down: stop={stop_log:?} rm={rm_log:?}"
    );
    assert_eq!(
        state.get("active-run").expect("get").expect("row").state,
        OciLifecycleState::Running,
        "locked active-run DB row must remain Running"
    );
    assert_eq!(
        state
            .get("active-creating-run")
            .expect("get")
            .expect("row")
            .state,
        OciLifecycleState::Created,
        "locked active-creating-run DB row must remain Created"
    );
    assert_eq!(
        state.get("orphan-run").expect("get").expect("row").state,
        OciLifecycleState::Removed,
        "unlocked orphan-run DB row must become Removed"
    );
    assert_eq!(
        state
            .get("dead-creating-run")
            .expect("get")
            .expect("row")
            .state,
        OciLifecycleState::Removed,
        "unlocked dead-creating-run DB row must become Removed"
    );

    drop(active_lock);
    drop(active_creating_lock);
}

#[tokio::test]
#[serial]
async fn live_lifecycle_holds_lock_until_teardown_completes() {
    let root = tempdir("oci-live-lifecycle-lock");
    let cfg = Config::test_defaults(&root);
    let stub = StubEngine::new();
    std::env::set_var("STUB_WAIT_SLEEP", "10");
    let state = Arc::new(FakeOciRunState::new());
    let spec = test_spec("stub-live-lock-run");
    let cancel = CancellationToken::new();

    let (result_tx, mut result_rx) = tokio::sync::mpsc::channel(1);
    let lifecycle = tokio::spawn({
        let cfg = cfg.clone();
        let state = Arc::clone(&state);
        let cancel = cancel.clone();
        async move {
            let outcome = run_lifecycle(&cfg, &spec, state, cancel, CancellationToken::new()).await;
            let _ = result_tx.send(format!("{outcome:?}")).await;
            outcome
        }
    });

    wait_for_marker(&stub.started, Duration::from_secs(10), &mut result_rx).await;
    assert!(
        oci_lifecycle::RunLifecycleLock::try_acquire(&cfg.state_dir, "stub-live-lock-run")
            .expect("probe lock I/O")
            .is_none(),
        "lifecycle.lock must be held while the container is running"
    );

    cancel.cancel();
    let outcome = lifecycle
        .await
        .expect("lifecycle task joins")
        .expect("teardown completes");
    assert!(outcome.cancelled, "unexpected outcome: {outcome:?}");
    assert!(
        oci_lifecycle::RunLifecycleLock::try_acquire(&cfg.state_dir, "stub-live-lock-run")
            .expect("post-teardown lock I/O")
            .is_some(),
        "lifecycle.lock must be released once teardown completes"
    );
}
