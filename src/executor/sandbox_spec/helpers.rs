use std::path::{Path, PathBuf};

use super::facts::RuntimeFacts;
use crate::executor::ExecutorSpec;
use crate::infra::error::{CaduceusError, CaduceusResult};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Lexically normalize an absolute path: resolve `.` and `..`
/// components without touching the filesystem. Returns `None` for
/// relative paths or paths that attempt to escape above the root.
pub(super) fn lexical_normalize(path: &Path) -> Option<PathBuf> {
    use std::path::Component;
    if !path.is_absolute() {
        return None;
    }
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::RootDir | Component::Prefix(_) => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    // Tried to escape above the root.
                    return None;
                }
            }
            Component::Normal(_) => out.push(comp.as_os_str()),
        }
    }
    Some(out)
}

/// Reject two daemon-declared host paths that are equal or nested
/// (either direction). `left`/`right` are human-readable labels used
/// in the conflict detail.
pub(super) fn check_disjoint(
    left: &Path,
    right: &Path,
    left_label: &str,
    right_label: &str,
) -> CaduceusResult<()> {
    if left == right || left.starts_with(right) || right.starts_with(left) {
        return Err(CaduceusError::OciMountConflict {
            detail: format!(
                "{left_label} {} and {right_label} {} must be disjoint host \
                 paths (the old double-RW mount bug: each mount needs a \
                 distinct host path)",
                left.display(),
                right.display(),
            ),
        });
    }
    Ok(())
}

/// Steps 1--3 of `resolve_with_env`: lexically normalize every
/// declared host path, enforce cross-root containment, and apply
/// the target-aware host-path allow-list. Returns the normalized
/// `(worktree, output_dir, git_shadow_host)` paths; the
/// `workdir_base`/`state_dir` normalizations are used only for
/// admission and are not returned.
pub(super) fn admit_host_paths(
    runtime: &RuntimeFacts,
    spec: &ExecutorSpec,
) -> CaduceusResult<(PathBuf, PathBuf, PathBuf)> {
    // 1. Lexically normalize every declared path so containment can
    //    be checked without filesystem access (resolve is pure).
    let undeclared = |p: &Path| CaduceusError::OciUndeclaredMount {
        path: p.display().to_string(),
    };
    let workdir_base_norm = lexical_normalize(&runtime.workdir_base).ok_or_else(|| {
        CaduceusError::OciUndeclaredMount {
            path: runtime.workdir_base.display().to_string(),
        }
    })?;
    let state_dir_norm =
        lexical_normalize(&runtime.state_dir).ok_or_else(|| undeclared(&runtime.state_dir))?;
    let worktree_norm =
        lexical_normalize(&runtime.worktree).ok_or_else(|| undeclared(&runtime.worktree))?;
    let output_norm =
        lexical_normalize(&runtime.output_dir).ok_or_else(|| undeclared(&runtime.output_dir))?;
    let shadow_norm = lexical_normalize(&runtime.git_shadow_host)
        .ok_or_else(|| undeclared(&runtime.git_shadow_host))?;

    // 2. Cross-root containment policy. Checked before the per-root
    //    allow-list so the double-RW conflict stays the reported
    //    failure when paths overlap.
    //
    //    2a. The daemon state directory must not live inside the
    //        worktree root — a misconfigured `state_dir` under
    //        `workdir_base` would put the daemon-owned `/output` and
    //        `.git` shadow surfaces inside the tree the worker can
    //        traverse via other runs' worktrees.
    if state_dir_norm.starts_with(&workdir_base_norm) {
        return Err(CaduceusError::OciMountConflict {
            detail: format!(
                "state_dir {} must not be inside workdir_base {} (the \
             daemon-owned /output and .git shadow surfaces would live \
             inside the worker-visible tree)",
                state_dir_norm.display(),
                workdir_base_norm.display(),
            ),
        });
    }

    //    2b. The three daemon-declared host paths must be pairwise
    //        disjoint — the old double-RW mount bug (same host path
    //        at two container paths) is rejected in every pairing.
    check_disjoint(&worktree_norm, &output_norm, "worktree", "output_dir")?;
    check_disjoint(&worktree_norm, &shadow_norm, "worktree", "git_shadow_host")?;
    check_disjoint(&output_norm, &shadow_norm, "output_dir", "git_shadow_host")?;

    // 3. Host-path allow-list — target-aware:
    //    - Issue runs: the worktree lives under `workdir_base`
    //      (unchanged, byte-identical behaviour).
    //    - PR review runs: the worktree lives under the
    //      review-worktree root ONLY (`<repo_storage_root>/worktrees/
    //      review/...`, created by `create_review` there and nowhere
    //      else). PR runs may NOT use the issue root.
    //    The daemon-owned output dir and `.git` shadow always live
    //    under the daemon state directory.
    let worktree_admitted = if runtime.binary_worker {
        // Binary-worker PR runs mount the bare mirror read-only:
        // the host path is admitted ONLY under the mirror root
        // or the fork-quarantine root (fork PRs mount the
        // quarantine clone), and the mode is meaningless for
        // issue targets.
        matches!(spec.target, crate::executor::WorkTarget::PullRequest(_))
            && [
                runtime.mirror_root.as_ref(),
                runtime.quarantine_root.as_ref(),
            ]
            .into_iter()
            .flatten()
            .any(|root| {
                lexical_normalize(root)
                    .is_some_and(|root_norm| worktree_norm.starts_with(&root_norm))
            })
    } else {
        match (&spec.target, &runtime.review_worktree_root) {
            (crate::executor::WorkTarget::Issue(_), _) => {
                worktree_norm.starts_with(&workdir_base_norm)
            }
            (crate::executor::WorkTarget::PullRequest(_), Some(root)) => {
                match lexical_normalize(root) {
                    Some(root_norm) => worktree_norm.starts_with(&root_norm),
                    None => false,
                }
            }
            (crate::executor::WorkTarget::PullRequest(_), None) => false,
        }
    };
    if !worktree_admitted {
        return Err(undeclared(&runtime.worktree));
    }
    if !output_norm.starts_with(&state_dir_norm) {
        return Err(undeclared(&runtime.output_dir));
    }
    if !shadow_norm.starts_with(&state_dir_norm) {
        return Err(undeclared(&runtime.git_shadow_host));
    }
    Ok((worktree_norm, output_norm, shadow_norm))
}
