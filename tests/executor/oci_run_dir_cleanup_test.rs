//! Pre-container abort must leave no `oci-runs/<run_id>/` debris.
//!
//! Pins the secondary half of #452: the engine probe creates the
//! run dir before pass_env validation, so a dispatch that aborts
//! before the container starts must remove that dir on the way
//! out. Covers the two abort classes the fix targets:
//!
//! - `sandbox_spec::resolve` pass_env failure (missing env var)
//!   through the full `OciExecutor::run` path
//! - probe artifact-creation failure (partial run dir cleaned
//!   inside `engine_probe`)

#[path = "../fixtures/mod.rs"]
mod fixtures;

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::sync::Arc;

use caduceus::executor::engine_probe;
#[cfg(target_os = "linux")]
use caduceus::executor::oci::OciExecutor;
#[cfg(target_os = "linux")]
use caduceus::executor::Executor;
use caduceus::executor::ExecutorSpec;
use caduceus::github::issue::IssueKey;
use caduceus::infra::config::Config;
#[cfg(target_os = "linux")]
use caduceus::infra::disk::DiskPressureGuard;
use caduceus::infra::error::CaduceusError;
#[cfg(target_os = "linux")]
use caduceus::readiness::ProbeOptions;
use fixtures::write_executable_script;
use serial_test::serial;
use tempfile::TempDir;

const DIGEST: &str = "0000000000000000000000000000000000000000000000000000000000000000";
#[cfg(target_os = "linux")]
const MISSING_PASS_ENV: &str = "CADUCEUS_TEST_MISSING_452";

/// Compliant fake Docker CLI covering both the readiness gate and
/// the engine-probe `info --format` call.
fn write_fake_docker(dir: &Path) -> PathBuf {
    let host = caduceus::executor::oci_platform::host_platform();
    let image = format!(
        "{{\"Id\":\"sha256:{DIGEST}\",\"RepoDigests\":[\"placeholder/worker@sha256:{DIGEST}\"],\"Architecture\":\"{}\"}}",
        host.architecture
    );
    let script = format!(
        "#!/bin/sh\ncase \"$1:$2:$3\" in\n  info:--format:*)\n    case \"$3\" in\n      *SecurityOptions*) printf '%s\\n' '[]' ;;\n      *) printf '%s\\n' '{{\"ServerVersion\":\"test\",\"CgroupVersion\":\"2\",\"CgroupDriver\":\"systemd\"}}' ;;\n    esac\n    ;;\n  network:inspect:bridge) exit 0 ;;\n  image:inspect:*)\n    if [ \"$2\" = inspect ] && [ \"$3\" != --format ]; then\n      exit 0\n    else\n      printf '%s\\n' '{image}'\n    fi\n    ;;\n  pull:*) exit 0 ;;\n  *) exit 1 ;;\nesac\n"
    );
    write_executable_script(dir, "docker", &script)
}

fn secure_cfg(root: &Path) -> Config {
    let mut cfg = Config::test_defaults(root);
    for path in [&cfg.state_dir, &cfg.repo_storage_root, &cfg.workdir_base] {
        std::fs::create_dir_all(path).expect("create config path");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .expect("secure config path");
    }
    cfg.sandbox.as_mut().expect("test sandbox").network = caduceus::config::SandboxNetwork::None;
    cfg
}

fn worktree_for(cfg: &Config, run_id: &str) -> PathBuf {
    let worktree = cfg
        .workdir_base
        .join("test-owner")
        .join("test-repo")
        .join(run_id);
    std::fs::create_dir_all(&worktree).expect("create worktree");
    worktree
}

fn test_spec(cfg: &Config, run_id: &str) -> ExecutorSpec {
    ExecutorSpec {
        self_exe: "/usr/bin/caduceus".into(),
        target: caduceus::executor::WorkTarget::Issue(caduceus::executor::IssueWorkTarget {
            key: IssueKey::parse("test-owner/test-repo#1").expect("valid key"),
            title: "title".to_string(),
            body: "body".to_string(),
            labels: Vec::new(),
            branch_name: "automation/issue-1".to_string(),
        }),
        worktree: worktree_for(cfg, run_id),
        run_id: run_id.to_string(),
        context_json: r#"{"x":1}"#.to_string(),
        worker_command: vec!["python3".to_string(), "bridge.py".to_string()],
        cancellation: tokio_util::sync::CancellationToken::new(),
    }
}

#[cfg(target_os = "linux")]
fn oci_runs_count(state_dir: &Path) -> usize {
    let oci_runs = state_dir.join("oci-runs");
    match std::fs::read_dir(&oci_runs) {
        Ok(entries) => entries.filter_map(Result::ok).count(),
        Err(_) => 0,
    }
}

#[cfg(target_os = "linux")]
fn cgroup_fixture(root: &Path) -> PathBuf {
    let cgroup_root = root.join("cgroup");
    std::fs::create_dir_all(&cgroup_root).expect("create cgroup root");
    std::fs::write(cgroup_root.join("cgroup.controllers"), "cpu memory pids\n")
        .expect("write controllers");
    cgroup_root
}

/// A missing `pass_env` name fails resolve after the probe created
/// the run dir; the executor must remove that dir before returning.
#[cfg(target_os = "linux")]
#[tokio::test]
#[serial]
async fn pass_env_validation_failure_leaves_no_run_dir() {
    let tmp = TempDir::new().expect("tempdir");
    let stub_dir = TempDir::new().expect("stub dir");
    let fake_docker = write_fake_docker(stub_dir.path());

    let mut cfg = secure_cfg(tmp.path());
    cfg.sandbox
        .as_mut()
        .expect("test sandbox")
        .pass_env
        .push(MISSING_PASS_ENV.to_string());

    let before = oci_runs_count(&cfg.state_dir);

    let original_path = std::env::var("PATH").unwrap_or_default();
    std::env::set_var(
        "PATH",
        format!("{}:{original_path}", stub_dir.path().display()),
    );

    let options = ProbeOptions {
        cgroup_root: cgroup_fixture(tmp.path()),
        engine_binary: Some(fake_docker),
    };
    let executor = OciExecutor::new_with_readiness_options(
        cfg.clone(),
        Arc::new(DiskPressureGuard::from_config(&cfg)),
        options,
    );
    let result = executor.run(&test_spec(&cfg, "pass-env-abort")).await;

    std::env::set_var("PATH", &original_path);

    match result {
        Err(CaduceusError::Config(msg)) => {
            assert!(
                msg.contains(MISSING_PASS_ENV),
                "error must name the missing pass_env entry: {msg}"
            );
        }
        other => panic!("expected CaduceusError::Config; got: {other:?}"),
    }

    let after = oci_runs_count(&cfg.state_dir);
    assert_eq!(
        after, before,
        "pass_env abort must leave oci-runs/ unchanged (before={before}, after={after})"
    );
    assert!(
        !cfg.state_dir
            .join("oci-runs")
            .join("pass-env-abort")
            .exists(),
        "the aborted run's directory must not remain"
    );
}

/// When `create_output_dir` fails after the run dir exists, the probe
/// must remove the partial directory before returning.
#[cfg(unix)]
#[tokio::test]
#[serial]
async fn probe_artifact_failure_cleans_partial_run_dir() {
    let tmp = TempDir::new().expect("tempdir");
    let stub_dir = TempDir::new().expect("stub dir");
    write_fake_docker(stub_dir.path());

    let cfg = secure_cfg(tmp.path());
    let run_id = "probe-abort";
    let spec = test_spec(&cfg, run_id);

    // Pre-create the collision: run dir exists, but `output` is a
    // file so `create_dir_all(output)` fails after the probe's own
    // `create_dir_all(run_dir)` succeeds.
    let run_dir = cfg.state_dir.join("oci-runs").join(run_id);
    std::fs::create_dir_all(&run_dir).expect("create run dir");
    std::fs::write(run_dir.join("output"), b"not-a-directory").expect("seed output file");
    assert!(run_dir.exists(), "run dir must exist before the probe");

    let original_path = std::env::var("PATH").unwrap_or_default();
    std::env::set_var(
        "PATH",
        format!("{}:{original_path}", stub_dir.path().display()),
    );

    let result = engine_probe::probe_runtime_facts_with_daemon_id(&cfg, &spec, "test-daemon").await;

    std::env::set_var("PATH", &original_path);

    match result {
        Err(CaduceusError::OciIdentityUnsupported { .. }) => {}
        other => panic!("expected OciIdentityUnsupported; got: {other:?}"),
    }
    assert!(
        !run_dir.exists(),
        "partial run dir must be removed on artifact-creation failure"
    );
}
