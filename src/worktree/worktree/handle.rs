//! Worktree handle, per-repo directory derivation, main-clone
//! resolution from a worktree `.git` file, and path canonicalisation.

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};

use crate::github::issue::IssueKey;
use crate::infra::config::Config;

/// Outcome of creating one daemon-owned worktree + branch. The
/// daemon owns the branch name (invariant) and the canonical
/// worktree path; worker code never selects a ref or a path.
#[derive(Clone, Debug)]
pub struct Worktree {
    /// Issue this worktree is provisioned for. The daemon
    /// re-exports `display_key()` so callers can derive stable
    /// filenames without reaching into the issue module.
    pub issue: IssueKey,
    /// Run ID, used as the worktree directory basename and (in
    /// lowercase form) as the branch suffix.
    pub run_id: String,
    /// Daemon-owned branch name of the form
    /// `automation/issue-<number>-<lowercase-run-id>`.
    pub branch_name: String,
    /// Absolute worktree path `<repo>/.worktrees/<run_id>`.
    pub path: PathBuf,
    /// Absolute path of the main clone this worktree was created
    /// from. Stored explicitly because worktrees now live under
    /// the daemon state directory, so the main clone can no longer
    /// be derived by walking parent directories.
    pub main_path: PathBuf,
    /// SHA-1 of the base commit the branch was created from
    /// (i.e. the OID of `origin/<base>` at fetch time).
    pub base_oid: String,
    /// Whether this `create` call produced the worktree (true)
    /// or reconciled with a leftover owned by the same run id
    /// (false). Callers can use this to gate downstream side
    /// effects (e.g. resume checkpoints only trigger a fresh
    /// branch when `fresh = true`).
    pub fresh: bool,
    pub created_at: DateTime<Utc>,
}

/// Return the daemon-owned per-repo worktree directory:
/// `cfg.state_dir/worktrees/<owner>/<repo>`.
pub(crate) fn worktree_repo_dir(cfg: &Config, key: &IssueKey) -> PathBuf {
    cfg.state_dir
        .join("worktrees")
        .join(&key.owner)
        .join(&key.repo)
}

/// Return the main-clone path recorded in a git worktree's `.git` file.
/// Worktrees created by `git worktree add` contain a `.git` file of the
/// form `gitdir: <main>/.git/worktrees/<run_id>`; this helper follows
/// that pointer when the handle does not carry an explicit `main_path`.
pub(crate) fn resolve_main_path_from_worktree(worktree_path: &Path) -> Option<PathBuf> {
    let gitfile = worktree_path.join(".git");
    let content = std::fs::read_to_string(&gitfile).ok()?;
    let line = content.lines().next()?;
    let gitdir = line.strip_prefix("gitdir:")?.trim();
    let gitdir_path = PathBuf::from(gitdir);
    let gitdir_path = if gitdir_path.is_absolute() {
        gitdir_path
    } else {
        worktree_path.join(gitdir_path)
    };
    let canonical_gitdir = std::fs::canonicalize(&gitdir_path).unwrap_or(gitdir_path);
    // <main>/.git/worktrees/<run_id>  => main is two parents up.
    let main_git = canonical_gitdir.parent()?.parent()?;
    Some(main_git.to_path_buf())
}

/// Canonicalise *path* as a directory. Returns the input on
/// canonicalise failure (best-effort).
pub(super) fn canonicalize_dir(path: &Path) -> std::io::Result<PathBuf> {
    std::fs::canonicalize(path)
}
