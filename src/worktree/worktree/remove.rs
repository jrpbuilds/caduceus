//! Worktree teardown: path-safety checks, `git worktree
//! remove --force` + prune, and the branch-retention decision.

use std::path::Path;

use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::worktree::{runner_inner_cfg, GitRunner};

use super::handle::{canonicalize_dir, resolve_main_path_from_worktree, Worktree};
use super::runner::{build_runner, git_rev, runner_run_in_std};

/// Tear down a worktree, refusing to remove anything outside the
/// caller-owned containment base or claimed/heartbeat-live.
///
/// 1. **Path safety.** *containment_base* is the directory the
///    caller owns (the per-repo worker home
///    `cfg.state_dir/worktrees/<owner>/<repo>/`); it never comes
///    from the handle, so a crafted handle cannot widen its own
///    boundary. The base must exist and canonicalise, and the
///    worktree path must canonicalise to a strict child of it —
///    not the base itself. Symlink escapes are detected because
///    `canonicalize` resolves the link target; a vanished leaf is
///    re-joined onto its canonicalised parent so idempotent replays
///    still prove containment. A base or parent that cannot be
///    canonicalised refuses teardown.
/// 2. **Idempotency.** If the worktree path is already gone,
///    return success without further action. This keeps the
///    caller from having to know whether a previous tick
///    finished the teardown.
/// 3. **`git worktree remove --force <path>`.** `--force`
///    tolerates uncommitted local changes (a `WIP_NOTES.md`
///    or `.env.local` the worker may have left behind). On
///    failure, surface a typed `Worktree` error and leave the
///    metadata behind for an operator to inspect.
/// 4. **`git worktree prune`.** Removes any leftover
///    `<main>/.git/worktrees/<run_id>` directory whose
///    on-disk worktree is gone. Required because
///    `worktree remove` may abort before deleting the
///    metadata on certain failure modes.
/// 5. **Branch retention decision.** Inspect the branch:
///    * if it has an upstream (`git rev-parse
///      <branch>@{u}` resolves), retain it — the work is
///      already on the remote;
///    * if its tip is reachable from the base branch
///      (i.e. `git merge-base --is-ancestor <branch>
///      origin/<base>` exits 0), retain it — the work is
///      already merged into base and the operator can find
///      it via the base branch's history;
///    * otherwise, delete the local branch with
///      `git branch -D <branch>` (force-delete so any
///      no-FF state is cleaned up; the daemon owns the
///      branch and a previous fetch --prune ensures no
///      remote tracking ref points at it).
/// 6. **Final filesystem fallback.** If `<worktree-path>`
///    still exists (e.g. `git worktree remove --force` left
///    behind read-only artefacts), refuse with a typed error
///    after the git registration is gone. The daemon never
///    does a raw recursive deletion; an operator must
///    intervene.
pub async fn remove(handle: &Worktree, containment_base: &Path) -> CaduceusResult<()> {
    // (1) Path safety. Containment is proven against the
    //     caller-supplied base, never against a path derived
    //     from the handle. A base that cannot be canonicalised
    //     proves nothing, so teardown is refused outright.
    let worktree_path = &handle.path;
    let canonical_base =
        canonicalize_dir(containment_base).map_err(|err| CaduceusError::Worktree {
            context: "destroy",
            stderr: format!(
                "refusing to remove {}: containment base {} cannot be canonicalised: {err}",
                worktree_path.display(),
                containment_base.display()
            ),
        })?;

    let worktree_dir = worktree_path
        .parent()
        .ok_or_else(|| CaduceusError::Worktree {
            context: "destroy",
            stderr: format!(
                "refusing to remove {}: path has no parent directory",
                worktree_path.display()
            ),
        })?;

    let canonical_path = match canonicalize_dir(worktree_path) {
        Ok(p) => p,
        Err(_) => {
            // Leaf already removed (idempotent replay): canonicalize the
            // parent, which still exists, and rejoin the final component.
            let parent = canonicalize_dir(worktree_dir).map_err(|err| CaduceusError::Worktree {
                context: "destroy",
                stderr: format!(
                    "refusing to remove {}: parent {} cannot be canonicalised: {err}",
                    worktree_path.display(),
                    worktree_dir.display()
                ),
            })?;
            parent.join(
                worktree_path
                    .file_name()
                    .unwrap_or_else(|| std::ffi::OsStr::new("")),
            )
        }
    };

    if !canonical_path.starts_with(&canonical_base) || canonical_path == canonical_base {
        return Err(CaduceusError::Worktree {
            context: "destroy",
            stderr: format!(
                "refusing to remove {}: path escapes the worker-home {} (not a strict child)",
                worktree_path.display(),
                canonical_base.display()
            ),
        });
    }

    // The authoritative main clone is the `main_path` carried by
    // the handle. If it is missing (e.g. a handle rehydrated from
    // an old claim file), fall back to reading the worktree's
    // `.git` file.
    let main_path = if handle.main_path.as_os_str().is_empty() {
        resolve_main_path_from_worktree(worktree_path).ok_or_else(|| CaduceusError::Worktree {
            context: "destroy",
            stderr: format!(
                "refusing to remove {}: no main_path and cannot resolve from .git file",
                worktree_path.display()
            ),
        })?
    } else {
        handle.main_path.clone()
    };

    // (2) Idempotency.
    if !worktree_path.exists() {
        // The worktree is already gone. Run `git worktree
        // prune` anyway so a stale registration is cleared,
        // then return success.
        let prune_args: [&str; 2] = ["worktree", "prune"];
        let shim_cfg = runner_inner_cfg();
        let _ = runner_run_in_std(
            build_runner(),
            &main_path,
            "worktree-prune",
            &prune_args,
            &shim_cfg,
        )
        .await;
        return Ok(());
    }

    // (3) git worktree remove --force <path>.
    let path_str = worktree_path.to_string_lossy().into_owned();
    let remove_args: [&str; 4] = ["worktree", "remove", "--force", &path_str];
    let shim_cfg = runner_inner_cfg();
    let runner = build_runner();
    let remove_output = runner_run_in_std(
        runner.clone(),
        &main_path,
        "worktree-remove",
        &remove_args,
        &shim_cfg,
    )
    .await?;
    if remove_output.cancelled {
        return Err(CaduceusError::Cancelled);
    }
    if remove_output.timed_out || remove_output.status != Some(0) {
        return Err(CaduceusError::Worktree {
            context: "destroy",
            stderr: format!(
                "git worktree remove --force {} failed: {}",
                worktree_path.display(),
                remove_output.stderr
            ),
        });
    }

    // (4) git worktree prune.
    let prune_args: [&str; 2] = ["worktree", "prune"];
    let _ = runner_run_in_std(
        runner.clone(),
        &main_path,
        "worktree-prune",
        &prune_args,
        &shim_cfg,
    )
    .await;

    // (6) Final filesystem fallback. If `git worktree remove`
    //     reported success but the path is still on disk
    //     (e.g. read-only artefacts it couldn't unlink),
    //     surface a typed error rather than recurse.
    if worktree_path.exists() {
        return Err(CaduceusError::Worktree {
            context: "destroy",
            stderr: format!(
                "git worktree remove --force {} reported success but the path is still present; refusing to recurse",
                worktree_path.display()
            ),
        });
    }

    // (5) Branch retention decision. Inspect the branch:
    //    * if it has an upstream (git's @{u} resolves, or the
    //      per-branch remote/merge config is set in the main
    //      clone), retain it — the work is already on the
    //      remote;
    //    * if its tip is reachable from the base branch
    //      (i.e. `git merge-base --is-ancestor <branch>
    //      origin/<base>` exits 0 AND the tip is not equal to
    //      the base tip), retain it — the work is already
    //      merged into base and the operator can find it via
    //      the base branch's history;
    //    * otherwise, delete the local branch with
    //      `git branch -D <branch>` (force-delete so any
    //      no-FF state is cleaned up; the daemon owns the
    //      branch and a previous fetch --prune ensures no
    //      remote tracking ref points at it).
    if should_retain_branch(
        runner.clone(),
        &main_path,
        &handle.branch_name,
        &handle.base_oid,
    )
    .await?
    {
        return Ok(());
    }
    let branch_args: [&str; 3] = ["branch", "-D", &handle.branch_name];
    let branch_output = runner_run_in_std(
        runner.clone(),
        &main_path,
        "branch-delete",
        &branch_args,
        &shim_cfg,
    )
    .await?;
    if branch_output.cancelled {
        return Err(CaduceusError::Cancelled);
    }
    // `git branch -D` exits 1 when the branch doesn't exist;
    // treat that as success because the desired end-state
    // (branch gone) is already true.
    if branch_output.timed_out
        || (branch_output.status != Some(0) && !branch_output.stderr.contains("not found"))
    {
        return Err(CaduceusError::Worktree {
            context: "destroy",
            stderr: format!(
                "git branch -D {} failed: {}",
                handle.branch_name, branch_output.stderr
            ),
        });
    }
    Ok(())
}

/// Return true when the branch should be retained because
/// its work is already preserved elsewhere (pushed to a
/// remote, or merged into the base branch with at least one
/// commit that diverges from the base tip).
async fn should_retain_branch(
    runner: std::sync::Arc<GitRunner>,
    main_path: &Path,
    branch: &str,
    base_oid: &str,
) -> CaduceusResult<bool> {
    let shim_cfg = runner_inner_cfg();

    // (a) Resolve the branch tip.
    let branch_oid = git_rev(&runner, main_path, "rev-parse", &[branch]).await?;
    let branch_oid = branch_oid.trim().to_string();

    // (b) If the branch tip is identical to the recorded
    //     base OID, the worker did not produce any commits;
    //     the branch is a dry-run / pre-commit-failure stub
    //     and must be deleted regardless of upstream state.
    if branch_oid == base_oid {
        return Ok(false);
    }

    // (c) Upstream? `git rev-parse --verify --quiet
    //     <branch>@{u}` exits 0 iff the branch has an
    //     upstream configured. We also probe the per-branch
    //     `branch.<name>.remote` + `branch.<name>.merge`
    //     config so a worktree-local upstream configuration
    //     is still detected from the main clone.
    let upstream_target = format!("{branch}@{{u}}");
    let upstream_check: [&str; 4] = ["rev-parse", "--verify", "--quiet", &upstream_target];
    let upstream_output = runner_run_in_std(
        runner.clone(),
        main_path,
        "rev-parse-upstream",
        &upstream_check,
        &shim_cfg,
    )
    .await?;
    if upstream_output.status == Some(0) {
        return Ok(true);
    }
    let remote_key = format!("branch.{branch}.remote");
    let merge_key = format!("branch.{branch}.merge");
    let remote_check: [&str; 3] = ["config", "--get", &remote_key];
    let merge_check: [&str; 3] = ["config", "--get", &merge_key];
    let remote_output = runner_run_in_std(
        runner.clone(),
        main_path,
        "branch-remote",
        &remote_check,
        &shim_cfg,
    )
    .await?;
    let merge_output = runner_run_in_std(
        runner.clone(),
        main_path,
        "branch-merge",
        &merge_check,
        &shim_cfg,
    )
    .await?;
    if remote_output.status == Some(0)
        && !remote_output.stdout.trim().is_empty()
        && merge_output.status == Some(0)
        && !merge_output.stdout.trim().is_empty()
    {
        return Ok(true);
    }

    // (d) Merged into the base? `git merge-base --is-ancestor
    //     <branch> <base>` exits 0 when the branch tip is
    //     reachable from the base. We try several plausible
    //     base names; the first one that resolves drives the
    //     decision.
    for base in ["origin/main", "origin/master", "main", "master"] {
        let merged_check: [&str; 4] = ["merge-base", "--is-ancestor", branch, base];
        let merged_output = runner_run_in_std(
            runner.clone(),
            main_path,
            "merge-base-ancestor",
            &merged_check,
            &shim_cfg,
        )
        .await?;
        if merged_output.status == Some(0) {
            return Ok(true);
        }
    }
    Ok(false)
}
