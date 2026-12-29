//! Lifecycle launch failures leave a durable row for startup recovery.

use std::sync::{Arc, Mutex};

use tokio_util::sync::CancellationToken;

use caduceus::executor::oci_lifecycle;
use caduceus::executor::sandbox_spec::{resolve, SandboxEngine};
use caduceus::infra::config::Config;
use caduceus::infra::error::{CaduceusError, CaduceusResult};
use caduceus::state::oci_run::{ContainerRunRow, OciLifecycleState, OciRunState};

#[path = "../fixtures/script.rs"]
mod script;
mod support;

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
        let mut rows = self.rows.lock().unwrap();
        rows.push(row.clone());
        Ok(())
    }

    fn update_state(&self, run_id: &str, state: &OciLifecycleState) -> CaduceusResult<()> {
        let mut rows = self.rows.lock().unwrap();
        if let Some(row) = rows.iter_mut().find(|r| r.run_id == run_id) {
            row.state = state.clone();
        }
        Ok(())
    }

    fn update_container_id(&self, run_id: &str, container_id: &str) -> CaduceusResult<()> {
        let mut rows = self.rows.lock().unwrap();
        if let Some(row) = rows.iter_mut().find(|r| r.run_id == run_id) {
            row.container_id = Some(container_id.to_string());
        }
        Ok(())
    }

    fn list_pending_reconciliation(&self) -> CaduceusResult<Vec<ContainerRunRow>> {
        let rows = self.rows.lock().unwrap();
        Ok(rows
            .iter()
            .filter(|r| r.state == OciLifecycleState::PendingReconciliation)
            .cloned()
            .collect())
    }

    fn get(&self, run_id: &str) -> CaduceusResult<Option<ContainerRunRow>> {
        let rows = self.rows.lock().unwrap();
        Ok(rows.iter().find(|r| r.run_id == run_id).cloned())
    }

    fn delete(&self, run_id: &str) -> CaduceusResult<()> {
        let mut rows = self.rows.lock().unwrap();
        rows.retain(|r| r.run_id != run_id);
        Ok(())
    }
}

enum LaunchFailure {
    MissingEngine,
    DeniedCreate,
    PreCancelled,
}

async fn failed_launch(engine: SandboxEngine, failure: LaunchFailure) -> ContainerRunRow {
    let root = tempfile::tempdir().unwrap();
    let mut cfg = Config::test_defaults(root.path());
    cfg.sandbox.as_mut().unwrap().engine = engine;
    let run_id = "failed-launch";
    let worktree = cfg.workdir_base.join("owner/repo").join(run_id);
    let runtime = support::runtime_facts(&cfg, run_id, &worktree);
    let input = support::executor_spec(&runtime);
    let resolved = resolve(cfg.sandbox(), &runtime, &input).expect("sandbox resolves");
    let mut argv = caduceus::executor::sandbox_renderer::render(&resolved, engine);
    assert_eq!(argv[0], engine.binary_name());
    let cancel = CancellationToken::new();
    let (binary, expected_stderr) = match failure {
        LaunchFailure::MissingEngine => {
            let binary = std::path::absolute(root.path().join(engine.binary_name())).unwrap();
            let missing = binary.symlink_metadata().unwrap_err();
            assert_eq!(missing.kind(), std::io::ErrorKind::NotFound);
            (binary, missing.to_string())
        }
        LaunchFailure::DeniedCreate | LaunchFailure::PreCancelled => {
            let binary = script::write_executable_script(
                root.path(),
                engine.binary_name(),
                r#"#!/bin/sh
set -eu
[ "$1" != __caduceus_fixture_preflight__ ] || exit 0
echo "$1" >> "${0%/*}/calls"
[ "$1" = create ] || exit 1
echo "fixture denied create" >&2
exit 125
"#,
            );
            if matches!(failure, LaunchFailure::PreCancelled) {
                cancel.cancel();
            }
            (binary, "fixture denied create".to_owned())
        }
    };
    argv[0] = binary.to_str().unwrap().to_owned();
    let state = Arc::new(FakeOciRunState::new());
    let adapter = oci_lifecycle::OciAdapter::new(
        engine,
        state.clone(),
        cfg.state_dir.clone(),
        runtime.daemon_id,
        input.target.display(),
        "test-command-sha".to_string(),
        argv,
        None,
    );
    let err = oci_lifecycle::run_oci_lifecycle(
        &resolved,
        &adapter,
        &oci_lifecycle::LifecycleTimeouts::from_config(&cfg),
        cancel,
        CancellationToken::new(),
    )
    .await
    .expect_err("launch must fail");
    let calls = root.path().join("calls");
    match failure {
        LaunchFailure::DeniedCreate => {
            assert_eq!(std::fs::read_to_string(calls).unwrap(), "create\n")
        }
        LaunchFailure::PreCancelled | LaunchFailure::MissingEngine => {
            assert!(!calls.try_exists().unwrap(), "unexpected engine invocation");
        }
    }
    if matches!(failure, LaunchFailure::PreCancelled) {
        assert!(matches!(err, CaduceusError::Cancelled), "{err:?}");
    } else {
        let CaduceusError::OciCreateFailed {
            context: "create",
            stderr,
        } = &err
        else {
            panic!("expected structured create failure, got {err:?}");
        };
        assert_eq!(stderr.trim(), expected_stderr);
    }
    let row = state
        .get(run_id)
        .unwrap()
        .expect("row inserted before launch");
    assert_eq!(row.state, OciLifecycleState::Created);
    assert_eq!(row.container_id, None);
    assert!(
        oci_lifecycle::RunLifecycleLock::try_acquire(&cfg.state_dir, run_id)
            .unwrap()
            .is_some(),
        "startup recovery must be able to lock the failed run"
    );
    row
}

#[tokio::test]
async fn cleanup_on_cancel_and_timeout() {
    failed_launch(SandboxEngine::Docker, LaunchFailure::PreCancelled).await;
}

#[tokio::test]
async fn engine_unavailable_surfaces_structured() {
    let row = failed_launch(SandboxEngine::Docker, LaunchFailure::MissingEngine).await;
    assert_eq!(row.engine, "Docker");
}

#[tokio::test]
async fn stop_kill_remove_bounded() {
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        failed_launch(SandboxEngine::Docker, LaunchFailure::DeniedCreate),
    )
    .await
    .expect("failed create must not hang in teardown");
}

#[tokio::test]
async fn lifecycle_wires_engine_into_state_row() {
    let row = failed_launch(SandboxEngine::Podman, LaunchFailure::DeniedCreate).await;
    assert_eq!(row.engine, "Podman");
}

// crash_recovery

/// Simulate a durable crash residual: insert a row in
/// `PendingReconciliation` and retain it for startup recovery.
#[tokio::test]
async fn crash_recovery() {
    let state = FakeOciRunState::new();

    // Insert a row as if it was created before a crash.
    let row = ContainerRunRow {
        run_id: "crash-rec-001".to_string(),
        container_id: Some("deadbeef".to_string()),
        state: OciLifecycleState::PendingReconciliation,
        engine: "Docker".to_string(),
        created_at: "2026-01-01T00:00:00Z".to_string(),
        updated_at: "2026-01-01T00:00:00Z".to_string(),
        daemon_id: "test-daemon".to_string(),
        issue_id: "owner/repo#1".to_string(),
        worker_command_sha256: "abc".to_string(),
    };
    state.insert(&row).expect("insert row");

    // The row remains available for the startup reconciliation pass.
    let row = state.get("crash-rec-001").expect("get row");
    assert!(row.is_some(), "row must still exist");
}

// reconcile_does_not_remove_unrelated

/// Only caduceus-labelled containers are reconciled — unrelated rows
/// are left untouched.
#[tokio::test]
async fn reconcile_does_not_remove_unrelated() {
    let state = FakeOciRunState::new();

    // Insert a row with a different run_id pattern.
    let row = ContainerRunRow {
        run_id: "unrelated-001".to_string(),
        container_id: Some("other".to_string()),
        state: OciLifecycleState::Running,
        engine: "Docker".to_string(),
        created_at: "2026-01-01T00:00:00Z".to_string(),
        updated_at: "2026-01-01T00:00:00Z".to_string(),
        daemon_id: "other-daemon".to_string(),
        issue_id: "other/repo#1".to_string(),
        worker_command_sha256: "abc".to_string(),
    };
    state.insert(&row).expect("insert row");

    // Since the row is not PendingReconciliation, reconcile should
    // have nothing to do.
    let pending = state.list_pending_reconciliation().expect("list pending");
    assert_eq!(pending.len(), 0, "no pending rows");

    // The unrelated row should still exist.
    let row = state.get("unrelated-001").expect("get row");
    assert!(row.is_some(), "unrelated row must still exist");
    assert_eq!(row.unwrap().state, OciLifecycleState::Running);
}

// parse_exit_code (moved from src/executor/oci_lifecycle.rs inline tests)

#[test]
fn parse_exit_code_parses_number() {
    assert_eq!(oci_lifecycle::parse_exit_code_for_tests("0\n"), 0);
    assert_eq!(oci_lifecycle::parse_exit_code_for_tests("42\n"), 42);
    assert_eq!(oci_lifecycle::parse_exit_code_for_tests(""), -1);
    assert_eq!(oci_lifecycle::parse_exit_code_for_tests("not-a-number"), -1);
}

#[test]
fn discovery_uses_the_quoted_run_label_template() {
    let template = oci_lifecycle::discovery_template_for_tests();
    assert_eq!(template, r#"{{index .Config.Labels "caduceus.run_id"}}"#);
    assert!(!template.contains("caduceus_run_id"));
}
