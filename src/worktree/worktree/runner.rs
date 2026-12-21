//! Shared git-invocation plumbing for the worktree lifecycle:
//! branch-format checks, rev resolution, runner invocation in an
//! explicit cwd, and fresh-runner construction for helper paths.

use std::path::Path;

use crate::infra::config::Config;
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::worktree::{runner_inner_cfg, GitOutput, GitRunner};

/// Run `git check-ref-format --branch <name>` inside
/// *main_path*. Returns Ok(()) when the branch name is
/// acceptable to git; otherwise a typed Worktree error.
pub(super) async fn git_check_branch_format(
    runner: &GitRunner,
    main_path: &Path,
    name: &str,
) -> CaduceusResult<()> {
    let output = runner_run_in(
        runner,
        main_path,
        "check-ref-format",
        &["check-ref-format", "--branch", name],
    )
    .await?;
    if output.cancelled {
        return Err(CaduceusError::Cancelled);
    }
    if output.timed_out {
        return Err(CaduceusError::Worktree {
            context: "create",
            stderr: format!("check-ref-format {name:?} timed out"),
        });
    }
    if output.status != Some(0) {
        return Err(CaduceusError::Worktree {
            context: "create",
            stderr: format!("invalid branch name {name:?}: {}", output.stderr),
        });
    }
    Ok(())
}

/// Run `git <op> <args...>` inside *main_path* and return the
/// trimmed stdout as an SHA-1 / OID string. Used by [`super::create::create`]
/// to look up `refs/heads/<branch>` and `origin/<base>` after
/// the fetch. Returns a typed Worktree error if the lookup
/// fails.
pub(super) async fn git_rev(
    runner: &GitRunner,
    main_path: &Path,
    op: &'static str,
    args: &[&str],
) -> CaduceusResult<String> {
    let mut all = Vec::with_capacity(args.len() + 1);
    all.push(op);
    all.extend_from_slice(args);
    let output = runner_run_in(runner, main_path, op, &all).await?;
    if output.cancelled {
        return Err(CaduceusError::Cancelled);
    }
    if output.timed_out {
        return Err(CaduceusError::Worktree {
            context: "create",
            stderr: format!("{op} timed out"),
        });
    }
    if output.status != Some(0) {
        return Err(CaduceusError::Worktree {
            context: "create",
            stderr: format!("{} {} failed: {}", op, args.join(" "), output.stderr),
        });
    }
    Ok(output.stdout.trim().to_string())
}

/// Convenience: invoke the runner with explicit cwd, returning
/// the [`GitOutput`] verbatim. *operation* is used only for the
/// runner's structured logger; *args* is the full `git <subcmd>
/// ...` argument vector.
pub(super) async fn runner_run_in(
    runner: &GitRunner,
    cwd: &Path,
    operation: &'static str,
    args: &[&str],
) -> CaduceusResult<GitOutput> {
    let owned: Vec<std::ffi::OsString> =
        args.iter().map(|s| std::ffi::OsString::from(*s)).collect();
    let borrowed: Vec<&std::ffi::OsStr> = owned.iter().map(|s| s.as_os_str()).collect();
    let shim_cfg = runner_inner_cfg();
    runner
        .run_in(&shim_cfg, operation, &borrowed, Some(cwd))
        .await
}

/// Build a fresh runner for the helper paths. Each call gets
/// its own runner so the cancel / timeout state is isolated
/// from the caller's runner. The runner inherits the
/// documented allowlist from [`runner_inner_cfg`].
#[doc(hidden)]
pub fn build_runner_for_test() -> std::sync::Arc<GitRunner> {
    build_runner()
}

pub(crate) fn build_runner() -> std::sync::Arc<GitRunner> {
    std::sync::Arc::new(GitRunner::new(&runner_inner_cfg()))
}

/// Like [`runner_run_in`] but takes a `&Config` parameter
/// explicitly. The two are kept separate so the removal
/// path can build its own shim config without going through
/// the runner's internal `minimal_workdir_for_runner_tests`
/// trait.
pub(crate) async fn runner_run_in_std(
    runner: std::sync::Arc<GitRunner>,
    cwd: &Path,
    operation: &'static str,
    args: &[&str],
    shim_cfg: &Config,
) -> CaduceusResult<GitOutput> {
    let owned: Vec<std::ffi::OsString> =
        args.iter().map(|s| std::ffi::OsString::from(*s)).collect();
    let borrowed: Vec<&std::ffi::OsStr> = owned.iter().map(|s| s.as_os_str()).collect();
    runner
        .run_in(shim_cfg, operation, &borrowed, Some(cwd))
        .await
}
