//! Pre-flight inspection for [`super::create::create`]: classify
//! an existing branch / worktree path as ours (reconcile or retry)
//! or foreign (collision) before any fetch or creation runs.

use std::path::{Path, PathBuf};

use crate::github::issue::IssueKey;
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::worktree::GitRunner;

use super::handle::canonicalize_dir;
use super::runner::{git_rev, runner_run_in};

/// A worktree path + branch that belongs to a previous attempt of
/// the same issue. Carrying the branch name lets the retry path
/// delete the old branch registration without re-parsing `git worktree
/// list`.
pub(super) struct PriorAttempt {
    pub(super) path: PathBuf,
    pub(super) branch: String,
}

/// Pre-flight result of [`super::create::create`]: whether the branch / path
/// already exist and how they relate to the current run id.
pub(super) struct PreFlight {
    /// True when a branch with the would-be name already exists.
    branch_exists: bool,
    /// True when a branch with the would-be name already
    /// exists AND points somewhere foreign.
    pub(super) foreign_branch: bool,
    /// A prior attempt of the same issue, either at the target path
    /// or as another directory under the per-repo worktree state dir.
    /// On retry the daemon archives, removes, and re-creates the
    /// worktree.
    pub(super) same_issue_prior_attempt: Option<PriorAttempt>,
    /// Path of a foreign entry under the per-repo state directory
    /// (any path other than `worktree_path` that is not a prior
    /// attempt of the same issue). The daemon treats any such entry
    /// as a collision because the worker-home area belongs to the
    /// daemon.
    pub(super) foreign_worktree_dir: Option<PathBuf>,
    /// Base OID recorded on the existing branch, when present.
    pub(super) base_oid: Option<String>,
}

/// Inspect what is already on disk for *branch_name* /
/// *worktree_path*. The function is used by [`super::create::create`] to
/// distinguish three cases:
///
/// * nothing exists — proceed with the standard fetch +
///   `worktree add` flow;
/// * the path/branch exists and is ours (same run id) —
///   reconcile and return the existing handle;
/// * the path/branch is something else — surface a typed
///   collision error.
pub(super) async fn inspect_existing(
    runner: &GitRunner,
    main_path: &Path,
    key: &IssueKey,
    branch_name: &str,
    worktree_path: &Path,
) -> CaduceusResult<PreFlight> {
    let mut pre = PreFlight {
        branch_exists: false,
        foreign_branch: false,
        same_issue_prior_attempt: None,
        foreign_worktree_dir: None,
        base_oid: None,
    };

    // Does the branch already exist locally?
    let branch_oid = git_rev(
        runner,
        main_path,
        "rev-parse",
        &[&format!("refs/heads/{branch_name}")],
    )
    .await;
    match branch_oid {
        Ok(oid) => {
            pre.branch_exists = true;
            pre.base_oid = Some(oid);
        }
        Err(_) => {
            pre.foreign_branch = false;
        }
    }

    let worktrees = git_worktree_list(runner, main_path).await?;
    let expected_prefix = format!("automation/issue-{}-", key.number);

    // Does the worktree path already exist? If it is a linked
    // worktree and its branch belongs to the same issue, treat it as
    // a prior attempt to be archived/removed/recreated. Otherwise it
    // is a genuine collision.
    if worktree_path.exists() {
        let probe = canonicalize_dir(worktree_path).unwrap_or_else(|_| worktree_path.to_path_buf());
        if let Some(branch) = worktrees.get(&probe).cloned() {
            if branch.starts_with(&expected_prefix) {
                pre.same_issue_prior_attempt = Some(PriorAttempt {
                    path: probe.clone(),
                    branch,
                });
            } else {
                pre.foreign_worktree_dir = Some(probe.clone());
            }
        } else {
            // A stray non-worktree directory at the target path.
            // This is a collision because the daemon never creates
            // directories through non-git means.
            pre.foreign_worktree_dir = Some(probe);
        }
    }

    // Sibling directories under the per-repo state dir. A directory
    // belonging to the same issue is a prior attempt to clean up;
    // anything else is a foreign collision.
    let worktree_dir = worktree_path
        .parent()
        .ok_or_else(|| CaduceusError::Worktree {
            context: "create",
            stderr: "worktree path has no parent".to_string(),
        })?;
    if worktree_dir.is_dir() {
        let entries = std::fs::read_dir(worktree_dir).map_err(|err| CaduceusError::Worktree {
            context: "create",
            stderr: format!("read_dir {} failed: {err}", worktree_dir.display()),
        })?;
        for entry in entries.flatten() {
            let p = entry.path();
            // Skip the lock file we manage ourselves and the
            // current run's path.
            if entry.file_name() == ".lock" {
                continue;
            }
            if p == worktree_path {
                continue;
            }
            let probe = canonicalize_dir(&p).unwrap_or_else(|_| p.clone());
            if let Some(branch) = worktrees.get(&probe).cloned() {
                if branch.starts_with(&expected_prefix) {
                    if pre.same_issue_prior_attempt.is_none() {
                        pre.same_issue_prior_attempt = Some(PriorAttempt {
                            path: probe.clone(),
                            branch,
                        });
                    }
                    continue;
                }
            }
            pre.foreign_worktree_dir = Some(probe);
            break;
        }
    }

    Ok(pre)
}

/// Parse `git worktree list --porcelain` into a map of
/// worktree path → short branch name (with `refs/heads/` stripped).
/// Paths that have no `branch` line are omitted.
async fn git_worktree_list(
    runner: &GitRunner,
    main_path: &Path,
) -> CaduceusResult<std::collections::HashMap<PathBuf, String>> {
    let output = runner_run_in(
        runner,
        main_path,
        "worktree-list",
        &["worktree", "list", "--porcelain"],
    )
    .await?;
    if output.status != Some(0) {
        return Ok(std::collections::HashMap::new());
    }
    let mut map = std::collections::HashMap::new();
    let mut current_path: Option<String> = None;
    let mut current_branch: Option<String> = None;
    for line in output.stdout.lines() {
        if let Some(rest) = line.strip_prefix("worktree ") {
            current_path = Some(rest.trim().to_string());
            current_branch = None;
        } else if let Some(rest) = line.strip_prefix("branch ") {
            current_branch = Some(rest.trim().trim_start_matches("refs/heads/").to_string());
        } else if line.is_empty() {
            if let (Some(p), Some(b)) = (current_path.take(), current_branch.take()) {
                // Parse-side normalization mirrors the GC family for macOS /var/folders.
                let canonical =
                    canonicalize_dir(&PathBuf::from(&p)).unwrap_or_else(|_| PathBuf::from(&p));
                map.insert(canonical, b);
            }
        }
    }
    if let (Some(p), Some(b)) = (current_path.take(), current_branch.take()) {
        // Parse-side normalization mirrors the GC family for macOS /var/folders.
        let canonical = canonicalize_dir(&PathBuf::from(&p)).unwrap_or_else(|_| PathBuf::from(&p));
        map.insert(canonical, b);
    }
    Ok(map)
}

/// Remove a prior-attempt worktree so a retry can recreate from a
/// clean slate. Uses `git worktree remove --force` and `git worktree
/// prune`. The branch ref is intentionally preserved in the shared
/// object store (AC).
pub(super) async fn remove_worktree_for_retry(
    runner: &GitRunner,
    main_path: &Path,
    path: &Path,
) -> CaduceusResult<()> {
    let path_str = path.to_string_lossy().into_owned();
    let remove_args: [&str; 4] = ["worktree", "remove", "--force", &path_str];
    let remove_output =
        runner_run_in(runner, main_path, "retry-worktree-remove", &remove_args).await?;
    if remove_output.cancelled {
        return Err(CaduceusError::Cancelled);
    }
    if remove_output.timed_out || remove_output.status != Some(0) {
        return Err(CaduceusError::Worktree {
            context: "retry-worktree-remove",
            stderr: format!(
                "git worktree remove --force {} failed: {}",
                path.display(),
                remove_output.stderr
            ),
        });
    }

    let prune_args: [&str; 2] = ["worktree", "prune"];
    let _ = runner_run_in(runner, main_path, "retry-worktree-prune", &prune_args).await;

    Ok(())
}
