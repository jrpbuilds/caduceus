//! Command-line entry point used by `src/main.rs`.
//!
//! The exact public surface (subcommands, flags, and bare-invocation help)
//! is documented in the CLI contract. This file holds the entry-point
//! dispatch (`run`); the clap parser types live in `parser` and each
//! subcommand handler in its own submodule (`doctor`, `gc`, `migrate`, `review`). `caduceus run` ultimately delegates to
//! `caduceus::tick::run_blocking`.

use clap::{CommandFactory, FromArgMatches};

use caduceus::config::{Config, SetupAction, GH_RUNG_DEPRECATION_WARNING};
use caduceus::error::{CaduceusError, CaduceusResult};
use caduceus::ui::{layout, sanitize, LayoutMode, TermCaps, Theme};

mod doctor;
mod gc;
mod logs;
mod migrate;
mod parser;
mod review;

pub use parser::{Cli, Command, ThinkingArg};
/// Resolve config for queue-shaped CLI paths (the review
/// matchers). Moved here from the deleted `queue` submodule.
pub(crate) fn resolve_queue_config() -> CaduceusResult<Config> {
    Config::load_for_cli()
}

/// Drive the CLI from `main`.
///
/// A bare `caduceus` invocation (no subcommand) prints the clap help to
/// stdout and exits 0 — the same convention as the wrapper's
/// bare-invocation path. No config is resolved, no logging is
/// initialised, and no state is written, so a bare invocation can never
/// run a tick. `--version` / `--help` are dispatched by clap itself and
/// never reach the `None` arm.
pub fn run() -> CaduceusResult<()> {
    let raw_os_args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    let raw_lossy: Vec<String> = raw_os_args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let color_choice = caduceus::ui::caps::color_choice_from_args(&raw_lossy);
    let clap_color = match color_choice {
        caduceus::ui::ColorChoice::Auto => clap::ColorChoice::Auto,
        caduceus::ui::ColorChoice::Always => clap::ColorChoice::Always,
        caduceus::ui::ColorChoice::Never => clap::ColorChoice::Never,
    };
    let mut cmd = Cli::command().color(clap_color);
    let matches = cmd.clone().get_matches_from(raw_os_args);
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|err| err.exit());
    let caps = TermCaps::detect(color_choice);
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
            cmd.print_help()?;
            Ok(())
        }
        Some(Command::Review { action }) => review::run(action, caps),
        Some(Command::WorktreeGc {
            older_than_days,
            dry_run,
        }) => gc::run_worktree_gc(older_than_days, dry_run, caps),
        Some(Command::WorkerRun) => {
            // Container-side engine entry (OCI worker mode):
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
            // Daemon execution resolves GitHub auth via the canonical
            // `Config::load()` chain (PAT chain when static auth is
            // used; App-auth configs skip PAT resolution). Local CLI
            // subcommands stay on `Config::load_for_cli()`.
            let cfg = Config::load()?;
            // Initialise the structured log stream before any tick work
            // so every subsequent event lands in
            // `<state_dir>/processor.log`. Mirrors the documented order
            // of the cron entry point `tick::run`.
            let _log_guard = caduceus::logging::init_with_rotation_ansi(
                &cfg.log_path,
                cfg.log_max_bytes,
                cfg.log_keep_files,
                caps.stderr.color,
            )?;
            // The load-time gh-rung warning fired
            // before the subscriber existed (config loads
            // above), so re-emit it now from the flag load
            // recorded on the Config.
            if cfg.github_token_from_gh_rung {
                tracing::warn!("{GH_RUNG_DEPRECATION_WARNING}");
            }
            let outcome = caduceus::tick::run_blocking(cfg, loop_mode)?;
            // `std::process::exit` runs no destructors; drop the guard
            // so the non-blocking writer flushes pending events before
            // the process terminates.
            drop(_log_guard);
            // Map the outcome to the documented exit code so
            // the cron model (Processed / Idle / Cancelled →
            // 0; Failed → 1) holds without changing the CLI.
            let exit_code = caduceus::tick::exit_code_for(&outcome);
            std::process::exit(exit_code as i32);
        }
        Some(Command::Status { json }) => {
            // Load the same config the canonical tick
            // would use, then render the report.
            let config = Config::load_for_cli()?;
            let (output, diagnostic) = caduceus::status::report_with_caps(
                &config.state_dir,
                &config.state_backend,
                json,
                caps.stdout,
                Some(&config.api_base),
            )?;
            if json {
                println!("{output}");
            } else {
                print!("{output}");
            }
            // Map the diagnostic to the documented exit code
            // per the contract:
            //   - No diagnostic → exit 0 (valid rendered state)
            //   - NoState → exit 2 (missing state)
            //   - CorruptState → exit 1
            match diagnostic {
                Some(caduceus::status::StatusDiagnostic::NoState) => {
                    std::process::exit(2);
                }
                Some(caduceus::status::StatusDiagnostic::CorruptState { .. }) => {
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
        }) => {
            if llm_probe {
                doctor::run_llm_probe(json, record_thinking, caps)
            } else if config_check {
                doctor::run_config_check(json, config, caps)
            } else {
                doctor::run_doctor(json, skip_canary, canary_image, caps)
            }
        }
        Some(Command::MigrateState {
            dry_run,
            to_sqlite,
            rebuild_incremental_vacuum,
            full_vacuum,
        }) => {
            if rebuild_incremental_vacuum {
                migrate::run_migrate_state_rebuild_vacuum(dry_run, caps)
            } else if full_vacuum {
                migrate::run_migrate_state_full_vacuum(dry_run, caps)
            } else if to_sqlite {
                migrate::run_migrate_state_to_sqlite(dry_run, caps)
            } else {
                Err(CaduceusError::Config(
                    "--to-sqlite or a vacuum flag is required".to_string(),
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
            let report = caduceus::config::setup_config_silent(&config_dir, dry_run)?;
            let out_caps = caps.stdout;
            let theme = Theme::for_stream(out_caps);
            let glyphs = caduceus::ui::Glyphs::for_stream(out_caps);
            let safe_path = sanitize::neutralize_controls(&report.path.display().to_string());
            if dry_run {
                let action = if report.path.is_file() {
                    "leave existing"
                } else {
                    "create"
                };
                if out_caps.layout == LayoutMode::Rich {
                    print!(
                        "{}",
                        layout::dry_run_callout(
                            "caduceus setup",
                            &[format!("would {action} {safe_path}")],
                            out_caps,
                            &theme,
                        )
                    );
                } else {
                    println!("caduceus setup: dry-run, would {action} {safe_path}");
                }
            } else if report.action == SetupAction::Created {
                if out_caps.layout == LayoutMode::Rich {
                    println!(
                        "{} {}",
                        theme.paint(theme.ok, &format!("{} created", glyphs.ok)),
                        safe_path
                    );
                } else {
                    println!("caduceus setup: created {safe_path}");
                }
            }
            Ok(())
        }
        Some(Command::Logs { lines, follow, raw }) => {
            logs::run_logs(lines, follow, raw, color_choice, caps.stdout)
        }
    }
}
