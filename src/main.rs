//! `caduceus` binary entry point.
//!
//! The CLI parses the canonical subcommands listed in the CLI contract in
//! `src/cli/mod.rs`: `run`, `status`, `worktree-gc`, `queue reset`, and
//! `migrate-state`. A no-argument invocation prints help and exits 0; the
//! cron pulse wrapper invokes `caduceus run` explicitly, so the cron tick
//! contract (silent on success) is unchanged.
//!
//! `run` is silent on success; all diagnostics go to stderr.

use std::process::ExitCode;

mod cli;

fn main() -> ExitCode {
    // Block SIGINT/SIGTERM before any CLI work when this process is a
    // daemon tick (`caduceus run`), so a signal delivered during
    // startup pends instead of hitting the default disposition and
    // killing the process. `run_blocking` installs the
    // tokio handlers and restores the mask after registration. Bare
    // invocations print help and are exempt; they have no cleanup
    // contract.
    // Other subcommands (`status`, `queue reset`, `doctor`,...) keep
    // their default signal behaviour.
    let is_tick_invocation = std::env::args_os().nth(1).is_some_and(|arg| arg == "run");
    if is_tick_invocation {
        if let Err(err) = caduceus::signals::block_idle_signals() {
            eprintln!("caduceus: {err}");
            return ExitCode::from(1);
        }
    }

    match cli::run() {
        Ok(()) => ExitCode::from(0),
        Err(err) => {
            // Diagnostics to stderr; cron captures nothing on success.
            eprintln!("caduceus: {err}");
            err.exit_code()
        }
    }
}
