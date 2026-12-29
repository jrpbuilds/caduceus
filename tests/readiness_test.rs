use caduceus::config::{Config, GhRunner, GhRunnerOutput, GitHubAppConfig, TokenEnv};
use caduceus::error::CaduceusError;
use caduceus::executor::oci_platform::host_platform;
use caduceus::readiness::{
    assemble_report, probe_github_app, render_human, run_live_with_options, tick_freshness_at,
    tick_freshness_report, CheckId, CheckResult, CheckStatus, DiagnosticCanary, DiagnosticStatus,
    GithubAppDiagnostic, ProbeOptions, ReadinessReport, ReadinessVerdict,
    TICK_FRESHNESS_STALE_SECONDS,
};
use caduceus::state::meta::MetaStore;
use chrono::{DateTime, Utc};
#[path = "fixtures/mod.rs"]
mod fixtures;
use fixtures::{tempdir, test_private_key_pem, write_executable_script};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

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
fn resolved_engine_prints_derived_kind_and_stays_optional_in_json() {
    // The resolved engine kind is derived at the executor seam
    // and printed by doctor; reports that never populate it
    // (dispatch path) omit the field.
    let mut report = assemble_report(checks(CheckStatus::Pass));
    let value = serde_json::to_value(&report).expect("serialize report");
    assert!(
        value.get("resolved_engine").is_none(),
        "unpopulated report omits the field"
    );
    report.resolved_engine = Some("oci (binary worker)".to_string());
    let rendered = render_human(&report);
    assert!(rendered.contains("engine: oci (binary worker) (derived)"));
    let value = serde_json::to_value(&report).expect("serialize report");
    assert_eq!(value["resolved_engine"], "oci (binary worker)");
}

#[cfg(unix)]
#[tokio::test]
async fn live_doctor_report_carries_derived_engine_kind() {
    let (_dir, config, options) = ready_fixture(false, false);
    let report = run_live_with_options(&config, &options).await;
    assert_eq!(
        report.resolved_engine.as_deref(),
        Some(caduceus::executor::oci_tail::resolved_engine_kind(&config)),
        "live doctor report populates the derived kind from config"
    );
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
fn fake_engine_with_cgroup(
    dir: &Path,
    image_present: bool,
    userns_remap: bool,
    podman_shaped: bool,
) -> PathBuf {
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
    let cgroup_json = if podman_shaped {
        "{\"ServerVersion\":\"test\",\"cgroupVersion\":\"v2\",\"cgroupManager\":\"systemd\"}"
    } else {
        "{\"ServerVersion\":\"test\",\"CgroupVersion\":\"2\",\"CgroupDriver\":\"systemd\"}"
    };
    let script = format!(
        "#!/bin/sh\ncase \"$1:$2:$3\" in\n  info:--format:*)\n    case \"$3\" in\n      *SecurityOptions*) printf '%s\\n' '{security_options}' ;;\n      *) printf '%s\\n' '{cgroup_json}' ;;\n    esac\n    ;;\n  network:inspect:bridge) exit 0 ;;\n  image:inspect:*)\n    if [ \"$2\" = inspect ] && [ \"$3\" != --format ]; then\n      __PRESENT__\n    else\n      printf '%s\\n' '__IMAGE__'\n    fi\n    ;;\n  pull:*) exit 0 ;;\n  *) exit 1 ;;\nesac\n"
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
    ready_fixture_with_cgroup(image_present, userns_remap, false)
}

#[cfg(unix)]
fn ready_fixture_with_cgroup(
    image_present: bool,
    userns_remap: bool,
    podman_shaped: bool,
) -> (TempDir, Config, ProbeOptions) {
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
    let engine = fake_engine_with_cgroup(dir.path(), image_present, userns_remap, podman_shaped);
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
async fn live_probe_accepts_podman_shaped_engine_info() {
    // Podman `info` JSON uses camelCase cgroup keys
    // (`cgroupManager` / `cgroupVersion: "v2"`), unlike Docker's
    // PascalCase (`CgroupDriver` / `CgroupVersion: "2"`). The doctor
    // cgroup probes must accept both shapes (D7 bake F1).
    let (_dir, config, options) = ready_fixture_with_cgroup(true, false, true);
    let report = run_live_with_options(&config, &options).await;
    assert_eq!(
        report.verdict,
        ReadinessVerdict::Ready,
        "checks: {:?}",
        report.checks
    );
    for id in [CheckId::Resources, CheckId::Primitives] {
        assert_eq!(
            report
                .checks
                .iter()
                .find(|check| check.id == id)
                .expect("check")
                .status,
            CheckStatus::Pass,
            "{id:?} must pass on podman-shaped info"
        );
    }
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
fn disk_classes_and_processor_log_absent_by_default() {
    let report = assemble_report(checks(CheckStatus::Pass));
    assert!(report.disk_classes.is_empty());
    assert!(report.processor_log.is_none());
    let value = serde_json::to_value(&report).expect("serialize report");
    assert!(value.get("disk_classes").is_none());
    assert!(value.get("processor_log").is_none());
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

// GitHub App doctor probe.

#[derive(Default)]
struct MapEnv {
    map: std::collections::HashMap<String, String>,
}

impl MapEnv {
    fn with(pairs: &[(&str, &str)]) -> Self {
        let mut env = Self::default();
        for (k, v) in pairs {
            env.map.insert((*k).to_string(), (*v).to_string());
        }
        env
    }
}

impl TokenEnv for MapEnv {
    fn get(&self, name: &str) -> Option<String> {
        self.map
            .get(name)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    }
}

struct StubGh {
    output: Result<GhRunnerOutput, ()>,
}

impl GhRunner for StubGh {
    fn run(&self) -> Result<GhRunnerOutput, CaduceusError> {
        match &self.output {
            Ok(out) => Ok(out.clone()),
            Err(()) => Err(CaduceusError::TokenResolution(
                "`gh` executable not found in PATH".to_string(),
            )),
        }
    }
}

const PROBE_INSTALLATION_ID: u64 = 194573525;
const PROBE_MOCK_TOKEN: &str = "ghs_probe_mock_token_value";

fn app_cfg(state_dir: &Path, api_base: &str, pinned: Option<u64>) -> Config {
    let mut cfg = Config::test_defaults(state_dir);
    cfg.api_base = api_base.to_string();
    cfg.github_app = Some(GitHubAppConfig {
        app_id: 1234567,
        private_key_path: None,
        private_key_env: Some("CADUCEUS_GITHUB_APP_PRIVATE_KEY".to_string()),
        installation_id: pinned,
    });
    cfg
}

fn pem_env() -> MapEnv {
    MapEnv::with(&[("CADUCEUS_GITHUB_APP_PRIVATE_KEY", test_private_key_pem())])
}

async fn mock_probe_exchange(server: &MockServer, status: u16, token: &str) {
    Mock::given(method("POST"))
        .and(path(format!(
            "/app/installations/{PROBE_INSTALLATION_ID}/access_tokens"
        )))
        .respond_with(
            ResponseTemplate::new(status).set_body_json(serde_json::json!({
                "token": token,
                "expires_at": "2030-01-01T00:00:00Z",
            })),
        )
        .mount(server)
        .await;
}

#[tokio::test]
async fn github_app_probe_is_absent_without_block() {
    let dir = tempdir("probe-absent");
    let cfg = Config::test_defaults(&dir);
    let diagnostic = probe_github_app(&cfg, &MapEnv::with(&[]), &StubGh { output: Err(()) }).await;
    assert!(diagnostic.is_none(), "no github_app block, no diagnostic");
}

#[tokio::test]
async fn github_app_probe_passes_with_pinned_installation() {
    let server = MockServer::start().await;
    mock_probe_exchange(&server, 201, PROBE_MOCK_TOKEN).await;
    let dir = tempdir("probe-pass");
    let cfg = app_cfg(&dir, &server.uri(), Some(PROBE_INSTALLATION_ID));
    let diagnostic = probe_github_app(&cfg, &pem_env(), &StubGh { output: Err(()) })
        .await
        .expect("diagnostic present");
    assert_eq!(diagnostic.status, DiagnosticStatus::Pass);
    assert!(
        diagnostic
            .detail
            .contains(&PROBE_INSTALLATION_ID.to_string()),
        "got: {}",
        diagnostic.detail
    );
    assert!(
        !diagnostic.detail.contains(PROBE_MOCK_TOKEN),
        "detail must never carry the minted token"
    );
}

#[tokio::test]
async fn github_app_probe_fails_when_exchange_rejected() {
    let server = MockServer::start().await;
    mock_probe_exchange(&server, 500, PROBE_MOCK_TOKEN).await;
    let dir = tempdir("probe-rejected");
    let cfg = app_cfg(&dir, &server.uri(), Some(PROBE_INSTALLATION_ID));
    let diagnostic = probe_github_app(&cfg, &pem_env(), &StubGh { output: Err(()) })
        .await
        .expect("diagnostic present");
    assert_eq!(diagnostic.status, DiagnosticStatus::Failure);
    assert!(!diagnostic.detail.contains(PROBE_MOCK_TOKEN));
}

#[tokio::test]
async fn github_app_probe_fails_closed_without_pem_even_with_static_token() {
    let dir = tempdir("probe-no-pem");
    let mut cfg = app_cfg(&dir, "https://api.github.com", Some(PROBE_INSTALLATION_ID));
    cfg.github_token = Some("static-token-value".to_string());
    let gh = StubGh {
        output: Ok(GhRunnerOutput {
            exit_status: 0,
            stdout: "gh-token-value".to_string(),
            stderr: String::new(),
        }),
    };
    let diagnostic = probe_github_app(&cfg, &MapEnv::with(&[]), &gh)
        .await
        .expect("diagnostic present");
    assert_eq!(diagnostic.status, DiagnosticStatus::Failure);
    assert!(
        diagnostic
            .detail
            .contains("CADUCEUS_GITHUB_APP_PRIVATE_KEY"),
        "got: {}",
        diagnostic.detail
    );
}

#[test]
fn github_app_diagnostic_renders_in_human_report() {
    let mut report = assemble_report(vec![]);
    report.diagnostic_github_app = Some(GithubAppDiagnostic {
        status: DiagnosticStatus::Pass,
        detail: "github app installation token minted (pinned installation 194573525)".to_string(),
    });
    let rendered = render_human(&report);
    assert!(
        rendered.contains("diagnostic github_app: PASS:"),
        "got: {rendered}"
    );
    // And it stays out of the mandatory verdict.
    assert_eq!(report.verdict, ReadinessVerdict::Ready);
}

#[test]
fn tick_freshness_threshold_matches_legacy_surface() {
    // The deleted Python surface used 30 minutes.
    assert_eq!(TICK_FRESHNESS_STALE_SECONDS, 1800);
}

#[test]
fn tick_freshness_fresh_stale_and_never_run() {
    let now: DateTime<Utc> = "2026-12-22T12:00:00Z".parse().unwrap();

    let fresh = tick_freshness_at(
        Some(now - chrono::Duration::seconds(60)),
        Some(now - chrono::Duration::seconds(30)),
        now,
    );
    assert_eq!(fresh.age_seconds, Some(60));
    assert!(!fresh.stale);
    assert!(fresh.describe().starts_with("fresh"));

    let stale = tick_freshness_at(
        Some(now - chrono::Duration::seconds(TICK_FRESHNESS_STALE_SECONDS)),
        None,
        now,
    );
    assert_eq!(stale.age_seconds, Some(TICK_FRESHNESS_STALE_SECONDS));
    assert!(stale.stale);
    assert!(stale.describe().starts_with("STALE"));

    let never = tick_freshness_at(None, None, now);
    assert_eq!(never.age_seconds, None);
    assert!(!never.stale);
    assert_eq!(never.describe(), "no tick recorded yet");
}

#[test]
fn tick_freshness_renders_and_stays_out_of_verdict() {
    let now: DateTime<Utc> = "2026-12-22T12:00:00Z".parse().unwrap();
    let mut report = assemble_report(checks(CheckStatus::Pass));
    assert!(report.tick_freshness.is_none());
    report.tick_freshness = Some(tick_freshness_at(
        Some(now - chrono::Duration::seconds(7200)),
        None,
        now,
    ));
    let rendered = render_human(&report);
    assert!(
        rendered.contains("tick freshness: STALE"),
        "got: {rendered}"
    );
    // Informational only: mandatory verdict unchanged.
    assert_eq!(report.verdict, ReadinessVerdict::Ready);
    // JSON carries the section additively.
    let json = serde_json::to_value(&report).expect("serialize report");
    assert_eq!(json["tick_freshness"]["stale"], serde_json::json!(true));
    assert_eq!(
        json["tick_freshness"]["age_seconds"],
        serde_json::json!(7200)
    );
}

#[test]
fn tick_freshness_report_omits_missing_state() {
    let dir = tempdir("tick-freshness-missing");
    let missing = dir.join("no-such-state-dir");
    let cfg = Config::test_defaults(&missing);
    assert!(tick_freshness_report(&cfg).is_none());
}

#[test]
fn tick_freshness_report_reads_sqlite_backend() {
    // A sqlite install persists tick timestamps in state.db,
    // not state_meta.json; the freshness read must follow the
    // configured backend.
    let dir = tempdir("tick-freshness-sqlite");
    let mut cfg = Config::test_defaults(&dir);
    cfg.state_backend = "sqlite".to_string();
    std::fs::create_dir_all(&cfg.state_dir).expect("mkdir state dir");
    let started = Utc::now() - chrono::Duration::seconds(60);
    MetaStore::open_sqlite(&cfg.state_dir)
        .expect("open sqlite meta")
        .update(|meta| meta.last_tick_started = Some(started))
        .expect("store tick timestamps");

    let report = tick_freshness_report(&cfg).expect("freshness from sqlite store");
    assert_eq!(report.last_tick_started_at, Some(started));
    assert!(!report.stale, "60s-old tick must be fresh: {report:?}");
}

const DOCTOR_IMAGE: &str = concat!(
    "placeholder/worker@sha256:",
    "0000000000000000000000000000000000000000000000000000000000000000"
);
const WORKER_KEY: &str = "CADUCEUS_WORKER_LLM_API_KEY";
const SENTINEL: &str = "doctor-worker-key-sentinel";

fn doctor_json(root: &Path, userns_remap: bool) -> (Option<i32>, ReadinessReport) {
    use std::os::unix::fs::DirBuilderExt;

    for name in ["state", "repos", "projects"] {
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(root.join(name))
            .expect("private doctor directory");
    }
    let config = root.join("config.yaml");
    std::fs::write(
        &config,
        format!(
            "state_dir: ~/state
repo_storage_root: ~/repos
sandbox:
  engine: docker
  image: {DOCTOR_IMAGE}
  reserved_host_disk_mb: 0
  network: unrestricted
  pass_env: [{WORKER_KEY}]
"
        ),
    )
    .expect("write doctor config");

    fake_engine_with_cgroup(root, true, userns_remap, false);
    // The executor unlinks the worker env file immediately after create returns.
    write_executable_script(
        root,
        "docker",
        r#"#!/bin/sh
set -eu
case "$1" in
  network)
    [ "$*" = "network inspect bridge" ] && : > bridge.probed
    exec ./fake-engine "$@" ;;
  info|image|pull) exec ./fake-engine "$@" ;;
  create)
    printf '%s\0' "$@" >> create.args
    /usr/bin/env > engine.env
    while [ "$#" -gt 0 ]; do
      if [ "$1" = --env-file ]; then
        /bin/cat "$2" >> worker.env
      fi
      shift
    done
    echo 'stub refused create' >&2
    exit 1 ;;
  *) exit 1 ;;
esac
"#,
    );
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_caduceus"))
        .args(["doctor", "--json", "--canary-image", DOCTOR_IMAGE])
        .current_dir(root)
        .env_clear()
        .env("HOME", root)
        .env("TMPDIR", root)
        .env("PATH", root)
        .env("CADUCEUS_CONFIG", config)
        .env(WORKER_KEY, SENTINEL)
        .output()
        .expect("run doctor");
    let report: ReadinessReport = serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "invalid doctor JSON: {err}, status {}, stderr {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        )
    });
    assert_eq!(report.checks.len(), CheckId::ALL.len(), "{report:?}");
    (output.status.code(), report)
}

#[test]
fn doctor_json_reports_unsupported_namespace() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (exit, report) = doctor_json(dir.path(), true);
    assert_eq!(
        (exit, report.verdict),
        (Some(1), ReadinessVerdict::Unavailable),
        "{report:?}"
    );
    for (id, status) in [
        (CheckId::Engine, CheckStatus::Pass),
        (CheckId::Mode, CheckStatus::Pass),
        (CheckId::Namespace, CheckStatus::Fail),
    ] {
        assert_eq!(
            report.checks.iter().find(|c| c.id == id).map(|c| c.status),
            Some(status),
            "{id}: {report:?}"
        );
    }
    assert_eq!(
        report.diagnostic_canary.unwrap().status,
        DiagnosticStatus::Skip
    );
    assert!(!dir.path().join("create.args").exists());
}

#[cfg(target_os = "linux")]
#[test]
fn doctor_json_isolates_canary_on_ready_host() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();
    // Both CLI readiness passes use the host cgroup mount. Decide independently of the report.
    let has_controllers =
        std::fs::read_to_string("/sys/fs/cgroup/cgroup.controllers").is_ok_and(|controllers| {
            ["cpu", "memory", "pids"]
                .iter()
                .all(|name| controllers.split_whitespace().any(|item| item == *name))
        });
    let expected = if has_controllers {
        (Some(0), ReadinessVerdict::Ready)
    } else {
        (Some(1), ReadinessVerdict::Unavailable)
    };
    let (exit, report) = doctor_json(root, false);
    assert_eq!((exit, report.verdict), expected, "{report:?}");
    for id in CheckId::ALL {
        let status = if id == CheckId::Resources && !has_controllers {
            CheckStatus::Fail
        } else {
            CheckStatus::Pass
        };
        assert_eq!(
            report.checks.iter().find(|c| c.id == id).map(|c| c.status),
            Some(status),
            "{id}: {report:?}"
        );
    }
    assert!(
        root.join("bridge.probed").exists(),
        "configured sandbox must probe bridge"
    );
    let canary = report.diagnostic_canary.expect("diagnostic canary");
    if has_controllers {
        assert_eq!(canary.status, DiagnosticStatus::Failure);
        assert!(canary.detail.contains("stub refused create"), "{canary:?}");
        assert_isolated_canary_create(root);
    } else {
        assert_eq!(canary.status, DiagnosticStatus::Skip);
        assert!(!root.join("create.args").exists());
    }
}

#[cfg(target_os = "linux")]
fn assert_isolated_canary_create(root: &Path) {
    let argv = std::fs::read_to_string(root.join("create.args")).expect("canary create argv");
    let args: Vec<_> = argv.split_terminator('\0').collect();
    // Docker treats tokens following the image as the container command.
    let (&image, options) = args.split_last().expect("canary image");
    assert_eq!(image, DOCTOR_IMAGE, "expected pinned image last: {args:?}");
    assert!(
        !options.contains(&DOCTOR_IMAGE),
        "duplicate image: {args:?}"
    );
    assert_eq!(
        options
            .iter()
            .filter(|arg| matches!(arg.split('=').next(), Some("--network" | "--net")))
            .count(),
        1,
        "expected exactly one network option: {args:?}"
    );
    assert!(
        options.windows(2).any(|pair| pair == ["--network", "none"]),
        "expected --network none: {args:?}"
    );
    assert_eq!(
        options
            .iter()
            .filter(|arg| arg.starts_with("--env-file"))
            .count(),
        1
    );
    assert!(
        options
            .windows(2)
            .any(|pair| pair[0] == "--env-file" && Path::new(pair[1]).is_absolute()),
        "expected --env-file with an absolute path before the image: {args:?}"
    );
    let worker = std::fs::read_to_string(root.join("worker.env")).expect("canary env file");
    assert!(worker
        .lines()
        .any(|line| line == "CADUCEUS_ISSUE_ID=caduceus/doctor#1"));
    let engine = std::fs::read_to_string(root.join("engine.env")).expect("engine process env");
    for (surface, observed) in [
        ("argv", argv),
        ("worker env", worker),
        ("engine env", engine),
    ] {
        assert!(
            !observed.contains(WORKER_KEY) && !observed.contains(SENTINEL),
            "worker key leaked into {surface}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
#[serial_test::serial]
async fn readiness_engine_probe_does_not_inherit_daemon_secrets() {
    struct EnvRestore(Vec<(&'static str, Option<std::ffi::OsString>)>);
    impl Drop for EnvRestore {
        fn drop(&mut self) {
            for (k, v) in self.0.drain(..) {
                match v {
                    Some(val) => std::env::set_var(k, val),
                    None => std::env::remove_var(k),
                }
            }
        }
    }

    let (dir, config, mut options) = ready_fixture(false, false);
    let env_dump = dir.path().join("probe-env.txt");
    let script = format!(
        "#!/bin/sh\nenv >> \"{}\"\necho '{{\"ServerVersion\":\"27.0.0\"}}'\n",
        env_dump.display()
    );
    let stub = write_executable_script(dir.path(), "stub-engine", &script);
    options.engine_binary = Some(stub);

    let github_a = ["ghp", "_", "readiness_secret_a"].concat();
    let github_b = ["ghp", "_", "readiness_secret_b"].concat();
    let llm_key = ["sk", "-", "readiness-secret-c"].concat();
    let vars: [(&'static str, String); 5] = [
        ("CADUCEUS_GITHUB_TOKEN", github_a),
        ("GITHUB_TOKEN", github_b),
        ("CADUCEUS_LLM_API_KEY", llm_key),
        (
            "CADUCEUS_GITHUB_APP_PRIVATE_KEY",
            "pem-readiness-secret-d".to_string(),
        ),
        (
            "XDG_RUNTIME_DIR",
            "/run/user/1000-readiness-preserve".to_string(),
        ),
    ];
    let saved = vars
        .iter()
        .map(|(k, _)| (*k, std::env::var_os(k)))
        .collect::<Vec<_>>();
    let _guard = EnvRestore(saved);
    for (k, v) in &vars {
        std::env::set_var(k, v);
    }

    let _report = run_live_with_options(&config, &options).await;
    drop(_guard);

    let captured = std::fs::read_to_string(&env_dump).expect("stub engine dumped env");
    for (name, secret) in &vars[..4] {
        assert!(
            !captured.contains(secret) && !captured.contains(&format!("{name}=")),
            "readiness engine probe must not inherit {name}: {captured}"
        );
    }
    assert!(
        captured.contains("XDG_RUNTIME_DIR=/run/user/1000-readiness-preserve"),
        "readiness engine probe must preserve rootless session vars: {captured}"
    );
}
