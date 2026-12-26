//! Daemon-owned worktree lifecycle: the [`Worktree`] handle,
//! creation ([`create`]), pre-flight inspection, and teardown
//! ([`remove`]), backed by the shared git runner plumbing.
//!
//! Facade: each concern lives in its own submodule; the
//! historical `crate::worktree` paths (via `super::*`) are
//! preserved by the re-exports below.

mod create;
mod handle;
mod preflight;
mod remove;
mod runner;

pub use self::create::create;
pub use self::handle::Worktree;
pub use self::remove::remove;
pub use self::runner::build_runner_for_test;

pub(crate) use self::handle::worktree_repo_dir;
pub(crate) use self::runner::{build_runner, runner_run_in_std};

/// Why a run id fails the `[A-Za-z0-9_-]{1,64}` rule.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RunIdProblem {
    Empty,
    TooLong { len: usize },
    InvalidChars,
}

pub(crate) fn run_id_problem(run_id: &str) -> Option<RunIdProblem> {
    if run_id.is_empty() {
        return Some(RunIdProblem::Empty);
    }
    if run_id.len() > 64 {
        return Some(RunIdProblem::TooLong { len: run_id.len() });
    }
    if !run_id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Some(RunIdProblem::InvalidChars);
    }
    None
}
