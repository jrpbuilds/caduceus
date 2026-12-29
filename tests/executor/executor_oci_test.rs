//! Dispatch must refuse an unavailable engine even with a cached READY report.

use std::sync::Arc;
use std::time::{Duration, Instant};

use caduceus::executor::oci::OciExecutor;
use caduceus::executor::{Executor, ExecutorSpec};
use caduceus::github::issue::IssueKey;
use caduceus::infra::config::Config;
use caduceus::infra::disk::{DiskPressureGuard, DiskSample};
use caduceus::infra::error::CaduceusError;
use caduceus::readiness::{assemble_report, CheckId, CheckResult, CheckStatus, ProbeOptions};
use tempfile::TempDir;

#[path = "../fixtures/script.rs"]
mod script;

fn issue_key() -> IssueKey {
    IssueKey::parse("test-owner/test-repo#1").expect("valid key")
}

fn setup() -> (Config, TempDir) {
    let tmp = TempDir::new().expect("tempdir");
    let state_dir = tmp.path().join("state");
    std::fs::create_dir_all(&state_dir).expect("create state dir");
    let mut cfg = Config::test_defaults(tmp.path());
    cfg.state_dir = state_dir;
    // The pre-flight probe stats the worktree, so it must exist on
    // disk (a missing worktree would fail the probe before the
    // engine-availability error could surface).
    let worktree = cfg
        .workdir_base
        .join("test-owner")
        .join("test-repo")
        .join("run-1");
    std::fs::create_dir_all(&worktree).expect("create worktree dir");
    (cfg, tmp)
}

fn test_spec(cfg: &Config) -> ExecutorSpec {
    // The worktree must live under `cfg.workdir_base` so the
    // resolution step's host-path allow-list accepts it and the
    // engine-availability error (not a resolution error) surfaces.
    let worktree = cfg
        .workdir_base
        .join("test-owner")
        .join("test-repo")
        .join("run-1");
    ExecutorSpec {
        self_exe: "/usr/bin/caduceus".into(),
        target: caduceus::executor::WorkTarget::Issue(caduceus::executor::IssueWorkTarget {
            key: issue_key(),
            title: "title".to_string(),
            body: "body".to_string(),
            labels: Vec::new(),
            branch_name: "automation/issue-1".to_string(),
        }),
        worktree,
        run_id: "oci-run-1".to_string(),
        context_json: r#"{"x":1}"#.to_string(),
        cancellation: tokio_util::sync::CancellationToken::new(),
    }
}

fn unavailable_engine_options(cfg: &Config) -> ProbeOptions {
    ProbeOptions {
        engine_binary: Some(cfg.state_dir.join("absent-engine")),
        ..ProbeOptions::default()
    }
}

#[tokio::test]
async fn oci_executor_returns_typed_error() {
    for missing_sandbox in [false, true] {
        let (mut cfg, _tmp) = setup();
        let mut options = unavailable_engine_options(&cfg);
        if missing_sandbox {
            cfg.sandbox = None;
            options.engine_binary = Some(script::write_executable_script(
                &cfg.state_dir,
                "probe",
                r#"#!/bin/sh
echo "$1" >> "${0%/*}/probes"
exit 125
"#,
            ));
        }
        let executor = OciExecutor::new_with_readiness_options(
            cfg.clone(),
            Arc::new(DiskPressureGuard::from_config(&cfg)),
            options,
        );
        let err = executor
            .run(&test_spec(&cfg))
            .await
            .expect_err("dispatch must fail closed");
        let CaduceusError::OciReadinessUnavailable { failed_checks } = err else {
            panic!("expected readiness refusal, got {err:?}");
        };
        let engine = failed_checks
            .iter()
            .find(|failure| failure.check == "engine")
            .unwrap_or_else(|| panic!("missing engine failure: {failed_checks:?}"));
        let expected = if missing_sandbox {
            assert_eq!(
                std::fs::read_to_string(cfg.state_dir.join("probes")).unwrap(),
                "__caduceus_fixture_preflight__\n"
            );
            "no sandbox configuration"
        } else {
            "engine command could not start"
        };
        assert!(engine.detail.contains(expected), "{engine:?}");
        assert!(!cfg.state_dir.join("oci-runs").exists());
    }
}

/// `OciExecutor::run` returns quickly without spawning a long-lived
/// subprocess when the engine is unavailable.
#[tokio::test]
async fn oci_executor_does_not_spawn_process() {
    let (cfg, _tmp) = setup();
    let executor: Arc<dyn Executor> = Arc::new(OciExecutor::new_with_readiness_options(
        cfg.clone(),
        Arc::new(DiskPressureGuard::from_config(&cfg)),
        unavailable_engine_options(&cfg),
    ));
    let spec = test_spec(&cfg);
    let started = Instant::now();
    let _ = executor.run(&spec).await;
    let elapsed = started.elapsed();
    // Bound well below worker/kill timeouts and the 15s engine-probe
    // ceiling; the injected missing binary must fail in readiness.
    assert!(
        elapsed < Duration::from_secs(2),
        "OciExecutor::run returned in {elapsed:?} — should be fast even on error"
    );
}

/// Disk pressure is checked before live readiness, so a breached watchdog
/// remains the authoritative refusal and the engine is not probed.
#[tokio::test]
async fn oci_executor_checks_disk_pressure_before_readiness() {
    let (cfg, _tmp) = setup();
    let guard = Arc::new(DiskPressureGuard::from_config(&cfg));
    guard.refresh(&[DiskSample {
        device_id: 1,
        free_bytes: 0,
        representative_path: cfg.state_dir.clone(),
    }]);
    let executor: Arc<dyn Executor> = Arc::new(OciExecutor::new_with_readiness_options(
        cfg.clone(),
        guard,
        unavailable_engine_options(&cfg),
    ));

    let err = executor
        .run(&test_spec(&cfg))
        .await
        .expect_err("disk pressure must refuse before readiness");
    assert!(matches!(err, CaduceusError::OciDiskPressure { .. }));
}

/// A cached READY doctor result must not authorize dispatch when a live check
/// currently fails.
#[tokio::test]
async fn oci_executor_ignores_cached_doctor_verdict() {
    let (cfg, _tmp) = setup();
    let checks = CheckId::ALL
        .into_iter()
        .map(|id| CheckResult {
            id,
            status: CheckStatus::Pass,
            detail: "stale fixture".to_string(),
            remediation: None,
        })
        .collect();
    let report = assemble_report(checks);
    caduceus::readiness::write_informational_report(&cfg.state_dir, &report)
        .expect("write cached doctor result");

    let executor: Arc<dyn Executor> = Arc::new(OciExecutor::new_with_readiness_options(
        cfg.clone(),
        Arc::new(DiskPressureGuard::from_config(&cfg)),
        unavailable_engine_options(&cfg),
    ));
    let err = executor
        .run(&test_spec(&cfg))
        .await
        .expect_err("live readiness must refuse despite cached READY");
    match err {
        CaduceusError::OciReadinessUnavailable { failed_checks } => {
            assert!(
                failed_checks
                    .iter()
                    .any(|failure| failure.check == "filesystem"),
                "live filesystem failure should be reported"
            );
        }
        other => panic!("expected live readiness refusal, got {other:?}"),
    }
}
