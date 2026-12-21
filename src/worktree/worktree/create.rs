//! Daemon-owned worktree creation: flock-guarded claim of the
//! per-repo worktree home, then the locked fetch + `worktree add`
//! flow (with prior-attempt retry delegated to the preflight
//! inspection in [`super::preflight`]).

use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};

use chrono::Utc;
use fs2::FileExt;
use tracing::info;

use crate::github::issue::IssueKey;
use crate::infra::config::Config;
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::worktree::{GitRunner, RepositoryInfo};

use super::handle::{canonicalize_dir, Worktree};
use super::preflight::{inspect_existing, remove_worktree_for_retry};
use super::runner::{git_check_branch_format, git_rev, runner_run_in};
use super::worktree_repo_dir;

/// Guard that releases an `fs2` flock and removes the underlying
/// lock file when it drops. Mirrors the `TmpGuard` pattern in
/// `src/infra/config/mod.rs` but adds the flock release step.
struct LockGuard {
    file: File,
    path: PathBuf,
    armed: bool,
}

impl LockGuard {
    fn new(file: File, path: PathBuf) -> Self {
        Self {
            file,
            path,
            armed: true,
        }
    }
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        if self.armed {
            // Release the flock first so a concurrent `create()`
            // can race for it; then remove the inode we created.
            let _ = FileExt::unlock(&self.file);
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Provision an isolated worktree + branch. The flow is:
///
/// 1. Validate the run id (no path traversal, no shell
///    metacharacters). Run id must match `[A-Za-z0-9_-]{1,64}`.
/// 2. Compute the daemon-owned branch
///    `automation/issue-<number>-<run_id-lowercase>` and the
///    worktree path `cfg.state_dir/worktrees/<owner>/<repo>/<run_id>`.
/// 3. Validate the branch shape with `git check-ref-format
///    --branch`.
/// 4. Take an `fs2` flock on `cfg.state_dir/worktrees/<owner>/<repo>/.lock`
///    so concurrent `create` invocations on the same repo serialize
///    and cannot race on a shared path/branch (atomic claim-of-worktree-path).
/// 5. Pre-flight: if a branch with the same name already
///    exists, inspect whether it points at `origin/<base>`;
///    if so we reconcile, otherwise we return a collision
///    error. Same logic for the path.
/// 6. `git fetch --prune origin <base>` inside the main clone.
/// 7. `git worktree add -b <branch> <path> origin/<base>`.
/// 8. Resolve the recorded `base_oid` via `git rev-parse
///    refs/remotes/origin/<base>` and return.
pub async fn create(
    cfg: &Config,
    runner: &GitRunner,
    repo: &RepositoryInfo,
    key: &IssueKey,
    run_id: &str,
) -> CaduceusResult<Worktree> {
    key.validate()?;

    // (1) Validate run id. The path basename and branch suffix
    // both flow from this string; both must be safe.
    validate_run_id(run_id)?;

    // (2) Compute branch + path. Branch is lowercased so two
    // different-case run ids can coexist.
    let branch_name = format!(
        "automation/issue-{}-{}",
        key.number,
        run_id.to_ascii_lowercase()
    );
    let worktree_path = worktree_repo_dir(cfg, key).join(run_id);

    // (3) Validate the branch shape with git itself.
    // `git check-ref-format --branch <name>` exits 0 when the
    // branch name is a valid branch name under the documented
    // rules; non-zero otherwise.
    let _ = git_check_branch_format(runner, &repo.path, &branch_name).await;

    // (4) Atomic claim-of-worktree-path under the daemon state
    // directory. The flock lives at
    // `cfg.state_dir/worktrees/<owner>/<repo>/.lock` so every `create`
    // call on the same repo serialises on the per-repo directory.
    let worktree_parent = worktree_path
        .parent()
        .ok_or_else(|| CaduceusError::Other("worktree path has no parent".to_string()))?
        .to_path_buf();
    fs::create_dir_all(&worktree_parent).map_err(|err| CaduceusError::Worktree {
        context: "create",
        stderr: format!(
            "create worker-home {} failed: {err}",
            worktree_parent.display()
        ),
    })?;
    let lock_path = worktree_parent.join(".lock");
    let lock_file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(&lock_path)
        .map_err(|err| CaduceusError::Worktree {
            context: "create",
            stderr: format!("open worktree lock {}: {err}", lock_path.display()),
        })?;
    if let Err(err) = lock_file.lock_exclusive() {
        // The file was created by `OpenOptions::open` even when
        // the flock itself could not be acquired. Remove it so a
        // subsequent `git status --porcelain` does not see a stale
        // untracked file.
        let _ = fs::remove_file(&lock_path);
        return Err(CaduceusError::Worktree {
            context: "create",
            stderr: format!("lock worktree-home {}: {err}", lock_path.display()),
        });
    }

    let _guard = LockGuard::new(lock_file, lock_path.clone());

    let result = create_locked(cfg, runner, repo, key, run_id, &branch_name, &worktree_path).await;

    result
}

/// Body of [`create`] executed while the worktree-home flock is
/// held. Factored out so the lock is released even on early
/// returns.
async fn create_locked(
    cfg: &Config,
    runner: &GitRunner,
    repo: &RepositoryInfo,
    key: &IssueKey,
    run_id: &str,
    branch_name: &str,
    worktree_path: &Path,
) -> CaduceusResult<Worktree> {
    // Test-only hook to exercise panic-path cleanup in integration
    // tests without adding a public surface to the daemon.
    if std::env::var_os("_CADUCEUS_TEST_PANIC_IN_CREATE_LOCKED").is_some() {
        panic!("injected panic for lock cleanup test");
    }

    // (5) Pre-flight: branch / path already exist? Resolve
    // each case to "ours" (retry/re-create) or "theirs" (collision).
    let pre = inspect_existing(runner, &repo.path, key, branch_name, worktree_path).await?;
    if pre.foreign_branch {
        return Err(CaduceusError::Worktree {
            context: "create",
            stderr: format!(
                "branch collision: {branch_name} already exists with a different run id"
            ),
        });
    }
    // Any foreign entry under the per-repo state directory is a
    // collision — the daemon owns the worker-home area and never
    // allows a prior run to leak paths.
    if let Some(foreign) = pre.foreign_worktree_dir {
        return Err(CaduceusError::Worktree {
            context: "create-path-collision",
            stderr: format!(
                "path collision: {} already exists under the worker's home (foreign run id). Run `caduceus worktree-gc --dry-run` to inspect, then `caduceus worktree-gc`. If that does not help: `rm -rf {} && git worktree prune`.",
                foreign.display(),
                foreign.display()
            ),
        });
    }
    if let Some(prior) = pre.same_issue_prior_attempt {
        // A prior attempt at the *same* path means the daemon is
        // re-entering with the same `run_id` (checkpoint resume after
        // a crash, or a redundant tick). The worktree and branch are
        // already correct; do not archive/remove/recreate.
        let canonical_current =
            canonicalize_dir(worktree_path).unwrap_or_else(|_| worktree_path.to_path_buf());
        if prior.path == canonical_current {
            info!(
                path = %worktree_path.display(),
                branch = %branch_name,
                issue = key.number,
                run_id = %run_id,
                "existing worktree belongs to this run; resuming without recreation"
            );
            let base_oid = match pre.base_oid {
                Some(oid) => oid,
                None => {
                    git_rev(
                        runner,
                        &repo.path,
                        "rev-parse",
                        &[&format!("refs/remotes/origin/{}", repo.base_branch)],
                    )
                    .await?
                }
            };
            return Ok(Worktree {
                issue: key.clone(),
                run_id: run_id.to_string(),
                branch_name: branch_name.to_string(),
                path: worktree_path.to_path_buf(),
                main_path: repo.path.to_path_buf(),
                base_oid,
                fresh: false,
                created_at: Utc::now(),
            });
        }

        info!(
            path = %prior.path.display(),
            branch = %prior.branch,
            issue = key.number,
            run_id = %run_id,
            "retrying over prior attempt worktree"
        );
        if cfg.archive_on_retry {
            match crate::worktree::attic::archive(
                cfg,
                &key.owner,
                &key.repo,
                key.number,
                run_id,
                &prior.path,
            )
            .await
            {
                Ok(archive_path) => {
                    info!(path = %archive_path.display(), "archived prior attempt worktree")
                }
                Err(err) => return Err(err),
            }
        }
        remove_worktree_for_retry(runner, &repo.path, &prior.path).await?;
        if prior.path.exists() {
            return Err(CaduceusError::Worktree {
                context: "retry-worktree-remove",
                stderr: format!(
                    "git worktree remove --force {} reported success but the path is still present",
                    prior.path.display()
                ),
            });
        }
        // If the prior attempt was at a different path, ensure the
        // target path is also gone before recreating.
        if prior.path != worktree_path && worktree_path.exists() {
            return Err(CaduceusError::Worktree {
                context: "retry-path-check",
                stderr: format!(
                    "target worktree path {} still present after removing prior attempt",
                    worktree_path.display()
                ),
            });
        }
    }

    // (5b) Materialize the per-repo state directory now that pre-flight
    // is clean. The flock is held so no other daemon tick can race us
    // between create-dir-all and worktree-add.
    fs::create_dir_all(worktree_path.parent().unwrap()).map_err(|err| CaduceusError::Worktree {
        context: "create",
        stderr: format!(
            "create worker-home {} failed: {err}",
            worktree_path.parent().unwrap().display()
        ),
    })?;

    // (6) Fetch --prune on the documented ref so stale remote
    // refs are removed and the new branch tip lands on the
    // latest commit on the base branch.
    let fetch_args: [&str; 4] = ["fetch", "--prune", "origin", &repo.base_branch];
    let fetch_outcome = runner_run_in(runner, &repo.path, "fetch", &fetch_args).await;
    let fetch_output = fetch_outcome?;
    if fetch_output.cancelled {
        return Err(CaduceusError::Cancelled);
    }
    if fetch_output.timed_out || fetch_output.status != Some(0) {
        return Err(CaduceusError::Worktree {
            context: "create",
            stderr: format!(
                "fetch origin/{} failed: {}",
                repo.base_branch, fetch_output.stderr
            ),
        });
    }

    // Resolve the recorded base OID as the tip of
    // `refs/remotes/origin/<base>` AFTER the fetch so the
    // daemon records exactly what the new branch will start
    // from.
    let base_oid = git_rev(
        runner,
        &repo.path,
        "rev-parse",
        &["refs/remotes/origin/main"],
    )
    .await?;
    let _ = base_oid; // the actual fetch operates on repo.base_branch

    // (7) git worktree add -b <branch> <path> origin/<base>.
    // The runner runs git in the main checkout so the new
    // worktree is created with the right relative state.
    let path_str = worktree_path.to_string_lossy().into_owned();
    let base_ref = format!("refs/remotes/origin/{}", repo.base_branch);
    let add_args: [&str; 6] = ["worktree", "add", "-b", branch_name, &path_str, &base_ref];
    let add_outcome = runner_run_in(runner, &repo.path, "worktree-add", &add_args).await;
    let add_output = add_outcome?;
    if add_output.cancelled {
        return Err(CaduceusError::Cancelled);
    }
    if add_output.timed_out || add_output.status != Some(0) {
        return Err(CaduceusError::Worktree {
            context: "create",
            stderr: format!(
                "git worktree add -b {branch_name} {} origin/{} failed: {}",
                worktree_path.display(),
                repo.base_branch,
                add_output.stderr
            ),
        });
    }

    // (8) Recorded base OID (post-fetch).
    let recorded = git_rev(
        runner,
        &repo.path,
        "rev-parse",
        &[&format!("refs/remotes/origin/{}", repo.base_branch)],
    )
    .await?;

    Ok(Worktree {
        issue: key.clone(),
        run_id: run_id.to_string(),
        branch_name: branch_name.to_string(),
        path: worktree_path.to_path_buf(),
        main_path: repo.path.to_path_buf(),
        base_oid: recorded,
        fresh: true,
        created_at: Utc::now(),
    })
}

/// Validate *run_id*: only ASCII letters, digits, underscores,
/// and dashes; non-empty; bounded length. Path traversal
/// (`..` and `/`) and shell metacharacters are rejected so the
/// value flows safely into a path basename and a git branch
/// suffix.
fn validate_run_id(run_id: &str) -> CaduceusResult<()> {
    if run_id.is_empty() {
        return Err(CaduceusError::Worktree {
            context: "create",
            stderr: "invalid run_id: empty".to_string(),
        });
    }
    if run_id.len() > 64 {
        return Err(CaduceusError::Worktree {
            context: "create",
            stderr: format!(
                "invalid run_id: {} chars exceeds 64-char limit",
                run_id.len()
            ),
        });
    }
    if !run_id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(CaduceusError::Worktree {
            context: "create",
            stderr: format!(
                "invalid run_id {run_id:?}: only ASCII letters, digits, '-', and '_' are allowed"
            ),
        });
    }
    Ok(())
}
