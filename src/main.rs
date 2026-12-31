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
    let raw_args: Vec<String> = std::env::args_os()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let color_choice = caduceus::ui::caps::color_choice_from_args(&raw_args);
    let stderr_caps = caduceus::ui::TermCaps::detect(color_choice).stderr;

    // Block SIGINT/SIGTERM before any CLI work when this process is a
    // daemon tick (`caduceus run`), so a signal delivered during
    // startup pends instead of hitting the default disposition and
    // killing the process. `run_blocking` installs the tokio handlers
    // and restores the mask after registration.
    if caduceus::ui::caps::is_tick_invocation_args(&raw_args) {
        if let Err(err) = caduceus::signals::block_idle_signals() {
            let wrapped = caduceus::CaduceusError::Io(err);
            eprintln!(
                "{}",
                caduceus::ui::error::render_error(&wrapped, stderr_caps)
            );
            return ExitCode::from(1);
        }
    }

    match cli::run() {
        Ok(()) => ExitCode::from(0),
        Err(err) => {
            eprintln!("{}", caduceus::ui::error::render_error(&err, stderr_caps));
            err.exit_code()
        }
    }
}
