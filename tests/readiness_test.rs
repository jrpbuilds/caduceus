use caduceus::config::Config;
use caduceus::executor::oci_platform::host_platform;
use caduceus::readiness::{
    assemble_report, render_human, run_live_with_options, CheckId, CheckResult, CheckStatus,
    DiagnosticCanary, DiagnosticStatus, ProbeOptions, ReadinessVerdict,
};
#[path = "fixtures/mod.rs"]
mod fixtures;
use fixtures::write_executable_script;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

fn checks(status: CheckStatus) -> Vec<CheckResult> {
    CheckId::ALL
        .into_iter()
        .map(|id| CheckResult {
            id,
            status,
            detail: "fixture".to_string(),
            remediation: None,
        })
        .collect()
}

#[test]
fn mandatory_verdict_matrix_is_fail_closed() {
    assert_eq!(
        assemble_report(checks(CheckStatus::Pass)).verdict,
        ReadinessVerdict::Ready
    );
    for failed_index in 0..CheckId::ALL.len() {
        let mut failed = checks(CheckStatus::Pass);
        failed[failed_index].status = CheckStatus::Fail;
        assert_eq!(
            assemble_report(failed).verdict,
            ReadinessVerdict::Unavailable,
            "check index {failed_index} must be mandatory"
        );
    }
}

#[test]
fn diagnostic_canary_cannot_change_mandatory_verdict() {
    let baseline = assemble_report(checks(CheckStatus::Pass));
    for status in [
        DiagnosticStatus::Pass,
        DiagnosticStatus::Skip,
        DiagnosticStatus::Failure,
    ] {
        let mut report = baseline.clone();
        report.diagnostic_canary = Some(DiagnosticCanary {
            status,
            detail: "fixture".to_string(),
        });
        assert_eq!(report.verdict, baseline.verdict);
        assert_eq!(report.checks, baseline.checks);
    }
}

#[test]
fn json_shape_keeps_readiness_and_diagnostic_sections_distinct() {
    let mut report = assemble_report(checks(CheckStatus::Pass));
    report.diagnostic_canary = Some(DiagnosticCanary {
        status: DiagnosticStatus::Skip,
        detail: "not configured".to_string(),
    });
    let value = serde_json::to_value(report).expect("serialize report");
    assert_eq!(value["verdict"], "READY");
    assert!(value["checks"].is_array());
    assert_eq!(value["diagnostic_canary"]["status"], "SKIP");
    assert!(value.get("verified_image").is_none());
}

#[test]
fn human_render_keeps_mandatory_and_diagnostic_results_distinct() {
    let mut report = assemble_report(checks(CheckStatus::Pass));
    report.diagnostic_canary = Some(DiagnosticCanary {
        status: DiagnosticStatus::Failure,
        detail: "fixture failure".to_string(),
    });
    let rendered = render_human(&report);
    assert!(rendered.contains("readiness: READY"));
    assert!(rendered.contains("diagnostic canary: FAILURE: fixture failure"));
}

#[cfg(unix)]
fn fake_engine(dir: &Path, image_present: bool, userns_remap: bool) -> PathBuf {
    let image_id = "sha256:0000000000000000000000000000000000000000000000000000000000000000";
    let host = host_platform();
    let security_options = if userns_remap {
        "[name=userns-remap]"
    } else {
        "[]"
    };
    let image = if image_present {
        format!(
            "{{\"Id\":\"{image_id}\",\"RepoDigests\":[\"placeholder/worker@{image_id}\"],\"Architecture\":\"{}\"}}",
            host.architecture
        )
    } else {
        String::new()
    };
    let script = format!(
        "#!/bin/sh\ncase \"$1:$2:$3\" in\n  info:--format:*)\n    case \"$3\" in\n      *SecurityOptions*) printf '%s\\n' '{security_options}' ;;\n      *) printf '%s\\n' '{{\"ServerVersion\":\"test\",\"CgroupVersion\":\"2\",\"CgroupDriver\":\"systemd\"}}' ;;\n    esac\n    ;;\n  network:inspect:bridge) exit 0 ;;\n  image:inspect:*)\n    if [ \"$2\" = inspect ] && [ \"$3\" != --format ]; then\n      __PRESENT__\n    else\n      printf '%s\\n' '__IMAGE__'\n    fi\n    ;;\n  pull:*) exit 0 ;;\n  *) exit 1 ;;\nesac\n"
    )
    .replace(
        "__PRESENT__",
        if image_present { "exit 0" } else { "exit 1" },
    )
    .replace("__IMAGE__", &image);
    write_executable_script(dir, "fake-engine", &script)
}

#[cfg(unix)]
fn ready_fixture(image_present: bool, userns_remap: bool) -> (TempDir, Config, ProbeOptions) {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = Config::test_defaults(dir.path());
    for path in [
        &config.state_dir,
        &config.repo_storage_root,
        &config.workdir_base,
    ] {
        std::fs::create_dir_all(path).expect("create config path");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .expect("secure config path");
    }
    let cgroup_root = dir.path().join("cgroup");
    std::fs::create_dir_all(&cgroup_root).expect("create cgroup root");
    std::fs::write(cgroup_root.join("cgroup.controllers"), "cpu memory pids\n")
        .expect("write controllers");
    let engine = fake_engine(dir.path(), image_present, userns_remap);
    let options = ProbeOptions {
        cgroup_root,
        engine_binary: Some(engine),
    };
    config.sandbox.as_mut().expect("test sandbox").network = caduceus::config::SandboxNetwork::None;
    (dir, config, options)
}

#[cfg(unix)]
#[tokio::test]
async fn live_probe_reports_namespace_failure_without_running_dispatch() {
    let (_dir, config, options) = ready_fixture(true, true);
    let report = run_live_with_options(&config, &options).await;
    assert_eq!(report.verdict, ReadinessVerdict::Unavailable);
    let namespace = report
        .checks
        .iter()
        .find(|check| check.id == CheckId::Namespace)
        .expect("namespace check");
    assert_eq!(namespace.status, CheckStatus::Fail);
    assert!(namespace.remediation.is_some());
}

#[cfg(unix)]
#[tokio::test]
async fn live_probe_reports_missing_image_as_mandatory_failure() {
    let (_dir, config, options) = ready_fixture(false, false);
    let report = run_live_with_options(&config, &options).await;
    assert_eq!(report.verdict, ReadinessVerdict::Unavailable);
    assert_eq!(
        report
            .checks
            .iter()
            .find(|check| check.id == CheckId::Image)
            .expect("image check")
            .status,
        CheckStatus::Fail
    );
}

// The live probe's Platform check deliberately fails on non-Linux hosts
// (OCI workers require Linux), so the compliant-engine happy path can
// only reach ReadinessVerdict::Ready on Linux. Gate to target_os to keep
// the macOS CI gate green.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn live_probe_accepts_a_compliant_fake_engine() {
    let (_dir, config, options) = ready_fixture(true, false);
    let report = run_live_with_options(&config, &options).await;
    assert_eq!(
        report.verdict,
        ReadinessVerdict::Ready,
        "checks: {:?}",
        report.checks
    );
    assert!(report.verified_image.is_some());
    assert!(report
        .checks
        .iter()
        .all(|check| check.status == CheckStatus::Pass));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn live_probe_allows_nonwritable_group_access_on_state_and_worktree() {
    let (_dir, config, options) = ready_fixture(true, false);
    for path in [&config.state_dir, &config.workdir_base] {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o750))
            .expect("relax non-repository directory mode");
    }
    let report = run_live_with_options(&config, &options).await;
    assert_eq!(
        report.verdict,
        ReadinessVerdict::Ready,
        "checks: {:?}",
        report.checks
    );
}

#[cfg(unix)]
#[tokio::test]
async fn live_probe_requires_private_repository_storage_root() {
    let (_dir, config, options) = ready_fixture(true, false);
    std::fs::set_permissions(
        &config.repo_storage_root,
        std::fs::Permissions::from_mode(0o750),
    )
    .expect("relax repository storage mode");
    let report = run_live_with_options(&config, &options).await;
    let filesystem = report
        .checks
        .iter()
        .find(|check| check.id == CheckId::Filesystem)
        .expect("filesystem check");
    assert_eq!(filesystem.status, CheckStatus::Fail);
    assert!(filesystem.detail.contains("expected 700"));
}

#[cfg(unix)]
#[tokio::test]
async fn live_probe_reports_reserve_breach_as_filesystem_failure() {
    let (_dir, mut config, options) = ready_fixture(true, false);
    config
        .sandbox
        .as_mut()
        .expect("test sandbox")
        .reserved_host_disk_mb = u64::MAX;
    let report = run_live_with_options(&config, &options).await;
    assert_eq!(report.verdict, ReadinessVerdict::Unavailable);
    let filesystem = report
        .checks
        .iter()
        .find(|check| check.id == CheckId::Filesystem)
        .expect("filesystem check");
    assert_eq!(filesystem.status, CheckStatus::Fail);
    assert!(filesystem
        .remediation
        .as_deref()
        .is_some_and(|hint| !hint.is_empty()));
}

#[cfg(unix)]
#[tokio::test]
async fn live_probe_reports_missing_cgroup_controller() {
    let (dir, config, options) = ready_fixture(true, false);
    std::fs::write(
        dir.path().join("cgroup").join("cgroup.controllers"),
        "cpu memory\n",
    )
    .expect("remove pids controller");
    let report = run_live_with_options(&config, &options).await;
    assert_eq!(report.verdict, ReadinessVerdict::Unavailable);
    let resources = report
        .checks
        .iter()
        .find(|check| check.id == CheckId::Resources)
        .expect("resources check");
    assert_eq!(resources.status, CheckStatus::Fail);
    assert!(resources.detail.contains("pids"));
}

#[test]
fn human_render_includes_sqlite_store_line() {
    let mut report = assemble_report(checks(CheckStatus::Pass));
    report.sqlite_store = Some(caduceus::store::SqliteStoreReport {
        present: true,
        db_bytes: 12345,
        wal_bytes: 67,
        freelist_pages: 8,
        page_count: 42,
        auto_vacuum_mode: "incremental".to_string(),
        quick_check_ok: true,
    });
    let rendered = render_human(&report);
    assert!(
        rendered.contains("sqlite store: state.db 12345 bytes, wal 67 bytes"),
        "got: {rendered}"
    );
    assert!(rendered.contains("freelist 8 of 42 pages"));
    assert!(rendered.contains("auto_vacuum=incremental"));
    assert!(rendered.contains("quick_check=ok"));

    let value = serde_json::to_value(&report).expect("serialize report");
    assert_eq!(value["sqlite_store"]["auto_vacuum_mode"], "incremental");
    assert_eq!(value["sqlite_store"]["freelist_pages"], 8);
}

#[test]
fn sqlite_store_field_absent_without_sqlite_backend() {
    let report = assemble_report(checks(CheckStatus::Pass));
    assert!(report.sqlite_store.is_none());
    let value = serde_json::to_value(&report).expect("serialize report");
    assert!(value.get("sqlite_store").is_none());
}

#[cfg(unix)]
#[tokio::test]
async fn live_probe_reports_sqlite_store_for_sqlite_backend() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = Config::test_defaults(dir.path());
    std::fs::create_dir_all(&config.state_dir).expect("mkdir state dir");

    // JSON backend: no store section.
    let json_report = run_live_with_options(&config, &ProbeOptions::default()).await;
    assert!(json_report.sqlite_store.is_none());

    // Seed an INCREMENTAL store and switch the backend.
    let db_path = config.state_dir.join(caduceus::store::DB_FILENAME);
    {
        let raw = rusqlite::Connection::open(&db_path).expect("open raw db");
        raw.execute_batch("PRAGMA auto_vacuum=INCREMENTAL; PRAGMA journal_mode=WAL;")
            .expect("set pragmas on empty file");
    }
    caduceus::store::open_in(&config.state_dir)
        .expect("open store")
        .execute_batch("CREATE TABLE doctor_probe (data TEXT NOT NULL);")
        .expect("create probe table");
    caduceus::store::checkpoint_wal(&config.state_dir).expect("checkpoint probe");
    config.state_backend = "sqlite".to_string();

    let report = run_live_with_options(&config, &ProbeOptions::default()).await;
    let store = report.sqlite_store.as_ref().expect("sqlite store reported");
    assert!(store.present);
    assert_eq!(store.auto_vacuum_mode, "incremental");
    assert!(store.db_bytes > 0);
    assert!(store.quick_check_ok);
    assert!(render_human(&report).contains("sqlite store:"));
}

#[test]
fn human_render_includes_disk_classes_and_degraded_log() {
    let mut report = assemble_report(checks(CheckStatus::Pass));
    report.disk_classes = vec![caduceus::state::retention::StateClassUsage {
        class: "attic".to_string(),
        bytes: 70,
    }];
    report.processor_log = Some(caduceus::readiness::ProcessorLogStatus { degraded: true });

    let rendered = render_human(&report);
    assert!(
        rendered.contains("disk classes (bytes): attic=70"),
        "got: {rendered}"
    );
    assert!(
        rendered.contains("processor log: rotation DEGRADED"),
        "got: {rendered}"
    );

    let value = serde_json::to_value(&report).expect("serialize report");
    assert_eq!(value["disk_classes"][0]["bytes"], 70);
    assert_eq!(value["processor_log"]["degraded"], true);
}

#[test]
fn disk_classes_and_processor_log_absent_by_default() {
    let report = assemble_report(checks(CheckStatus::Pass));
    assert!(report.disk_classes.is_empty());
    assert!(report.processor_log.is_none());
    let value = serde_json::to_value(&report).expect("serialize report");
    assert!(value.get("disk_classes").is_none());
    assert!(value.get("processor_log").is_none());
}

#[cfg(unix)]
#[tokio::test]
async fn live_probe_reports_disk_classes_and_degraded_processor_log() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut config = Config::test_defaults(dir.path());
    // The processor log lives at a custom log_path: the probe
    // must scan the configured path, not the default
    // `<state_dir>/processor.log`.
    config.log_path = dir.path().join("custom").join("processor.log");
    std::fs::create_dir_all(config.log_path.parent().expect("log parent")).expect("mkdir log dir");
    std::fs::create_dir_all(&config.state_dir).expect("mkdir state dir");
    std::fs::create_dir_all(config.state_dir.join("runs")).expect("mkdir runs");
    std::fs::write(
        config.state_dir.join("runs").join("run-1.log"),
        vec![b'x'; 100],
    )
    .expect("seed run artifact");
    std::fs::write(&config.log_path, "{\"event\":\"log_rotation_failed\"}\n")
        .expect("seed degraded marker");

    let report = run_live_with_options(&config, &ProbeOptions::default()).await;
    let runs = report
        .disk_classes
        .iter()
        .find(|class| class.class == "run_artifacts")
        .expect("run_artifacts usage reported");
    assert_eq!(runs.bytes, 100);
    let log = report.processor_log.expect("degraded log reported");
    assert!(log.degraded);

    // Healthy log: no processor_log section.
    std::fs::write(&config.log_path, "{\"event\":\"ok\"}\n").expect("seed healthy log");
    let report = run_live_with_options(&config, &ProbeOptions::default()).await;
    assert!(
        report.processor_log.is_none(),
        "healthy log reports no section"
    );
}
