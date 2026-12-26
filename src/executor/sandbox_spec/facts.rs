use std::path::PathBuf;

use super::types::{EngineMode, GitShadowKind};

// ---------------------------------------------------------------------------
// RuntimeFacts — inputs to the resolution step
// ---------------------------------------------------------------------------

/// Runtime facts that the daemon knows before resolution: what to run,
/// where files live, and what the daemon identity is.
///
/// `engine` is deliberately **not** a field here — it lives only in
/// [`crate::infra::config::SandboxConfig`] and is passed directly to the renderer, keeping
/// a single source of truth.
#[derive(Clone, Debug)]
pub struct RuntimeFacts {
    /// Unique run identifier.
    pub run_id: String,
    /// [`crate::executor::WorkTarget::display()`] — `owner/repo#N` for
    /// issue runs, `owner/repo#pr/N` for PR review runs. Carried as a
    /// display string so the OCI path is target-neutral:
    /// the `caduceus.issue_id` label, `CADUCEUS_ISSUE_ID` (issue arm),
    /// and the `oci_runs.issue_id` column all consume this value.
    pub target: String,
    /// Harness argv override for live tests driving probe commands
    /// through resolve/render; production probes always leave this
    /// empty so the image entrypoint runs.
    pub worker_command: Vec<String>,
    /// Host path to the worktree root.
    pub worktree: PathBuf,
    /// Host path to the output directory. Daemon-owned:
    /// `<state_dir>/oci-runs/<run_id>/output` (derived by the
    /// pre-flight probe, never a worktree sibling).
    pub output_dir: PathBuf,
    /// Stable installation UUID loaded from the metadata store.
    pub daemon_id: String,
    /// The declared worktree root (`Config.workdir_base`). The
    /// host-path allow-list in `resolve` requires the worktree to
    /// live under this root.
    pub workdir_base: PathBuf,
    /// Daemon state directory. Allow-list root for the daemon-owned
    /// surfaces (`output_dir`, `git_shadow_host`).
    pub state_dir: PathBuf,
    /// Worktree owner UID (pre-flight probe fact).
    pub worktree_uid: u32,
    /// Worktree owner GID (pre-flight probe fact).
    pub worktree_gid: u32,
    /// Engine mode (rootful/rootless), probed before resolution.
    pub engine_mode: EngineMode,
    /// Host `.git` type for the worktree (pre-flight probe fact).
    pub git_shadow_kind: GitShadowKind,
    /// Daemon-owned host path of the `.git` shadow artifact
    /// (`<state_dir>/oci-runs/<run_id>/git-shadow`), created by the
    /// pre-flight probe when `git_shadow_kind != Absent`.
    pub git_shadow_host: PathBuf,
    /// Canonical review-worktree root
    /// (`<repo_storage_root>/worktrees/review`, see
    /// `repo::review_worktree::review_worktrees_root`) for PR-review
    /// runs; `None` for issue runs. The host-path allow-list is
    /// target-aware: PR worktrees are admitted ONLY under this root
    /// (issue worktrees keep the `workdir_base` rule).
    pub review_worktree_root: Option<PathBuf>,
    /// Binary-worker mode (#712): the container runs the
    /// `caduceus worker-run` image entrypoint over a read-only
    /// bare-mirror mount instead of the harness worker over a
    /// read-write worktree. Probed from the stanza signal
    /// ([`crate::executor::oci_tail::binary_worker_mode`]) plus a
    /// PR-review target.
    pub binary_worker: bool,
    /// Bare-mirror root (`<repo_storage_root>/mirrors`) for
    /// binary-worker PR runs; `None` otherwise. The binary-mode
    /// allow-list admits the mount host path ONLY under this
    /// root — read-only-ness does not excuse an unadmitted
    /// source.
    pub mirror_root: Option<PathBuf>,
    /// Fork-quarantine root (`<state_dir>/fork-quarantine`) for
    /// binary-worker PR runs; `None` otherwise. Fork PRs mount
    /// the quarantine clone as the bare mirror, outside the
    /// mirror layout, so the binary-mode allow-list ALSO admits
    /// the mount host path under this root (gen-1 finding: the
    /// quarantine path never matched the mirror root alone).
    pub quarantine_root: Option<PathBuf>,
}
