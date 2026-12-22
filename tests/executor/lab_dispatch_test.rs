//! Two-phase lab dispatch contract (Track L, L3 #929).
//!
//! Pins the orchestration semantics over a scripted fake runner:
//! admission via L2's `lab_eligible` verbatim (incl. R33 fork
//! independence), setup→test call order with setup short-circuit,
//! test-phase offline-by-construction, per-phase wall routing,
//! repro verdicts (concordant/divergent/inconclusive), and the
//! over-ceiling kill path. No container engine is required; the
//! resolve+render pin uses the shared executor support fixtures.

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use caduceus::executor::lab_dispatch::{
    lab_phase_sandbox_config, lab_profile_for, map_lifecycle_outcome, run_lab_dispatch,
    LabDispatchRequest, LabPhase, LabPhaseResult, LabPhaseRun, LabPhaseRunRequest, LabPhaseRunner,
    LabPhaseStatus, LabReproVerdict, OciLabPhaseRunner,
};
use caduceus::executor::sandbox_renderer;
use caduceus::executor::sandbox_spec::{resolve, SandboxEngine};
use caduceus::github::fork_gate::ForkStatus;
use caduceus::infra::config::{
    Config, LabCeilings, LabConfig, LabEffort, LabForkPolicy, LabNetwork, LabProfile, LabResources,
    OciPullPolicy, SandboxNetwork,
};
use caduceus::infra::disk::DiskPressureGuard;
use caduceus::review::{RepositoryId, ReviewTarget};
use sha2::Digest;
use tokio_util::sync::CancellationToken;

mod support;

const IMAGE: &str =
    "ghcr.io/jrpbuilds/caduceus-lab@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn profile() -> LabProfile {
    LabProfile {
        image: IMAGE.to_string(),
        pull_policy: OciPullPolicy::IfMissing,
        setup_commands: vec![
            vec!["composer".to_string(), "install".to_string()],
            vec!["php".to_string(), "tool".to_string(), "init".to_string()],
        ],
        test_command: vec!["vendor/bin/phpunit".to_string()],
        network: LabNetwork {
            setup: SandboxNetwork::Unrestricted,
            test: SandboxNetwork::None,
        },
        // Distinct fixture walls prove per-phase routing; these are
        // test shapes, never operator guidance (E3 values ride in
        // real profiles).
        ceilings: LabCeilings {
            setup_wall_seconds: 1,
            test_wall_seconds: 2,
            repro_wall_seconds: 3,
        },
        resources: LabResources {
            cpus: 1.5,
            memory_mb: 512,
            pids: 128,
            tmpfs_mb: 64,
            shm_mb: 32,
        },
        effort: LabEffort::Medium,
    }
}

fn target() -> ReviewTarget {
    ReviewTarget {
        repository: RepositoryId {
            owner: "owner".to_string(),
            repo: "repo".to_string(),
        },
        pull_request: 7,
        head_sha: "a".repeat(40),
        base_sha: "b".repeat(40),
        base_ref: "main".to_string(),
        merge_base: "c".repeat(40),
    }
}

fn cfg_with_lab(profiles: BTreeMap<String, LabProfile>, allow_fork_prs: Vec<String>) -> Config {
    let mut cfg = Config::test_defaults(Path::new("/tmp"));
    cfg.lab = Some(LabConfig {
        fork_policy: LabForkPolicy { allow_fork_prs },
        profiles,
    });
    cfg
}

fn ok(log: &str) -> LabPhaseRun {
    LabPhaseRun {
        status: LabPhaseStatus::Passed,
        exit_code: Some(0),
        log: log.as_bytes().to_vec(),
    }
}

fn failed(exit_code: i32, log: &str) -> LabPhaseRun {
    LabPhaseRun {
        status: LabPhaseStatus::Failed,
        exit_code: Some(exit_code),
        log: log.as_bytes().to_vec(),
    }
}

fn timed_out() -> LabPhaseRun {
    LabPhaseRun {
        status: LabPhaseStatus::TimedOutKilled,
        exit_code: None,
        log: Vec::new(),
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = sha2::Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

#[derive(Debug, Default)]
struct FakeRunner {
    script: Mutex<VecDeque<LabPhaseRun>>,
    recorded: Mutex<Vec<LabPhaseRunRequest>>,
    hang_until_cancel: bool,
    saw_cancel: Arc<AtomicBool>,
}

impl FakeRunner {
    fn scripted(runs: Vec<LabPhaseRun>) -> Self {
        Self {
            script: Mutex::new(runs.into()),
            recorded: Mutex::new(Vec::new()),
            hang_until_cancel: false,
            saw_cancel: Arc::new(AtomicBool::new(false)),
        }
    }

    fn hanging() -> Self {
        Self {
            hang_until_cancel: true,
            ..Self::scripted(Vec::new())
        }
    }

    fn recorded(&self) -> Vec<LabPhaseRunRequest> {
        self.recorded.lock().expect("recorded lock").clone()
    }
}

impl LabPhaseRunner for FakeRunner {
    fn run_phase<'a>(
        &'a self,
        req: &'a LabPhaseRunRequest,
    ) -> Pin<Box<dyn Future<Output = LabPhaseRun> + Send + 'a>> {
        Box::pin(async move {
            self.recorded
                .lock()
                .expect("recorded lock")
                .push(req.clone());
            if self.hang_until_cancel {
                req.cancel.cancelled().await;
                self.saw_cancel.store(true, Ordering::SeqCst);
                return LabPhaseRun {
                    status: LabPhaseStatus::Cancelled,
                    exit_code: None,
                    log: Vec::new(),
                };
            }
            self.script
                .lock()
                .expect("script lock")
                .pop_front()
                .expect("scripted runner run for every phase")
        })
    }
}

fn statuses(phases: &[LabPhaseResult]) -> Vec<(LabPhase, LabPhaseStatus)> {
    phases
        .iter()
        .map(|result| (result.phase, result.status))
        .collect()
}

// ---------------------------------------------------------------------------
// Admission (L2 predicate consumed verbatim)
// ---------------------------------------------------------------------------

#[test]
fn admission_none_without_lab_block() {
    let cfg = Config::test_defaults(Path::new("/tmp"));
    assert!(cfg.lab().is_none());
    assert!(lab_profile_for(&cfg, "owner/repo", &ForkStatus::SameRepo).is_none());
}

#[test]
fn admission_same_repo_with_profile() {
    let cfg = cfg_with_lab(
        BTreeMap::from([("owner/repo".to_string(), profile())]),
        Vec::new(),
    );
    let found = lab_profile_for(&cfg, "owner/repo", &ForkStatus::SameRepo)
        .expect("same-repo profile admits");
    assert_eq!(found.image, IMAGE);
    assert_eq!(found.test_command, vec!["vendor/bin/phpunit"]);
}

#[test]
fn admission_fork_uses_lab_policy_not_review_policy() {
    let profiles = BTreeMap::from([("owner/repo".to_string(), profile())]);
    // No lab fork enable: a fork gets no lab run even though a
    // review-side allow_fork_prs elsewhere might admit the review.
    let denied = cfg_with_lab(profiles.clone(), Vec::new());
    assert!(
        lab_profile_for(
            &denied,
            "owner/repo",
            &ForkStatus::Fork {
                head_repo: "someone/fork".to_string(),
            },
        )
        .is_none(),
        "fork without lab_fork_policy enable is denied (R33)"
    );
    let allowed = cfg_with_lab(profiles, vec!["owner/repo".to_string()]);
    assert!(lab_profile_for(
        &allowed,
        "owner/repo",
        &ForkStatus::Fork {
            head_repo: "someone/fork".to_string(),
        },
    )
    .is_some());
    // A lab enable for a different base slug does not admit this base.
    let other = cfg_with_lab(
        BTreeMap::from([("owner/repo".to_string(), profile())]),
        vec!["other/repo".to_string()],
    );
    assert!(lab_profile_for(
        &other,
        "owner/repo",
        &ForkStatus::Fork {
            head_repo: "someone/fork".to_string(),
        },
    )
    .is_none());
}

#[test]
fn admission_missing_identity_and_profile_less_repo_denied() {
    let cfg = cfg_with_lab(
        BTreeMap::from([("owner/repo".to_string(), profile())]),
        vec!["owner/repo".to_string()],
    );
    assert!(lab_profile_for(&cfg, "owner/repo", &ForkStatus::HeadRepoMissing).is_none());
    assert!(lab_profile_for(
        &cfg,
        "owner/repo",
        &ForkStatus::BaseRepoMissing {
            head_repo: "someone/fork".to_string(),
        },
    )
    .is_none());
    assert!(lab_profile_for(&cfg, "other/repo", &ForkStatus::SameRepo).is_none());
}

// ---------------------------------------------------------------------------
// Orchestration over the scripted runner
// ---------------------------------------------------------------------------

#[tokio::test]
async fn happy_path_order_walls_and_networks() {
    let profile = profile();
    let target = target();
    let head = tempfile::tempdir().expect("head tempdir");
    let runner = FakeRunner::scripted(vec![ok("setup-1"), ok("setup-2"), ok("tests ok")]);
    let req = LabDispatchRequest {
        profile: &profile,
        target: &target,
        run_id: "run-1".to_string(),
        head_checkout: head.path(),
        base_checkout: None,
        repro: false,
        cancellation: CancellationToken::new(),
    };
    let outcome = run_lab_dispatch(&runner, &req).await;
    assert_eq!(outcome.repro, LabReproVerdict::NotRequested);
    assert_eq!(
        statuses(&outcome.phases),
        vec![
            (LabPhase::Setup, LabPhaseStatus::Passed),
            (LabPhase::Setup, LabPhaseStatus::Passed),
            (LabPhase::Test, LabPhaseStatus::Passed),
        ]
    );
    assert_eq!(outcome.phases[2].exit_code, Some(0));
    assert_eq!(
        outcome.phases[2].output_sha256,
        Some(sha256_hex(b"tests ok"))
    );
    assert_eq!(outcome.phases[2].output_len, 8);

    let recorded = runner.recorded();
    assert_eq!(recorded.len(), 3);
    assert_eq!(recorded[0].argv, vec!["composer", "install"]);
    assert_eq!(recorded[1].argv, vec!["php", "tool", "init"]);
    assert_eq!(recorded[2].argv, vec!["vendor/bin/phpunit"]);
    // Per-phase walls routed from the distinct fixture ceilings.
    assert_eq!(recorded[0].wall, Duration::from_secs(1));
    assert_eq!(recorded[1].wall, Duration::from_secs(1));
    assert_eq!(recorded[2].wall, Duration::from_secs(2));
    // Setup rides the profile setup network; test is forced offline.
    assert_eq!(recorded[0].network, SandboxNetwork::Unrestricted);
    assert_eq!(recorded[2].network, SandboxNetwork::None);
    assert!(recorded
        .iter()
        .all(|r| r.checkout == head.path().to_path_buf() && r.image == IMAGE));
    assert!(
        recorded[0].run_id != recorded[2].run_id,
        "phase run ids are unique per container"
    );
}

#[tokio::test]
async fn setup_failure_short_circuits_in_call_order() {
    let profile = profile();
    let target = target();
    let head = tempfile::tempdir().expect("head tempdir");
    let runner = FakeRunner::scripted(vec![ok("setup-1"), failed(3, "boom")]);
    let req = LabDispatchRequest {
        profile: &profile,
        target: &target,
        run_id: "run-2".to_string(),
        head_checkout: head.path(),
        base_checkout: Some(head.path()),
        repro: true,
        cancellation: CancellationToken::new(),
    };
    let outcome = run_lab_dispatch(&runner, &req).await;
    assert_eq!(outcome.repro, LabReproVerdict::Inconclusive);
    assert_eq!(
        statuses(&outcome.phases),
        vec![
            (LabPhase::Setup, LabPhaseStatus::Passed),
            (LabPhase::Setup, LabPhaseStatus::Failed),
            (LabPhase::Test, LabPhaseStatus::NotRun),
        ]
    );
    assert_eq!(outcome.phases[1].exit_code, Some(3));
    assert_eq!(
        runner.recorded().len(),
        2,
        "no container runs after the setup failure"
    );
}

#[tokio::test]
async fn setup_timeout_short_circuits() {
    let profile = profile();
    let target = target();
    let head = tempfile::tempdir().expect("head tempdir");
    let runner = FakeRunner::scripted(vec![timed_out()]);
    let req = LabDispatchRequest {
        profile: &profile,
        target: &target,
        run_id: "run-3".to_string(),
        head_checkout: head.path(),
        base_checkout: None,
        repro: false,
        cancellation: CancellationToken::new(),
    };
    let outcome = run_lab_dispatch(&runner, &req).await;
    assert_eq!(
        statuses(&outcome.phases),
        vec![
            (LabPhase::Setup, LabPhaseStatus::TimedOutKilled),
            (LabPhase::Setup, LabPhaseStatus::NotRun),
            (LabPhase::Test, LabPhaseStatus::NotRun),
        ]
    );
    assert_eq!(runner.recorded().len(), 1);
}

#[tokio::test]
async fn repro_divergent_when_base_and_head_differ() {
    let profile = profile();
    let target = target();
    let head = tempfile::tempdir().expect("head tempdir");
    let base = tempfile::tempdir().expect("base tempdir");
    let runner = FakeRunner::scripted(vec![
        ok("setup-1"),
        ok("setup-2"),
        failed(1, "head failures"),
        ok("base-setup-1"),
        ok("base-setup-2"),
        ok("base passes"),
    ]);
    let req = LabDispatchRequest {
        profile: &profile,
        target: &target,
        run_id: "run-4".to_string(),
        head_checkout: head.path(),
        base_checkout: Some(base.path()),
        repro: true,
        cancellation: CancellationToken::new(),
    };
    let outcome = run_lab_dispatch(&runner, &req).await;
    assert_eq!(outcome.repro, LabReproVerdict::Divergent);
    assert_eq!(
        statuses(&outcome.phases),
        vec![
            (LabPhase::Setup, LabPhaseStatus::Passed),
            (LabPhase::Setup, LabPhaseStatus::Passed),
            (LabPhase::Test, LabPhaseStatus::Failed),
            (LabPhase::ReproSetup, LabPhaseStatus::Passed),
            (LabPhase::ReproSetup, LabPhaseStatus::Passed),
            (LabPhase::ReproTest, LabPhaseStatus::Passed),
        ]
    );
    let recorded = runner.recorded();
    // Repro test rides the repro wall, offline, at the base checkout.
    assert_eq!(recorded[5].wall, Duration::from_secs(3));
    assert_eq!(recorded[5].network, SandboxNetwork::None);
    assert_eq!(recorded[5].checkout, base.path().to_path_buf());
    assert_eq!(recorded[3].wall, Duration::from_secs(1));
    // Attribution: both digests ride in the outcome.
    assert_eq!(
        outcome.phases[2].output_sha256,
        Some(sha256_hex(b"head failures"))
    );
    assert_eq!(
        outcome.phases[5].output_sha256,
        Some(sha256_hex(b"base passes"))
    );
}

#[tokio::test]
async fn repro_concordant_when_outcomes_match() {
    let profile = profile();
    let target = target();
    let head = tempfile::tempdir().expect("head tempdir");
    let base = tempfile::tempdir().expect("base tempdir");
    let runner = FakeRunner::scripted(vec![
        ok("setup-1"),
        ok("setup-2"),
        failed(1, "same failures"),
        ok("setup-1"),
        ok("setup-2"),
        failed(1, "same failures"),
    ]);
    let req = LabDispatchRequest {
        profile: &profile,
        target: &target,
        run_id: "run-5".to_string(),
        head_checkout: head.path(),
        base_checkout: Some(base.path()),
        repro: true,
        cancellation: CancellationToken::new(),
    };
    let outcome = run_lab_dispatch(&runner, &req).await;
    assert_eq!(outcome.repro, LabReproVerdict::Concordant);
}

#[tokio::test]
async fn repro_inconclusive_on_repro_timeout_and_base_setup_failure() {
    let profile = profile();
    let target = target();
    let head = tempfile::tempdir().expect("head tempdir");
    let base = tempfile::tempdir().expect("base tempdir");

    // Repro test times out: timing is never attributed.
    let runner = FakeRunner::scripted(vec![
        ok("s1"),
        ok("s2"),
        ok("head ok"),
        ok("s1"),
        ok("s2"),
        timed_out(),
    ]);
    let req = LabDispatchRequest {
        profile: &profile,
        target: &target,
        run_id: "run-6".to_string(),
        head_checkout: head.path(),
        base_checkout: Some(base.path()),
        repro: true,
        cancellation: CancellationToken::new(),
    };
    let outcome = run_lab_dispatch(&runner, &req).await;
    assert_eq!(outcome.repro, LabReproVerdict::Inconclusive);
    assert_eq!(outcome.phases.len(), 6);

    // Base setup fails: remaining repro phases are NotRun rows.
    let runner = FakeRunner::scripted(vec![
        ok("s1"),
        ok("s2"),
        failed(1, "head fail"),
        failed(7, "base setup boom"),
    ]);
    let req = LabDispatchRequest {
        profile: &profile,
        target: &target,
        run_id: "run-7".to_string(),
        head_checkout: head.path(),
        base_checkout: Some(base.path()),
        repro: true,
        cancellation: CancellationToken::new(),
    };
    let outcome = run_lab_dispatch(&runner, &req).await;
    assert_eq!(outcome.repro, LabReproVerdict::Inconclusive);
    assert_eq!(
        statuses(&outcome.phases),
        vec![
            (LabPhase::Setup, LabPhaseStatus::Passed),
            (LabPhase::Setup, LabPhaseStatus::Passed),
            (LabPhase::Test, LabPhaseStatus::Failed),
            (LabPhase::ReproSetup, LabPhaseStatus::Failed),
            (LabPhase::ReproSetup, LabPhaseStatus::NotRun),
            (LabPhase::ReproTest, LabPhaseStatus::NotRun),
        ]
    );
}

#[tokio::test]
async fn over_ceiling_phase_is_killed_and_dispatch_returns() {
    let mut profile = profile();
    profile.setup_commands = Vec::new();
    profile.ceilings.test_wall_seconds = 1;
    let target = target();
    let head = tempfile::tempdir().expect("head tempdir");
    let runner = FakeRunner::hanging();
    let req = LabDispatchRequest {
        profile: &profile,
        target: &target,
        run_id: "run-8".to_string(),
        head_checkout: head.path(),
        base_checkout: None,
        repro: false,
        cancellation: CancellationToken::new(),
    };
    let outcome = run_lab_dispatch(&runner, &req).await;
    assert_eq!(
        statuses(&outcome.phases),
        vec![(LabPhase::Test, LabPhaseStatus::TimedOutKilled)]
    );
    assert!(
        runner.saw_cancel.load(Ordering::SeqCst),
        "the wall watcher cancelled the phase runner"
    );
}

#[tokio::test]
async fn caller_cancellation_before_wall_stays_cancelled() {
    let mut profile = profile();
    profile.setup_commands = Vec::new();
    let target = target();
    let head = tempfile::tempdir().expect("head tempdir");
    let runner = FakeRunner::scripted(vec![LabPhaseRun {
        status: LabPhaseStatus::Cancelled,
        exit_code: None,
        log: Vec::new(),
    }]);
    let req = LabDispatchRequest {
        profile: &profile,
        target: &target,
        run_id: "run-9".to_string(),
        head_checkout: head.path(),
        base_checkout: None,
        repro: false,
        cancellation: CancellationToken::new(),
    };
    let outcome = run_lab_dispatch(&runner, &req).await;
    assert_eq!(
        statuses(&outcome.phases),
        vec![(LabPhase::Test, LabPhaseStatus::Cancelled)],
        "an early cancel is not re-labelled a wall kill"
    );
}

// ---------------------------------------------------------------------------
// Production spec construction + rendering pins
// ---------------------------------------------------------------------------

#[test]
fn lab_sandbox_config_maps_profile_and_passes_no_env() {
    let profile = profile();
    let base = Config::test_defaults(Path::new("/tmp")).sandbox().clone();
    let lab_cfg = lab_phase_sandbox_config(
        &base,
        &profile.image,
        profile.pull_policy,
        SandboxNetwork::None,
        &profile.resources,
    );
    assert_eq!(lab_cfg.image, IMAGE);
    assert_eq!(lab_cfg.engine, base.engine);
    assert_eq!(lab_cfg.resources.cpus, 1.5);
    assert_eq!(lab_cfg.resources.memory_mb, 512);
    assert_eq!(lab_cfg.resources.pids, 128);
    assert_eq!(lab_cfg.resources.tmpfs_mb, 64);
    assert_eq!(lab_cfg.resources.shm_mb, 32);
    assert_eq!(lab_cfg.network, SandboxNetwork::None);
    assert!(
        lab_cfg.pass_env.is_empty(),
        "no daemon secret may pass into a lab container by construction"
    );
    assert_eq!(lab_cfg.stop_timeout_seconds, base.stop_timeout_seconds);
    assert_eq!(lab_cfg.kill_timeout_seconds, base.kill_timeout_seconds);
}

#[test]
fn test_phase_resolves_and_renders_offline_with_profile_resources() {
    let profile = profile();
    let cfg = Config::test_defaults(Path::new("/tmp"));
    let base = cfg.sandbox().clone();
    let lab_cfg = lab_phase_sandbox_config(
        &base,
        &profile.image,
        profile.pull_policy,
        SandboxNetwork::None,
        &profile.resources,
    );
    let worktree: PathBuf = cfg.workdir_base.join("owner/repo/run-10");
    let mut runtime = support::runtime_facts(&cfg, "run-10", &worktree);
    runtime.worker_command = vec!["vendor/bin/phpunit".to_string()];
    let spec = support::executor_spec(&runtime);
    let resolved = resolve(&lab_cfg, &runtime, &spec).expect("lab spec resolves");
    let argv = sandbox_renderer::render_with_env_files(
        &resolved,
        SandboxEngine::Docker,
        &[PathBuf::from("/tmp/lab-env-file")],
    );
    let window = |a: &str, b: &str| argv.windows(2).any(|pair| pair[0] == a && pair[1] == b);
    assert!(
        window("--network", "none"),
        "test phase has no egress route"
    );
    assert!(!window("--network", "bridge"));
    assert!(!argv.iter().any(|token| token == "host"));
    assert!(window("--cpus", "1.5"));
    assert!(window("--memory", "512m"));
    assert!(window("--pids-limit", "128"));
    assert!(argv.iter().any(|token| token == IMAGE));
    assert!(argv.iter().any(|token| token == "vendor/bin/phpunit"));
    assert!(
        !argv
            .iter()
            .any(|token| token.contains("CADUCEUS_WORKER_LLM_API_KEY")),
        "no worker secret reaches lab argv"
    );
}

#[test]
fn lifecycle_outcome_mapping_arms() {
    use caduceus::infra::error::CaduceusError;
    use caduceus::worker::supervisor::SupervisorOutcome;

    fn sup(
        status: i32,
        signaled: bool,
        timed_out: bool,
        cancelled: bool,
        disk_pressure: bool,
    ) -> SupervisorOutcome {
        SupervisorOutcome {
            status,
            signaled,
            timed_out,
            cancelled,
            disk_pressure,
        }
    }

    let log = vec![1, 2, 3];
    let expected = |status: LabPhaseStatus, exit_code: Option<i32>| LabPhaseRun {
        status,
        exit_code,
        log: log.clone(),
    };

    // Timed out (incl. precedence over a simultaneous cancel flag).
    assert_eq!(
        map_lifecycle_outcome(Ok(sup(0, false, true, false, false)), log.clone())
            .expect("timed_out maps"),
        expected(LabPhaseStatus::TimedOutKilled, None)
    );
    assert_eq!(
        map_lifecycle_outcome(Ok(sup(0, false, true, true, false)), log.clone())
            .expect("timed_out precedence"),
        expected(LabPhaseStatus::TimedOutKilled, None)
    );
    // Caller cancellation.
    assert_eq!(
        map_lifecycle_outcome(Ok(sup(0, false, false, true, false)), log.clone())
            .expect("cancelled maps"),
        expected(LabPhaseStatus::Cancelled, None)
    );
    // Disk pressure is an error, never a pass — even at exit 0.
    assert_eq!(
        map_lifecycle_outcome(Ok(sup(0, false, false, false, true)), log.clone())
            .expect("disk_pressure maps"),
        expected(LabPhaseStatus::Errored, None)
    );
    // Clean pass.
    assert_eq!(
        map_lifecycle_outcome(Ok(sup(0, false, false, false, false)), log.clone())
            .expect("pass maps"),
        expected(LabPhaseStatus::Passed, Some(0))
    );
    // Non-zero exit carries the code; signalled carries none.
    assert_eq!(
        map_lifecycle_outcome(Ok(sup(3, false, false, false, false)), log.clone())
            .expect("failed maps"),
        expected(LabPhaseStatus::Failed, Some(3))
    );
    assert_eq!(
        map_lifecycle_outcome(Ok(sup(9, true, false, false, false)), log.clone())
            .expect("signaled maps"),
        expected(LabPhaseStatus::Failed, None)
    );
    assert_eq!(
        map_lifecycle_outcome(Ok(sup(0, true, false, false, false)), log.clone())
            .expect("signaled zero maps"),
        expected(LabPhaseStatus::Failed, None)
    );
    // Lifecycle-level cancellation maps like an outcome cancel;
    // any other lifecycle error propagates.
    assert_eq!(
        map_lifecycle_outcome(Err(CaduceusError::Cancelled), log.clone())
            .expect("cancelled error maps"),
        expected(LabPhaseStatus::Cancelled, None)
    );
    assert!(matches!(
        map_lifecycle_outcome(Err(CaduceusError::Config("boom".to_string())), log.clone()),
        Err(CaduceusError::Config(_))
    ));
}

#[tokio::test]
async fn production_runner_refuses_without_sandbox_stanza() {
    let mut cfg = Config::test_defaults(Path::new("/tmp"));
    cfg.sandbox = None;
    let runner = OciLabPhaseRunner::new(cfg, Arc::new(DiskPressureGuard::disabled()));
    let req = LabPhaseRunRequest {
        phase: LabPhase::Test,
        argv: vec!["true".to_string()],
        image: IMAGE.to_string(),
        pull_policy: OciPullPolicy::IfMissing,
        network: SandboxNetwork::None,
        resources: profile().resources.clone(),
        wall: Duration::from_secs(5),
        checkout: PathBuf::from("/tmp"),
        run_id: "lab-no-sandbox-test".to_string(),
        target: target(),
        cancel: CancellationToken::new(),
    };
    // No sandbox stanza: the phase is refused as Errored before
    // any probe/engine work (engine_probe would panic on the
    // absent stanza if reached).
    let run = runner.run_phase(&req).await;
    assert_eq!(run, LabPhaseRun::errored());
}
