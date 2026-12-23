//! Command-line entry point used by `src/main.rs`.
//!
//! The exact public surface (subcommands, flags, and bare-invocation help)
//! is documented in the CLI contract. This file holds the entry-point
//! dispatch (`run`); the clap parser types live in `parser` and each
//! subcommand handler in its own submodule (`queue`, `doctor`, `gc`,
//! `migrate`, `review`). `caduceus run` ultimately delegates to
//! `caduceus::tick::run_blocking`.

use std::sync::atomic::{AtomicBool, Ordering};

use clap::{CommandFactory, Parser};

use caduceus::config::{Config, SetupAction, GH_RUNG_DEPRECATION_WARNING};
use caduceus::error::{CaduceusError, CaduceusResult};

mod doctor;
mod gc;
mod logs;
mod migrate;
mod parser;
mod queue;
mod review;

pub use parser::{Cli, Command, QueueAction, ThinkingArg};
pub(crate) use queue::resolve_queue_config;

static GIT_AUTHOR_WARNED: AtomicBool = AtomicBool::new(false);

/// Drive the CLI from `main`.
///
/// A bare `caduceus` invocation (no subcommand) prints the clap help to
/// stdout and exits 0 — the same convention as the wrapper's
/// bare-invocation path. No config is resolved, no logging is
/// initialised, and no state is written, so a bare invocation can never
/// run a tick. `--version` / `--help` are dispatched by clap itself and
/// never reach the `None` arm.
pub fn run() -> CaduceusResult<()> {
    let cli = Cli::parse();
    if cli.generate_man {
        // Packaging helper: render the man page from the same clap
        // definition that serves `--help`, so the shipped
        // `caduceus.1` cannot drift from the binary. Hidden flag;
        // no config is resolved on this path.
        let man = clap_mangen::Man::new(Cli::command());
        man.render(&mut std::io::stdout())?;
        return Ok(());
    }
    match cli.command {
        // Bare `caduceus`: print help to stdout and exit 0. `main`
        // maps the returned `Ok(())` to exit code 0, so this stays
        // on the single exit path.
        None => {
            let mut help = Cli::command();
            help.print_help()?;
            Ok(())
        }
        // Bare `caduceus queue` defaults to list (same table as
        // `queue show` with no issue) so the queue and review
        // commands stay symmetric.
        Some(Command::Queue { action: None }) => queue::run_queue_show(None, false),
        Some(Command::Queue {
            action:
                Some(QueueAction::Reset {
                    issue,
                    dry_run,
                    json,
                    force_finalization_reset,
                }),
        }) => queue::run_queue_reset(&issue, dry_run, json, force_finalization_reset),
        Some(Command::Queue {
            action:
                Some(QueueAction::Reprocess {
                    issue,
                    dry_run,
                    json,
                }),
        }) => queue::run_queue_reprocess(&issue, dry_run, json),
        Some(Command::Queue {
            action: Some(QueueAction::Show { issue, json }),
        }) => queue::run_queue_show(issue.as_deref(), json),
        Some(Command::Queue {
            action:
                Some(QueueAction::Remove {
                    issue,
                    dry_run,
                    json,
                    force,
                }),
        }) => queue::run_queue_remove(&issue, dry_run, force, json),
        Some(Command::Review { action }) => review::run(action),
        Some(Command::WorktreeGc {
            older_than_days,
            dry_run,
        }) => gc::run_worktree_gc(older_than_days, dry_run),
        Some(Command::WorkerRun) => {
            // Container-side engine entry (OCI slice 2/5):
            // deliberately no Config load — the stanza env
            // vars and envelopes ARE the configuration, and
            // a config/env-file read here would pull daemon
            // state into the container. Multi-threaded
            // runtime mirrors the tick so engine subprocess
            // helpers keep their executor assumptions.
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|err| {
                    caduceus::infra::error::CaduceusError::Other(format!(
                        "worker-run: build tokio runtime: {err}"
                    ))
                })?;
            runtime.block_on(caduceus::review::engine::worker_run::run_worker_run())
        }
        Some(Command::Run { loop_mode }) => {
            // Resolve the config through the same env-aware
            // chain the other subcommands use. Cron never sets
            // `CADUCEUS_CONFIG`, so a missing env var still
            // falls through to `Config::load()` and surfaces
            // a configuration error.
            let cfg = Config::load_for_cli()?;
            // Initialise the structured log stream before any tick work
            // so every subsequent event — including the git-identity
            // warning below, which is currently dropped because no
            // subscriber is installed on this path — lands in
            // `<state_dir>/processor.log`. Mirrors the documented order
            // of the cron entry point `tick::run`.
            let _log_guard = caduceus::logging::init_with_rotation(
                &cfg.log_path,
                cfg.log_max_bytes,
                cfg.log_keep_files,
            )?;
            // S3.2a: the load-time gh-rung warning fired
            // before the subscriber existed (config loads
            // above), so re-emit it now from the flag load
            // recorded on the Config.
            if cfg.github_token_from_gh_rung {
                tracing::warn!("{GH_RUNG_DEPRECATION_WARNING}");
            }
            let (host_name, host_email) = caduceus::finalize::commit::host_git_identity();
            let name_from_tier3 = cfg.git_author_name.is_none() && host_name.is_none();
            let email_from_tier3 = cfg.git_author_email.is_none() && host_email.is_none();
            if (name_from_tier3 || email_from_tier3)
                && !GIT_AUTHOR_WARNED.swap(true, Ordering::SeqCst)
            {
                tracing::warn!("git_author: no config or host identity resolved — falling back to \"Caduceus Daemon <caduceus@daemon.local>\". Configure git_author_name + git_author_email in the caduceus: config block to silence this warning.");
            }
            let outcome = caduceus::tick::run_blocking(cfg, loop_mode)?;
            // `std::process::exit` runs no destructors; drop the guard
            // so the non-blocking writer flushes pending events before
            // the process terminates.
            drop(_log_guard);
            // Map the outcome to the documented exit code so
            // the cron model (Processed / Idle / Cancelled →
            // 0; Failed → 1) holds without changing the CLI.
            let exit_code = caduceus::tick::exit_code_for_tests(&outcome);
            std::process::exit(exit_code as i32);
        }
        Some(Command::Status { json }) => {
            // Load the same config the canonical tick
            // would use, then render the report.
            let config = Config::load_for_cli()?;
            let (output, diagnostic) = caduceus::status::report(
                &config.state_dir,
                &config.state_backend,
                config.worker_command.get(1).map(String::as_str),
                json,
            )?;
            if json {
                println!("{output}");
            } else {
                print!("{output}");
            }
            // Map the diagnostic to the documented exit code
            // per RUN-005:
            //   - No diagnostic → exit 0 (valid rendered state)
            //   - NoState → exit 2 (missing state)
            //   - CorruptState or CorruptQueue → exit 1
            match diagnostic {
                Some(caduceus::status::StatusDiagnostic::NoState) => {
                    std::process::exit(2);
                }
                Some(
                    caduceus::status::StatusDiagnostic::CorruptState { .. }
                    | caduceus::status::StatusDiagnostic::CorruptQueue { .. },
                ) => {
                    std::process::exit(1);
                }
                None => {}
            }
            Ok(())
        }
        Some(Command::Doctor {
            json,
            config_check,
            config,
            llm_probe,
            record_thinking,
            skip_canary,
            canary_image,
            canary_command,
        }) => {
            if llm_probe {
                doctor::run_llm_probe(json, record_thinking)
            } else if config_check {
                doctor::run_config_check(json, config)
            } else {
                doctor::run_doctor(json, skip_canary, canary_image, canary_command)
            }
        }
        Some(Command::MigrateState {
            from,
            dry_run,
            to_sqlite,
            rebuild_incremental_vacuum,
            full_vacuum,
        }) => {
            if rebuild_incremental_vacuum {
                migrate::run_migrate_state_rebuild_vacuum(dry_run)
            } else if full_vacuum {
                migrate::run_migrate_state_full_vacuum(dry_run)
            } else if to_sqlite {
                migrate::run_migrate_state_to_sqlite(dry_run)
            } else if let Some(from_path) = from {
                migrate::run_migrate_state(&from_path, dry_run)
            } else {
                Err(CaduceusError::Config(
                    "either --from <path> or --to-sqlite is required".to_string(),
                ))
            }
        }
        Some(Command::Setup { dry_run }) => {
            let config_dir = {
                let expanded = shellexpand::full("~/.config/caduceus").map_err(|e| {
                    CaduceusError::Config(format!("cannot expand config path: {e}"))
                })?;
                std::path::PathBuf::from(expanded.as_ref())
            };
            let report = caduceus::config::setup_config(&config_dir, dry_run)?;
            match report.action {
                SetupAction::Created => {
                    println!("caduceus setup: created {}", report.path.display());
                }
                SetupAction::Skipped => {} // dry-run already printed, or file exists
            }
            Ok(())
        }
        Some(Command::Logs { lines, follow }) => logs::run_logs(lines, follow),
    }
}
