//! Executor abstraction for worker dispatch.
//!
//! The [`Executor`] trait decouples worker dispatch from the concrete
//! container engine. Dispatch sites call [`executor_for_config`] to
//! obtain an [`Arc<dyn Executor>`], then call [`Executor::run`] with
//! an [`ExecutorSpec`].
//!
//! The module owns one implementation (the trusted-host subprocess
//! executor was deleted in P6-4; OCI is the sole dispatch path):
//!
//! * [`oci::OciExecutor`] — dispatches workers via Docker or Podman
//!   CLI. The `create` argv is produced by the pure
//!   [`sandbox_spec::resolve`] → [`sandbox_renderer::render`] pipeline;
//!   the single crash-safe lifecycle lives in [`oci_lifecycle`].
//!
//! # Target-neutral boundary
//!
//! [`ExecutorSpec`] carries a [`WorkTarget`] — the work item a run
//! addresses — instead of flat issue-shaped fields. Issue runs keep
//! the historical issue payload byte-for-byte (see
//! [`IssueWorkTarget`]); PR review runs carry a [`ReviewTarget`] with
//! no `IssueKey` and no branch name. No variant may be faked into the
//! other.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;

use crate::github::issue::IssueKey;
use crate::infra::config::Config;
use crate::infra::disk::DiskPressureGuard;
use crate::infra::error::CaduceusResult;
use crate::review::ReviewTarget;

use self::oci::OciExecutor;

pub mod engine_probe;
pub mod oci;
pub mod oci_engine;
pub mod oci_env_file;
pub mod oci_image;
pub mod oci_lifecycle;
pub mod oci_platform;
pub mod oci_tail;
pub mod run_artifacts;
pub mod sandbox_renderer;
pub mod sandbox_spec;

pub use sandbox_spec::{
    EngineMode, GitShadowKind, MountLabel, MountSpec, RuntimeFacts, SandboxEngine, SandboxSpec,
};

/// The work item a worker run targets. Issue runs carry the
/// historical issue payload (a lossless rename of the former flat
/// [`ExecutorSpec`] fields); PR review runs carry the frozen review
/// identity. No variant may be faked into the other: constructing a PR
/// run never requires an [`IssueKey`] or a branch name, and vice versa.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkTarget {
    /// Issue-path payload — byte-for-byte the former flat fields.
    Issue(IssueWorkTarget),
    /// PR review run — no synthetic issue key, no branch name.
    PullRequest(ReviewTarget),
}

/// Issue-path payload — byte-for-byte the former flat `ExecutorSpec`
/// issue fields, kept so the issue env contract stays unchanged.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IssueWorkTarget {
    /// The issue key being worked on.
    pub key: IssueKey,
    /// Issue title (UTF-8, NUL-free, may contain newlines).
    pub title: String,
    /// Issue body (UTF-8, NUL-free, may contain newlines).
    pub body: String,
    /// Label names (e.g. `["needs-triage"]`).
    pub labels: Vec<String>,
    /// Daemon-owned expected branch name.
    pub branch_name: String,
}

impl WorkTarget {
    /// Stable display identity for heartbeats, OCI labels, and the
    /// `oci_runs.issue_id` column. Issue: `owner/repo#N` (unchanged).
    /// PR: `owner/repo#pr/N`.
    pub fn display(&self) -> String {
        match self {
            WorkTarget::Issue(issue) => issue.key.display_key(),
            WorkTarget::PullRequest(pr) => {
                format!("{}#pr/{}", pr.repository.full_name(), pr.pull_request)
            }
        }
    }
}

/// Arguments to [`Executor::run`]. Every field the executor needs
/// to dispatch a worker, regardless of mode.
#[derive(Clone, Debug)]
pub struct ExecutorSpec {
    /// Path to the running caduceus binary.
    pub self_exe: PathBuf,
    /// The work item this run addresses — issue or PR review.
    pub target: WorkTarget,
    /// The worktree root path (OCI volume mount target).
    pub worktree: PathBuf,
    /// Unique run identifier for this dispatch.
    pub run_id: String,
    /// JSON-encoded worker context.
    pub context_json: String,
    /// Worker command argv (bridge script + args).
    pub worker_command: Vec<String>,
    /// Cancellation token for daemon shutdown.
    pub cancellation: CancellationToken,
}

/// Outcome the daemon sees when the executor returns. The
/// dispatch loop returns this to the orchestration loop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SupervisorOutcome {
    /// The bridge exit code when it exited normally.
    pub status: i32,
    /// True when the executor killed the bridge by signal.
    pub signaled: bool,
    /// True when the executor hit the configured worker
    /// timeout and killed the worker session.
    pub timed_out: bool,
    /// True when the daemon asked for cancellation (timeout,
    /// SIGINT, or SIGTERM) and the executor confirmed the
    /// worker session is gone.
    pub cancelled: bool,
    /// True when the OCI disk-pressure watchdog won the lifecycle race.
    pub disk_pressure: bool,
}

/// Result of [`Executor::run`] plus the host-side path the worker
/// result JSON was written to
/// (`<state_dir>/oci-runs/<run_id>/output/worker-result.json`).
/// The daemon reads the result exclusively from this path so
/// the tick loop stays engine-agnostic.
#[derive(Clone, Debug)]
pub struct ExecutorOutcome {
    pub outcome: SupervisorOutcome,
    pub result_path: PathBuf,
    /// Acquired OCI image identity (runtime-inspection image
    /// id) threaded from acquisition to the host capture
    /// persist seam (PR-H5a minimal); `None` when no image
    /// was acquired — never the configured pin guessed
    /// host-side.
    pub image_digest: Option<String>,
    /// Repository digest the configured pin verified
    /// against, selected at acquisition (PR-H5a full);
    /// `None` in regimes with no image.
    pub image_repo_digest: Option<String>,
    /// Digest half of the configured image ref
    /// (`sha256:<manifest>`), threaded from acquisition
    /// (PR-H5a full); `None` in regimes with no image.
    pub image_pin_digest: Option<String>,
}

/// Object-safe trait for worker dispatch.
///
/// Dispatch sites hold `Arc<dyn Executor>` and call `run(&spec).await`.
/// The trait is object-safe: no generic parameters, no `impl Future`
/// return — returns `Pin<Box<dyn Future>>` instead.
pub trait Executor: Send + Sync {
    /// Run the worker in its OCI container.
    ///
    /// Returns an [`ExecutorOutcome`] — the [`SupervisorOutcome`]
    /// plus the host-side path the worker result JSON was written
    /// to — on success, or a typed [`CaduceusError`] on failure.
    fn run<'a>(
        &'a self,
        spec: &'a ExecutorSpec,
    ) -> Pin<Box<dyn Future<Output = CaduceusResult<ExecutorOutcome>> + Send + 'a>>;
}

/// Construct the production executor.
///
/// OCI is the sole dispatch path since P6-4 (the host
/// executor and the executor-mode setting were deleted). The
/// factory is the single entry point used by `Services::production`;
/// tests inject their own `Arc<dyn Executor>` via
/// `Services::for_tests`. The shared [`DiskPressureGuard`] is wired
/// into the OCI executor (dispatch refusal + in-flight termination
/// on breach).
pub fn executor_for_config(cfg: &Config, disk: Arc<DiskPressureGuard>) -> Arc<dyn Executor> {
    Arc::new(OciExecutor::new(cfg.clone(), disk))
}
