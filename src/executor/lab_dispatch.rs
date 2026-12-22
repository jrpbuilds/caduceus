//! Two-phase lab dispatch (Track L, L3 #929; spec Phase 5, R32–R40).
//!
//! Runs a daemon-configured lab profile against a PR checkout in
//! OCI containment: setup commands (profile setup network), then
//! the test command **offline** (`--network none` by construction),
//! then an optional repro at the merge-base. There is no
//! single-phase path (R34): `run_lab_dispatch` always walks setup
//! before test, and a setup failure short-circuits with the
//! remaining phases recorded `NotRun` in call order.
//!
//! Boundaries (L3 slice): this module executes and reports an
//! internal outcome only. It persists nothing — the versioned
//! `LabResult` envelope, scrubbed digests, and capture fields are
//! L4's, and the internal names here deliberately avoid pre-spending
//! L4's wire names. It is not wired into the claim lifecycle yet
//! (that hook lands with L4/L5); admission and execution are fully
//! usable and tested standalone.
//!
//! The production runner reuses the closed executor machinery
//! unchanged: `engine_probe` → `sandbox_spec::resolve` (with a
//! synthetic lab `SandboxConfig`) → `sandbox_renderer` →
//! `oci_image::ensure_image_with_adapter` →
//! `oci_lifecycle::run_oci_lifecycle`. Nothing forks, wraps, or
//! extends that machinery; the lab image is acquired and verified
//! exactly like the review worker image (digest-only pin, pull
//! policy from the profile).

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use sha2::Digest;
use tokio_util::sync::CancellationToken;

use super::engine_probe;
use super::oci_env_file;
use super::oci_image;
use super::oci_lifecycle::{self, LifecycleTimeouts, OciAdapter};
use super::oci_platform;
use super::sandbox_renderer;
use super::sandbox_spec::{self, SandboxEngine};
use super::{ExecutorSpec, WorkTarget};
use crate::github::fork_gate::ForkStatus;
use crate::infra::config::{
    Config, LabProfile, LabResources, OciPullPolicy, SandboxConfig, SandboxNetwork,
    SandboxResources,
};
use crate::infra::disk::DiskPressureGuard;
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::repo::mirror::BareMirror;
use crate::repo::review_worktree::{review_worktree_path_from_root, ReviewWorktree};
use crate::review::ReviewTarget;
use crate::state::oci_run::OciRunDao;
use crate::state::{meta::MetaStore, store};
use crate::worker::supervisor::SupervisorOutcome;
use crate::worktree::GitRunner;

/// Backstop beyond a phase wall: if a runner ignores cancellation
/// entirely, the core gives up this long after the wall instead of
/// hanging the dispatch forever. The production runner observes
/// cancellation via the lifecycle race and returns at ~wall; this
/// bound only ever fires for a misbehaving runner.
const RUNNER_BACKSTOP_GRACE: Duration = Duration::from_secs(35);

// ---------------------------------------------------------------------------
// Admission
// ---------------------------------------------------------------------------

/// The lab profile for `base_repo` when the repo is lab-eligible,
/// else `None` (no dispatch, ever). Eligibility is L2's composed
/// predicate verbatim — profile present AND fork-lab allowed under
/// the lab block's own policy (never the review fork policy, R33).
pub fn lab_profile_for<'a>(
    cfg: &'a Config,
    base_repo: &str,
    status: &ForkStatus,
) -> Option<&'a LabProfile> {
    let lab = cfg.lab()?;
    lab.lab_eligible(base_repo, status)
        .then(|| lab.profile_for(base_repo))
        .flatten()
}

// ---------------------------------------------------------------------------
// Phase outcome types (internal; L4 maps these into its envelope)
// ---------------------------------------------------------------------------

/// One dispatch phase, in call order. Setup runs one container per
/// profile setup command; repro repeats setup+test at the base
/// checkout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LabPhase {
    Setup,
    Test,
    ReproSetup,
    ReproTest,
}

impl LabPhase {
    fn slug(self) -> &'static str {
        match self {
            LabPhase::Setup => "setup",
            LabPhase::Test => "test",
            LabPhase::ReproSetup => "repro-setup",
            LabPhase::ReproTest => "repro-test",
        }
    }
}

/// Terminal status of one phase container.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LabPhaseStatus {
    /// Exited 0.
    Passed,
    /// Exited non-zero.
    Failed,
    /// Killed at the phase wall (timeout, incl. lifecycle timeout).
    TimedOutKilled,
    /// Cancelled by the caller before the wall elapsed.
    Cancelled,
    /// Engine/infra failure (probe, acquire, create, disk pressure).
    Errored,
    /// Never started: an earlier setup failure short-circuited.
    NotRun,
}

/// Recorded result of one phase, in call order. The output digest
/// is computed in memory over the runner-captured log bytes for
/// repro attribution; scrubbing/persistence is L4's seam.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LabPhaseResult {
    pub phase: LabPhase,
    pub status: LabPhaseStatus,
    pub exit_code: Option<i32>,
    pub duration: Duration,
    pub output_sha256: Option<String>,
    pub output_len: u64,
}

impl LabPhaseResult {
    fn not_run(phase: LabPhase) -> Self {
        Self {
            phase,
            status: LabPhaseStatus::NotRun,
            exit_code: None,
            duration: Duration::ZERO,
            output_sha256: None,
            output_len: 0,
        }
    }

    fn is_terminal(&self) -> bool {
        matches!(self.status, LabPhaseStatus::Passed | LabPhaseStatus::Failed)
    }

    /// Attribution key for the repro comparison: identical keys are
    /// concordant, different terminal keys are divergent.
    fn outcome_key(&self) -> (LabPhaseStatus, Option<i32>, Option<String>) {
        (self.status, self.exit_code, self.output_sha256.clone())
    }
}

/// Base-vs-head repro verdict. `Divergent` is digest-attributable:
/// both phase results (with digests) ride in the outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LabReproVerdict {
    NotRequested,
    Concordant,
    Divergent,
    /// Repro requested but not fully run, or either side ended
    /// non-terminally (timeout/cancel/error): never attributed.
    Inconclusive,
}

/// The joined dispatch outcome: every phase in call order plus the
/// repro verdict. A setup failure yields
/// `[Failed|TimedOutKilled|Errored, NotRun, …]`, never a partial
/// silent success.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LabDispatchOutcome {
    pub phases: Vec<LabPhaseResult>,
    pub repro: LabReproVerdict,
}

// ---------------------------------------------------------------------------
// Runner seam
// ---------------------------------------------------------------------------

/// One phase execution request handed to a [`LabPhaseRunner`].
#[derive(Clone, Debug)]
pub struct LabPhaseRunRequest {
    pub phase: LabPhase,
    pub argv: Vec<String>,
    pub image: String,
    pub pull_policy: OciPullPolicy,
    pub network: SandboxNetwork,
    pub resources: LabResources,
    /// Whole-phase wall (probe/acquire/create/run/teardown-attempt
    /// included), from the profile ceilings.
    pub wall: Duration,
    /// Host checkout mounted read-write at `/workspace`.
    pub checkout: PathBuf,
    /// Unique per-container run id.
    pub run_id: String,
    pub target: ReviewTarget,
    /// Per-phase child token: cancelled at the wall and on outer
    /// cancellation. Runners must observe it and return promptly.
    pub cancel: CancellationToken,
}

/// Runner-reported phase result (pre-digest; the core hashes).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LabPhaseRun {
    pub status: LabPhaseStatus,
    pub exit_code: Option<i32>,
    pub log: Vec<u8>,
}

impl LabPhaseRun {
    pub fn errored() -> Self {
        Self {
            status: LabPhaseStatus::Errored,
            exit_code: None,
            log: Vec::new(),
        }
    }
}

/// Phase execution seam. The production implementation is
/// [`OciLabPhaseRunner`]; tests inject scripted fakes. Object-safe
/// in the house `Executor` trait style.
pub trait LabPhaseRunner: Send + Sync {
    fn run_phase<'a>(
        &'a self,
        req: &'a LabPhaseRunRequest,
    ) -> Pin<Box<dyn Future<Output = LabPhaseRun> + Send + 'a>>;
}

// ---------------------------------------------------------------------------
// Orchestration
// ---------------------------------------------------------------------------

/// Inputs to one two-phase dispatch. `head_checkout` /
/// `base_checkout` are daemon-materialised lab worktrees (see
/// [`materialise_lab_checkouts`]); the dispatch never creates or
/// removes checkouts itself.
#[derive(Clone, Debug)]
pub struct LabDispatchRequest<'a> {
    pub profile: &'a LabProfile,
    pub target: &'a ReviewTarget,
    /// Claim run id; phase run ids derive from it.
    pub run_id: String,
    pub head_checkout: &'a Path,
    /// Required iff `repro` is true.
    pub base_checkout: Option<&'a Path>,
    pub repro: bool,
    pub cancellation: CancellationToken,
}

/// Run setup → test → optional repro@base under the profile's
/// ceilings. See the module docs for the flow; the returned phases
/// are always in call order.
pub async fn run_lab_dispatch<R: LabPhaseRunner + ?Sized>(
    runner: &R,
    req: &LabDispatchRequest<'_>,
) -> LabDispatchOutcome {
    let mut phases: Vec<LabPhaseResult> = Vec::new();
    let mut seq = 0_u32;
    let mut next_run_id = |phase: LabPhase| {
        seq += 1;
        format!("{}-lab-{}-{}", req.run_id, phase.slug(), seq)
    };

    // Phase 1: setup at head. First failure short-circuits the
    // whole dispatch (remaining setup + test recorded NotRun).
    let mut setup_failed = false;
    for argv in &req.profile.setup_commands {
        let result = run_one_phase(
            runner,
            req,
            LabPhase::Setup,
            argv,
            req.profile.network.setup,
            Duration::from_secs(req.profile.ceilings.setup_wall_seconds),
            req.head_checkout.to_path_buf(),
            next_run_id(LabPhase::Setup),
        )
        .await;
        setup_failed = result.status != LabPhaseStatus::Passed;
        phases.push(result);
        if setup_failed {
            break;
        }
    }
    if setup_failed {
        for _ in phases.len()..req.profile.setup_commands.len() {
            phases.push(LabPhaseResult::not_run(LabPhase::Setup));
        }
        phases.push(LabPhaseResult::not_run(LabPhase::Test));
        return LabDispatchOutcome {
            phases,
            repro: if req.repro {
                LabReproVerdict::Inconclusive
            } else {
                LabReproVerdict::NotRequested
            },
        };
    }

    // Phase 2: test at head, offline by construction — the network
    // is forced to None here regardless of the profile (load-time
    // refusal in L2 is the first wall; this is the second).
    let test_result = run_one_phase(
        runner,
        req,
        LabPhase::Test,
        &req.profile.test_command,
        SandboxNetwork::None,
        Duration::from_secs(req.profile.ceilings.test_wall_seconds),
        req.head_checkout.to_path_buf(),
        next_run_id(LabPhase::Test),
    )
    .await;
    let head_test_key = test_result.outcome_key();
    let head_test_terminal = test_result.is_terminal();
    phases.push(test_result);

    if !req.repro {
        return LabDispatchOutcome {
            phases,
            repro: LabReproVerdict::NotRequested,
        };
    }

    // Phase 3: repro at base — same profile, base checkout, same
    // pinned image both sides (R37). Base setup runs under the
    // setup wall; the base test under the repro wall.
    let Some(base_checkout) = req.base_checkout else {
        return LabDispatchOutcome {
            phases,
            repro: LabReproVerdict::Inconclusive,
        };
    };
    let mut repro_test: Option<LabPhaseResult> = None;
    let mut repro_ran_clean = true;
    let mut repro_setup_ran = 0_usize;
    for argv in &req.profile.setup_commands {
        let result = run_one_phase(
            runner,
            req,
            LabPhase::ReproSetup,
            argv,
            req.profile.network.setup,
            Duration::from_secs(req.profile.ceilings.setup_wall_seconds),
            base_checkout.to_path_buf(),
            next_run_id(LabPhase::ReproSetup),
        )
        .await;
        repro_setup_ran += 1;
        repro_ran_clean = result.status == LabPhaseStatus::Passed;
        phases.push(result);
        if !repro_ran_clean {
            break;
        }
    }
    if !repro_ran_clean {
        for _ in repro_setup_ran..req.profile.setup_commands.len() {
            phases.push(LabPhaseResult::not_run(LabPhase::ReproSetup));
        }
        phases.push(LabPhaseResult::not_run(LabPhase::ReproTest));
    }
    if repro_ran_clean {
        let result = run_one_phase(
            runner,
            req,
            LabPhase::ReproTest,
            &req.profile.test_command,
            SandboxNetwork::None,
            Duration::from_secs(req.profile.ceilings.repro_wall_seconds),
            base_checkout.to_path_buf(),
            next_run_id(LabPhase::ReproTest),
        )
        .await;
        repro_test = Some(result.clone());
        phases.push(result);
    }

    let verdict = if repro_ran_clean && head_test_terminal {
        match &repro_test {
            Some(base) if base.is_terminal() => {
                if base.outcome_key() == head_test_key {
                    LabReproVerdict::Concordant
                } else {
                    LabReproVerdict::Divergent
                }
            }
            _ => LabReproVerdict::Inconclusive,
        }
    } else {
        LabReproVerdict::Inconclusive
    };
    LabDispatchOutcome {
        phases,
        repro: verdict,
    }
}

/// Abort-on-drop wrapper for the phase watcher task: if the
/// dispatch future is dropped mid-phase (caller cancellation),
/// the watcher is aborted with it instead of detaching and
/// sleeping out the remainder of the wall.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Run one phase under its wall: a watcher cancels the per-phase
/// child token at the wall; the runner (lifecycle) tears the
/// container down on that token. The backstop timeout only fires
/// for a runner that ignores cancellation.
#[allow(clippy::too_many_arguments)]
async fn run_one_phase<R: LabPhaseRunner + ?Sized>(
    runner: &R,
    req: &LabDispatchRequest<'_>,
    phase: LabPhase,
    argv: &[String],
    network: SandboxNetwork,
    wall: Duration,
    checkout: PathBuf,
    run_id: String,
) -> LabPhaseResult {
    let child = req.cancellation.child_token();
    let phase_req = LabPhaseRunRequest {
        phase,
        argv: argv.to_vec(),
        image: req.profile.image.clone(),
        pull_policy: req.profile.pull_policy,
        network,
        resources: req.profile.resources.clone(),
        wall,
        checkout,
        run_id,
        target: req.target.clone(),
        cancel: child.clone(),
    };
    let watcher_cancel = child.clone();
    let watcher = AbortOnDrop(tokio::spawn(async move {
        tokio::time::sleep(wall).await;
        watcher_cancel.cancel();
    }));
    let started = Instant::now();
    let waited =
        tokio::time::timeout(wall + RUNNER_BACKSTOP_GRACE, runner.run_phase(&phase_req)).await;
    watcher.0.abort();
    let duration = started.elapsed();
    match waited {
        Ok(run) => {
            // A cancellation landing at/after the wall is the wall
            // firing (lifecycle races cancel vs timeout biased to
            // cancel); an early cancel is the caller's.
            let status = if run.status == LabPhaseStatus::Cancelled && duration >= wall {
                LabPhaseStatus::TimedOutKilled
            } else {
                run.status
            };
            LabPhaseResult {
                phase,
                status,
                exit_code: run.exit_code,
                duration,
                output_sha256: Some(sha256_hex(&run.log)),
                output_len: run.log.len() as u64,
            }
        }
        Err(_) => {
            child.cancel();
            LabPhaseResult {
                phase,
                status: LabPhaseStatus::TimedOutKilled,
                exit_code: None,
                duration,
                output_sha256: Some(sha256_hex(&[])),
                output_len: 0,
            }
        }
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = sha2::Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

// ---------------------------------------------------------------------------
// Checkout materialisation
// ---------------------------------------------------------------------------

/// Fresh detached lab worktrees for one dispatch: head at the
/// target head SHA and, when `repro`, base at the persisted
/// merge-base. Materialised under the canonical review-worktree
/// root (host-path allow-list admission) from `mirror` — the
/// quarantine mirror for fork runs, exactly like review worktrees.
/// Fresh checkouts (never the review worktree itself) so setup
/// writes cannot mutate the digest-checked review tree.
#[derive(Clone, Debug)]
pub struct LabCheckouts {
    pub head: ReviewWorktree,
    pub base: Option<ReviewWorktree>,
}

/// Materialise the lab checkout pair. On a base failure the head
/// worktree is removed again so no orphan lab tree survives.
pub async fn materialise_lab_checkouts(
    runner: &GitRunner,
    mirror: &BareMirror,
    storage_root: &Path,
    target: &ReviewTarget,
    claim_run_id: &str,
    repro: bool,
) -> CaduceusResult<LabCheckouts> {
    let head_run_id = format!("{claim_run_id}-lab-head");
    let head_path = review_worktree_path_from_root(
        storage_root,
        &target.repository.owner,
        &target.repository.repo,
        &head_run_id,
    );
    let head =
        ReviewWorktree::create_review_at_path(runner, mirror, head_path, &head_run_id, target)
            .await?;
    if !repro {
        return Ok(LabCheckouts { head, base: None });
    }
    let base_run_id = format!("{claim_run_id}-lab-base");
    let base_path = review_worktree_path_from_root(
        storage_root,
        &target.repository.owner,
        &target.repository.repo,
        &base_run_id,
    );
    let mut base_target = target.clone();
    base_target.head_sha = target.merge_base.clone();
    match ReviewWorktree::create_review_at_path(
        runner,
        mirror,
        base_path,
        &base_run_id,
        &base_target,
    )
    .await
    {
        Ok(base) => Ok(LabCheckouts {
            head,
            base: Some(base),
        }),
        Err(err) => {
            let _ = ReviewWorktree::remove(runner, &head).await;
            Err(err)
        }
    }
}

/// Best-effort removal of materialised lab checkouts. Failures are
/// logged by the caller-visible `tracing::warn!` here and never
/// mask the dispatch outcome; the review-worktree GC is the sweep
/// of last resort.
pub async fn remove_lab_checkouts(runner: &GitRunner, checkouts: &LabCheckouts) {
    if let Err(err) = ReviewWorktree::remove(runner, &checkouts.head).await {
        tracing::warn!(
            error = %err,
            path = %checkouts.head.path.display(),
            "lab head worktree removal failed; GC will sweep"
        );
    }
    if let Some(base) = &checkouts.base {
        if let Err(err) = ReviewWorktree::remove(runner, base).await {
            tracing::warn!(
                error = %err,
                path = %base.path.display(),
                "lab base worktree removal failed; GC will sweep"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Production runner
// ---------------------------------------------------------------------------

/// Synthetic lab [`SandboxConfig`] for one phase: image, pull
/// policy, resources, and network from the phase request; engine
/// and stop/kill/reconcile timeouts borrowed from the daemon
/// sandbox config; `pass_env` empty so no daemon secret can enter
/// a lab container.
pub fn lab_phase_sandbox_config(
    base: &SandboxConfig,
    image: &str,
    pull_policy: OciPullPolicy,
    network: SandboxNetwork,
    resources: &LabResources,
) -> SandboxConfig {
    SandboxConfig {
        engine: base.engine,
        image: image.to_string(),
        pull_policy,
        resources: SandboxResources {
            cpus: resources.cpus,
            memory_mb: resources.memory_mb,
            pids: resources.pids,
            tmpfs_mb: resources.tmpfs_mb,
            shm_mb: resources.shm_mb,
        },
        network,
        pass_env: Vec::new(),
        model: None,
        base_url: None,
        verifier_model: None,
        stop_timeout_seconds: base.stop_timeout_seconds,
        kill_timeout_seconds: base.kill_timeout_seconds,
        reconcile_timeout_seconds: base.reconcile_timeout_seconds,
        reserved_host_disk_mb: base.reserved_host_disk_mb,
    }
}

/// Production [`LabPhaseRunner`] over the closed OCI machinery.
/// Requires a daemon `sandbox:` stanza (the engine probe reads its
/// engine; without one a phase returns `Errored` rather than
/// guessing an engine).
pub struct OciLabPhaseRunner {
    cfg: Config,
    disk: Arc<DiskPressureGuard>,
}

impl std::fmt::Debug for OciLabPhaseRunner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OciLabPhaseRunner")
            .field("state_dir", &self.cfg.state_dir)
            .finish_non_exhaustive()
    }
}

impl OciLabPhaseRunner {
    pub fn new(cfg: Config, disk: Arc<DiskPressureGuard>) -> Self {
        Self { cfg, disk }
    }
}

impl LabPhaseRunner for OciLabPhaseRunner {
    fn run_phase<'a>(
        &'a self,
        req: &'a LabPhaseRunRequest,
    ) -> Pin<Box<dyn Future<Output = LabPhaseRun> + Send + 'a>> {
        Box::pin(async move { self.run_phase_inner(req).await })
    }
}

impl OciLabPhaseRunner {
    async fn run_phase_inner(&self, req: &LabPhaseRunRequest) -> LabPhaseRun {
        let Some(base_sandbox) = self.cfg.sandbox.clone() else {
            tracing::warn!(
                run_id = %req.run_id,
                "lab phase refused: no sandbox config to borrow the engine from"
            );
            return LabPhaseRun::errored();
        };
        if let Err(err) = self.disk.try_acquire_oci() {
            tracing::warn!(error = %err, run_id = %req.run_id, "lab phase refused by disk-pressure gate");
            return LabPhaseRun::errored();
        }
        let daemon_id = match self.daemon_id() {
            Ok(id) => id,
            Err(err) => {
                tracing::warn!(error = %err, run_id = %req.run_id, "lab phase daemon identity failed");
                return LabPhaseRun::errored();
            }
        };
        let spec = ExecutorSpec {
            self_exe: std::env::current_exe().unwrap_or_default(),
            target: WorkTarget::PullRequest(req.target.clone()),
            worktree: req.checkout.clone(),
            run_id: req.run_id.clone(),
            context_json: "{}".to_string(),
            worker_command: req.argv.clone(),
            cancellation: req.cancel.clone(),
        };
        let mut runtime =
            match engine_probe::probe_runtime_facts_with_daemon_id(&self.cfg, &spec, &daemon_id)
                .await
            {
                Ok(runtime) => runtime,
                Err(err) => {
                    tracing::warn!(error = %err, run_id = %req.run_id, "lab phase probe failed");
                    return LabPhaseRun::errored();
                }
            };
        // Lab argv must reach the renderer: binary-worker mode
        // would empty the command and run the image entrypoint.
        runtime.binary_worker = false;
        let run_dir = self.cfg.state_dir.join("oci-runs").join(&req.run_id);
        match self
            .run_phase_prepared(req, &base_sandbox, &spec, &runtime, &run_dir, &daemon_id)
            .await
        {
            Ok(run) => run,
            Err(err) => {
                // Pre-create failures leave no container behind:
                // remove the freshly probed run dir (mirrors the
                // executor's prepare-failure cleanup).
                let _ = std::fs::remove_dir_all(&run_dir);
                tracing::warn!(error = %err, run_id = %req.run_id, "lab phase failed before/during lifecycle");
                LabPhaseRun::errored()
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_phase_prepared(
        &self,
        req: &LabPhaseRunRequest,
        base_sandbox: &SandboxConfig,
        spec: &ExecutorSpec,
        runtime: &sandbox_spec::RuntimeFacts,
        run_dir: &Path,
        daemon_id: &str,
    ) -> CaduceusResult<LabPhaseRun> {
        let engine = base_sandbox.engine;
        let lab_cfg = lab_phase_sandbox_config(
            base_sandbox,
            &req.image,
            req.pull_policy,
            req.network,
            &req.resources,
        );
        let resolved = sandbox_spec::resolve(&lab_cfg, runtime, spec)?;
        let db_path = self.cfg.state_dir.join(store::DB_FILENAME);
        let conn = store::open(&db_path)?;
        let dao = OciRunDao::new(conn);
        let env_map: BTreeMap<String, String> = resolved.environment().iter().cloned().collect();
        let env_file = oci_env_file::OciEnvFile::create(run_dir, &env_map)?;
        let argv = sandbox_renderer::render_with_env_files(
            &resolved,
            engine,
            &[env_file.path().to_path_buf()],
        );
        // Acquire + verify by digest under the profile pull
        // policy — the same machinery and provenance record as
        // the review worker image, scoped to this phase run.
        let host = oci_platform::host_platform();
        oci_image::ensure_image_with_adapter(
            crate::executor::oci_engine::OciImageAdapter::new(engine),
            engine,
            &req.image,
            req.pull_policy,
            &host,
            run_dir,
            &req.run_id,
        )
        .await?;
        let adapter = OciAdapter::new(
            engine,
            Arc::new(dao),
            self.cfg.state_dir.clone(),
            daemon_id.to_string(),
            spec.target.display(),
            sha256_hex(req.argv.join(" ").as_bytes()),
            argv,
            Some(env_file),
        );
        let timeouts = LifecycleTimeouts {
            worker_timeout: req.wall,
            stop_grace: Duration::from_secs(base_sandbox.stop_timeout_seconds),
            kill_timeout: Duration::from_secs(base_sandbox.kill_timeout_seconds),
        };
        let outcome = oci_lifecycle::run_oci_lifecycle(
            &resolved,
            &adapter,
            &timeouts,
            req.cancel.child_token(),
            self.disk.watchdog_token(),
        )
        .await;
        // The lifecycle retains the drained container log beside
        // the run; its on-disk capture is bounded by the lifecycle
        // log cap (`OCI_DIAGNOSTIC_MAX_BYTES`), identical on both
        // repro sides — this read-back inherits that bound; there
        // is no local cap.
        let log = std::fs::read(run_dir.join("engine.log")).unwrap_or_default();
        map_lifecycle_outcome(outcome, log)
    }

    fn daemon_id(&self) -> CaduceusResult<String> {
        let meta = if self.cfg.state_backend == "sqlite" {
            MetaStore::open_sqlite(&self.cfg.state_dir)?
        } else {
            MetaStore::open(&self.cfg.state_dir)?
        };
        meta.get_or_create_installation_uuid()
    }
}

/// Map a lifecycle outcome + retained engine log to the internal
/// phase run. Pure function of the outcome: this status/exit
/// decision feeds the repro verdict here and the persisted
/// `exec_*` fields at the L5 seam, so every arm is pinned.
/// Arm order is the precedence: timed-out beats cancelled beats
/// disk-pressure beats the pass test.
pub fn map_lifecycle_outcome(
    outcome: CaduceusResult<SupervisorOutcome>,
    log: Vec<u8>,
) -> CaduceusResult<LabPhaseRun> {
    match outcome {
        Ok(sup) if sup.timed_out => Ok(LabPhaseRun {
            status: LabPhaseStatus::TimedOutKilled,
            exit_code: None,
            log,
        }),
        Ok(sup) if sup.cancelled => Ok(LabPhaseRun {
            status: LabPhaseStatus::Cancelled,
            exit_code: None,
            log,
        }),
        Ok(sup) if sup.disk_pressure => Ok(LabPhaseRun {
            status: LabPhaseStatus::Errored,
            exit_code: None,
            log,
        }),
        Ok(sup) if sup.status == 0 && !sup.signaled => Ok(LabPhaseRun {
            status: LabPhaseStatus::Passed,
            exit_code: Some(0),
            log,
        }),
        Ok(sup) => Ok(LabPhaseRun {
            status: LabPhaseStatus::Failed,
            exit_code: if sup.signaled { None } else { Some(sup.status) },
            log,
        }),
        Err(CaduceusError::Cancelled) => Ok(LabPhaseRun {
            status: LabPhaseStatus::Cancelled,
            exit_code: None,
            log,
        }),
        Err(err) => Err(err),
    }
}

/// Engine a lab phase would run under, for callers deciding
/// admission-side preconditions (mirrors the runner's requirement).
pub fn lab_engine(cfg: &Config) -> Option<SandboxEngine> {
    cfg.sandbox.as_ref().map(|sandbox| sandbox.engine)
}
