//! Command-line entry point used by `src/main.rs`.
//!
//! The exact public surface (subcommands, flags, and bare-invocation help)
//! is documented in the CLI contract. This file holds the CLI parser and the
//! entry-point function. Implementation of the
//! individual subcommand bodies lives in the relevant module; `caduceus run`
//! ultimately delegates to `caduceus::tick::run_blocking`.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use clap::{CommandFactory, Parser, Subcommand, ValueEnum};

use caduceus::config::{Config, RawEnv, ReviewEngine, SetupAction, GH_RUNG_DEPRECATION_WARNING};
use caduceus::daemon::display;
use caduceus::error::{CaduceusError, CaduceusResult};
use caduceus::executor::oci::OciExecutor;
use caduceus::executor::{Executor, ExecutorSpec, IssueWorkTarget, WorkTarget};
use caduceus::issue::IssueKey;
use caduceus::llm::probe::run_probe;
use caduceus::llm::ThinkingClass;
use caduceus::queue::{display_digest, Phase, QueueEntry, QueueState, RemoveOutcome, StateStore};
use caduceus::readiness::{self, DiagnosticCanary, DiagnosticStatus, ReadinessVerdict};
use caduceus::DaemonLock;

mod review;

static GIT_AUTHOR_WARNED: AtomicBool = AtomicBool::new(false);

/// Schema version of the `queue` JSON envelope emitted by
/// `queue show`, `queue reset --json`, and `queue remove --json`.
/// Bumped when the envelope shape changes so consumers can detect
/// the version. Distinct from `STATUS_SCHEMA_VERSION` — the queue
/// and status schemas version independently.
const QUEUE_SCHEMA_VERSION: &str = "queue/1.0";

/// Thinking-mode class recorded by
/// `doctor --llm-probe --record-thinking` (the manual S2 loop's
/// deposit). Stored spelling of the last variant is
/// `n_a_thinking` everywhere.
#[derive(Clone, Copy, Debug, ValueEnum)]
#[value(rename_all = "snake_case")]
pub enum ThinkingArg {
    Safe,
    NeedsPreservation,
    SilentOff,
    Incompatible,
    #[value(name = "n_a_thinking")]
    NaThinking,
}

impl From<ThinkingArg> for ThinkingClass {
    fn from(arg: ThinkingArg) -> Self {
        match arg {
            ThinkingArg::Safe => ThinkingClass::Safe,
            ThinkingArg::NeedsPreservation => ThinkingClass::NeedsPreservation,
            ThinkingArg::SilentOff => ThinkingClass::SilentOff,
            ThinkingArg::Incompatible => ThinkingClass::Incompatible,
            ThinkingArg::NaThinking => ThinkingClass::NaThinking,
        }
    }
}

/// One-shot tick daemon — OCI auto-review plus labeled
/// ticket implementation. (Investigation finalization was removed in
/// v2.0.0; see docs/release-notes.md.)
#[derive(Debug, Parser)]
#[command(
    name = "caduceus",
    bin_name = "caduceus",
    version,
    about = "Sandboxed PR auto-review and handoff-ticket daemon",
    long_about = None
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,
}

/// Canonical subcommands.
///
/// A `None` value means the user invoked `caduceus` with no arguments; the
/// entry point prints help and exits 0.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run a single tick, or loop ticks in-process with `--loop`
    /// (retaining in-flight reviews across iterations).
    Run {
        /// Loop ticks in-process until SIGINT/SIGTERM instead of
        /// exiting after a single tick. Transient tick failures
        /// warn and continue; terminal or deterministic errors
        /// (corrupt state, bad config, GitHub 401/404) exit
        /// non-zero immediately, as does a continuous
        /// 60-minute streak of failed ticks.
        #[arg(long = "loop")]
        loop_mode: bool,
    },
    /// Report daemon state.
    Status {
        /// Print machine-readable JSON instead of the human summary.
        #[arg(long)]
        json: bool,
    },
    /// Check live OCI production readiness.
    Doctor {
        /// Print machine-readable JSON instead of the human summary.
        #[arg(long)]
        json: bool,
        /// Preview 3.0 config migration issues without loading the
        /// daemon config or running readiness checks.
        #[arg(long, conflicts_with = "skip_canary")]
        config_check: bool,
        /// Config file to check (only with --config-check);
        /// default: the standard load chain.
        #[arg(long, requires = "config_check")]
        config: Option<std::path::PathBuf>,
        /// Actively probe the configured LLM gateway and
        /// model(s) and persist capability rows for later ticks.
        /// Spends a bounded number of live gateway attempts;
        /// never runs on the poll path.
        #[arg(
            long = "llm-probe",
            conflicts_with_all = ["config_check", "skip_canary", "canary_image", "canary_command"]
        )]
        llm_probe: bool,
        /// Record the manually determined thinking-mode class
        /// into the probed row(s) (only with --llm-probe).
        #[arg(long = "record-thinking", requires = "llm_probe")]
        record_thinking: Option<ThinkingArg>,
        /// Do not run the optional diagnostic canary.
        #[arg(long)]
        skip_canary: bool,
        /// Digest-pinned image to use for the optional diagnostic canary.
        #[arg(long)]
        canary_image: Option<String>,
        /// Command argv to use for the optional diagnostic canary.
        #[arg(long, num_args = 1..)]
        canary_command: Vec<String>,
    },
    /// Garbage-collect stale worktrees.
    WorktreeGc {
        /// Older-than threshold in days.
        #[arg(long, default_value_t = 30)]
        older_than_days: u64,
        /// Report eligible worktrees without removing them.
        #[arg(long, default_value_t = false)]
        dry_run: bool,
    },
    /// Run one review engine pass in-process from the
    /// container contract env (OCI worker mode, slice 2/5):
    /// reads the input envelope at `CADUCEUS_INPUT_PATH`,
    /// runs the engine over the mirror at `CADUCEUS_REPO_PATH`,
    /// and writes the output envelope to
    /// `CADUCEUS_RESULT_PATH`. No flags — the env vars and
    /// envelopes are the whole configuration; see
    /// `review::engine::worker_run`.
    WorkerRun,
    /// Inspect or mutate the issue queue (`show` is the default).
    Queue {
        #[command(subcommand)]
        action: Option<QueueAction>,
    },
    /// Inspect or mutate the review queue (`list` is the default).
    Review {
        #[command(subcommand)]
        action: Option<review::ReviewAction>,
    },
    /// Migrate legacy queue state into the current schema.
    MigrateState {
        /// Path to the legacy state directory.
        #[arg(long)]
        from: Option<std::path::PathBuf>,
        /// Report what would change without modifying anything.
        #[arg(long, default_value_t = false)]
        dry_run: bool,
        /// Migrate to the SQLite state store.
        #[arg(long, default_value_t = false, conflicts_with = "from")]
        to_sqlite: bool,
        /// Rebuild the SQLite store with auto_vacuum=INCREMENTAL.
        #[arg(long, default_value_t = false, conflicts_with_all = ["from", "to_sqlite", "full_vacuum"])]
        rebuild_incremental_vacuum: bool,
        /// Run a full VACUUM on the SQLite store now.
        #[arg(long, default_value_t = false, conflicts_with_all = ["from", "to_sqlite", "rebuild_incremental_vacuum"])]
        full_vacuum: bool,
    },
    /// Generate minimal non-secret configuration.
    #[command(
        name = "setup",
        about = "Generate minimal non-secret configuration",
        long_about = "Generate minimal non-secret configuration.\n\nThis is the \
standalone-install config generator only.\nHermes-managed installs should use \
`hermes caduceus setup` instead\n(binary build, bridge seeding, state directories)."
    )]
    Setup {
        /// Print the planned action without writing.
        #[arg(long)]
        dry_run: bool,
    },
}

/// Nested subcommand for `caduceus queue`.
#[derive(Debug, Subcommand)]
pub enum QueueAction {
    /// Move a terminal entry back to `Queued`.
    Reset {
        /// `owner/repo#number` identifier (validated by `issue::IssueKey`).
        issue: String,
        /// Print the planned change without applying it.
        #[arg(long, default_value_t = false)]
        dry_run: bool,
        /// Print machine-readable JSON instead of the human summary.
        #[arg(long, default_value_t = false)]
        json: bool,
        /// Drop the persisted `FinalizationCheckpoint` along with
        /// the run-tracking fields. By default the checkpoint is
        /// preserved so a follow-up tick resumes from the saved
        /// branch / PR. When this flag is set, the CLI surfaces
        /// the branch / PR in a warning so the operator can
        /// reconcile manually; the daemon never deletes the
        /// remote branch or PR itself.
        #[arg(long, default_value_t = false)]
        force_finalization_reset: bool,
    },
    /// Create a new generation for an issue (reopen or reprocess).
    /// Increments the generation counter and moves the entry to
    /// `Queued` if it was in a terminal phase.
    Reprocess {
        /// `owner/repo#number` identifier.
        issue: String,
        /// Print the planned change without applying it.
        #[arg(long, default_value_t = false)]
        dry_run: bool,
        /// Print machine-readable JSON instead of the human summary.
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// List queue entries, or print full detail for one entry.
    Show {
        /// Optional `owner/repo#number` identifier; when omitted
        /// every entry is listed as a table.
        issue: Option<String>,
        /// Print machine-readable JSON instead of the human summary.
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Remove a queue entry entirely.
    ///
    /// Drops only the queue entry: the worktree, claim file, remote
    /// branch, and PR are left for the reaper / `worktree-gc` and
    /// are never touched. Refuses `InProgress`, `AwaitingReview`,
    /// and `Done` by default; `--force` relaxes the phase guard only
    /// (an active claim file is always refused).
    Remove {
        /// `owner/repo#number` identifier (validated by `issue::IssueKey`).
        issue: String,
        /// Print the planned change without applying it.
        #[arg(long, default_value_t = false)]
        dry_run: bool,
        /// Print machine-readable JSON instead of the human summary.
        #[arg(long, default_value_t = false)]
        json: bool,
        /// Relax the phase guard (allow `InProgress`, `AwaitingReview`,
        /// `Done`). The active-claim-file guard is never relaxable.
        #[arg(long, default_value_t = false)]
        force: bool,
    },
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
    let cli = Cli::parse();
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
        Some(Command::Queue { action: None }) => run_queue_show(None, false),
        Some(Command::Queue {
            action:
                Some(QueueAction::Reset {
                    issue,
                    dry_run,
                    json,
                    force_finalization_reset,
                }),
        }) => run_queue_reset(&issue, dry_run, json, force_finalization_reset),
        Some(Command::Queue {
            action:
                Some(QueueAction::Reprocess {
                    issue,
                    dry_run,
                    json,
                }),
        }) => run_queue_reprocess(&issue, dry_run, json),
        Some(Command::Queue {
            action: Some(QueueAction::Show { issue, json }),
        }) => run_queue_show(issue.as_deref(), json),
        Some(Command::Queue {
            action:
                Some(QueueAction::Remove {
                    issue,
                    dry_run,
                    json,
                    force,
                }),
        }) => run_queue_remove(&issue, dry_run, force, json),
        Some(Command::Review { action }) => review::run(action),
        Some(Command::WorktreeGc {
            older_than_days,
            dry_run,
        }) => run_worktree_gc(older_than_days, dry_run),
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
            let (output, diagnostic) =
                caduceus::status::report(&config.state_dir, &config.state_backend, json)?;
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
                run_llm_probe(json, record_thinking)
            } else if config_check {
                run_config_check(json, config)
            } else {
                run_doctor(json, skip_canary, canary_image, canary_command)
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
                run_migrate_state_rebuild_vacuum(dry_run)
            } else if full_vacuum {
                run_migrate_state_full_vacuum(dry_run)
            } else if to_sqlite {
                run_migrate_state_to_sqlite(dry_run)
            } else if let Some(from_path) = from {
                run_migrate_state(&from_path, dry_run)
            } else {
                Err(CaduceusError::Config(
                    "either --from <path> or --to-sqlite is required".to_string(),
                ))
            }
        }
        Some(Command::Setup { dry_run }) => {
            let hermes_home = match std::env::var_os("HERMES_HOME") {
                Some(h) => std::path::PathBuf::from(&h),
                None => {
                    eprintln!("caduceus: $HERMES_HOME is required for setup");
                    return Err(CaduceusError::Config(
                        "HERMES_HOME must be set for setup".to_string(),
                    ));
                }
            };
            let report = caduceus::config::setup_config(&hermes_home, dry_run)?;
            match report.action {
                SetupAction::Created => {
                    println!("caduceus setup: created {}", report.path.display());
                }
                SetupAction::Updated => {
                    println!("caduceus setup: updated {}", report.path.display());
                }
                SetupAction::Skipped => {} // dry-run already printed
            }
            Ok(())
        }
    }
}

/// `doctor --config-check` (Phase 0.1): preview 3.0 config
/// migration findings without loading the daemon config, running
/// readiness/canary, or writing any state. Exits 1 when findings
/// exist; resolution/read/parse errors propagate as
/// `CaduceusError` (exit 1 via `main`).
fn run_config_check(json: bool, config: Option<std::path::PathBuf>) -> CaduceusResult<()> {
    use caduceus::config::migration_3_0::{format_migration_report, scan_config_migration_3_0};

    let (path, section) = match config {
        Some(p) => {
            let section = caduceus::config::load::read_config_section(&p)?;
            (p, section)
        }
        None => caduceus::config::load::load_config_section_from_env(
            &caduceus::config::RawEnv::from_process_env(),
        )?,
    };
    let findings = scan_config_migration_3_0(&section)?;

    let mut warnings: Vec<String> = Vec::new();
    let model_configured = std::env::var("CADUCEUS_LLM_MODEL")
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false);
    if !model_configured {
        warnings.push(
            "CADUCEUS_LLM_MODEL is not set (required by the 3.0 in-process engine; the OCI path does not need it)"
                .to_string(),
        );
    }
    // Engine-specific advisory (Phase 1 wiring; inverted at
    // the §2.5 flip): with `auto_review.engine: in_process` —
    // the default since the flip, so an absent engine key
    // counts — the model is REQUIRED at engine entry (no
    // silent default, B10) — say so explicitly instead of
    // leaving the operator to discover a terminal first
    // review. Advisory only; exit semantics unchanged.
    let engine_in_process = match section.get("auto_review") {
        Some(ar) => !matches!(
            ar.get("engine").and_then(|e| e.as_str()).map(|e| e.trim()),
            Some("oci")
        ),
        None => false,
    };
    if engine_in_process && !model_configured {
        warnings.push(
            "auto_review.engine is in_process but CADUCEUS_LLM_MODEL is not set: in-process reviews will fail terminally until it is configured"
                .to_string(),
        );
    }

    // Cleartext-HTTP advisory (adopted spec pin): http base URL
    // with an API key configured travels unencrypted. Advisory
    // only — exit semantics unchanged; key presence is boolean,
    // its value is never read beyond that nor printed.
    if let Some(advisory) = cleartext_http_advisory() {
        warnings.push(advisory);
    }

    // Egress naming (§2.5 flip): under the in-process engine
    // the daemon sends review content to
    // `CADUCEUS_LLM_BASE_URL` directly — name that destination
    // whenever it is set (https here; http origins are named
    // by the cleartext advisory above).
    if engine_in_process {
        if let Some(advisory) = base_url_egress_advisory() {
            warnings.push(advisory);
        }
    }

    // Verifier-model advisory (#779, R04 extension): resolved
    // verifier equals resolved finder — explicitly set equal, or
    // reached via the R04 fallback when the override is unset.
    // Gated to the in_process engine: these env vars resolve the
    // verifier only there (the OCI path uses the sandbox stanza),
    // so under any other engine the advisory would warn about
    // config nothing resolves. Advisory only; exit semantics and
    // resolution unchanged.
    if engine_in_process {
        if let Some(advisory) = verifier_model_advisory() {
            warnings.push(advisory);
        }
    }

    if json {
        let doc = serde_json::json!({
            "config": path.display().to_string(),
            "findings": findings
                .iter()
                .map(|f| serde_json::json!({
                    "key": f.key,
                    "kind": f.kind.as_str(),
                    "message": f.message,
                }))
                .collect::<Vec<_>>(),
            "warnings": warnings,
        });
        println!("{}", serde_json::to_string_pretty(&doc)?);
    } else {
        println!("{}", format_migration_report(&findings));
        for warning in &warnings {
            println!("warning: {warning}");
        }
    }
    if !findings.is_empty() {
        std::process::exit(1);
    }
    Ok(())
}

/// Cleartext-HTTP advisory for `doctor --config-check`: fires
/// exactly when `CADUCEUS_LLM_BASE_URL` parses with scheme
/// `http` and `CADUCEUS_LLM_API_KEY` is present and non-blank.
/// Wording classifies the host (loopback informational,
/// private/LAN warning, public will-be-refused); the rendered
/// origin is scheme+host+port from the parsed URL only.
fn cleartext_http_advisory() -> Option<String> {
    let raw = std::env::var("CADUCEUS_LLM_BASE_URL").ok()?;
    let url = url::Url::parse(raw.trim()).ok()?;
    if url.scheme() != "http" {
        return None;
    }
    let key_present = std::env::var("CADUCEUS_LLM_API_KEY")
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false);
    if !key_present {
        return None;
    }
    let shown = caduceus::llm::capabilities::display_origin(url.as_str());
    Some(match caduceus::llm::client::classify_http_host(&url) {
        caduceus::llm::client::HttpHostClass::Loopback => {
            "CADUCEUS_LLM_BASE_URL is http:// loopback with an API key configured; \
                 the key stays on this host"
                .to_string()
        }
        caduceus::llm::client::HttpHostClass::PrivateOrLan => format!(
            "CADUCEUS_LLM_BASE_URL is cleartext http:// ({shown}) with an API key \
                 configured; the key and review content traverse the LAN unencrypted"
        ),
        caduceus::llm::client::HttpHostClass::Public => format!(
            "CADUCEUS_LLM_BASE_URL is cleartext http:// ({shown}) with an API key \
                 configured; the in-process engine will refuse this base URL \
                 (https required for public hosts)"
        ),
    })
}

/// Egress naming for `doctor --config-check` (§2.5 flip):
/// fires when `CADUCEUS_LLM_BASE_URL` is set and parses, so
/// the in-process gateway destination is always explicit.
/// Http origins are named by [`cleartext_http_advisory`]
/// only when an API key is configured, so the http skip
/// mirrors that gate: a keyless http gateway is named here
/// instead of nowhere. Origin only (scheme+host+port); no
/// key material is ever read.
fn base_url_egress_advisory() -> Option<String> {
    let raw = std::env::var("CADUCEUS_LLM_BASE_URL").ok()?;
    if raw.trim().is_empty() {
        return None;
    }
    let url = url::Url::parse(raw.trim()).ok()?;
    if url.scheme() == "http" {
        let key_present = std::env::var("CADUCEUS_LLM_API_KEY")
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false);
        if key_present {
            return None;
        }
    }
    let shown = caduceus::llm::capabilities::display_origin(url.as_str());
    Some(format!(
        "CADUCEUS_LLM_BASE_URL is set ({shown}); in-process reviews send \
         content to this gateway directly from the daemon"
    ))
}

/// Verifier-model advisory for `doctor --config-check` (#779,
/// R04 extension): fires when the resolved verifier model equals
/// the resolved finder model — set explicitly equal, or reached
/// via the R04 fallback (`CADUCEUS_LLM_MODEL_VERIFIER` unset
/// falls back to `CADUCEUS_LLM_MODEL`). Comparison uses the same
/// trim-and-drop-empty normalisation as `LlmConfig::from_raw_env`.
/// No model-strength ordering exists in the codebase, so this
/// covers equality only — a "weaker" verifier cannot be judged.
/// The caller gates this to the `in_process` engine (the only path
/// where these env vars resolve a verifier). Advisory only:
/// resolution and exit semantics unchanged.
fn verifier_model_advisory() -> Option<String> {
    let finder = std::env::var("CADUCEUS_LLM_MODEL")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())?;
    let verifier = std::env::var("CADUCEUS_LLM_MODEL_VERIFIER")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    Some(match verifier {
        Some(verifier) if verifier == finder => format!(
            "CADUCEUS_LLM_MODEL_VERIFIER equals CADUCEUS_LLM_MODEL ({finder}); \
             the verifier resolves to the same model as the finder, so verification \
             is not independent — set CADUCEUS_LLM_MODEL_VERIFIER to a distinct model"
        ),
        Some(_) => return None,
        None => format!(
            "CADUCEUS_LLM_MODEL_VERIFIER is not set; the verifier falls back to \
             CADUCEUS_LLM_MODEL ({finder}) (R04), so verification runs on the finder \
             model — set CADUCEUS_LLM_MODEL_VERIFIER to a distinct model for an \
             independent verification pass"
        ),
    })
}

/// `doctor --llm-probe` dispatch: bypasses readiness entirely
/// (no readiness verdict, no informational report, no canary) —
/// its exit classes are the probe matrix's own (0/1/2).
fn run_llm_probe(json: bool, record_thinking: Option<ThinkingArg>) -> CaduceusResult<()> {
    let config = Config::load_for_cli()?;
    let engine_in_process = matches!(
        config.auto_review.as_ref().map(|section| section.engine),
        Some(ReviewEngine::InProcess)
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| CaduceusError::Other(format!("build probe runtime: {err}")))?;
    let outcome = runtime.block_on(run_probe(
        &config.llm,
        engine_in_process,
        &config.state_dir,
        record_thinking.map(ThinkingClass::from),
        caduceus::llm::client::DEFAULT_BASE_DELAY,
    ));
    for warning in &outcome.report.warnings {
        eprintln!("caduceus doctor --llm-probe: {warning}");
    }
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&outcome.report.to_json())?
        );
    } else {
        print!("{}", outcome.report.render_human());
    }
    if outcome.exit_code != 0 {
        std::process::exit(outcome.exit_code);
    }
    Ok(())
}

fn run_doctor(
    json: bool,
    skip_canary: bool,
    canary_image: Option<String>,
    canary_command: Vec<String>,
) -> CaduceusResult<()> {
    let config = Config::load_for_cli()?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| CaduceusError::Other(format!("build doctor runtime: {err}")))?;
    let mut report = runtime.block_on(readiness::run_live(&config));
    if !skip_canary {
        let image = canary_image.or_else(|| std::env::var("CADUCEUS_DOCTOR_CANARY_IMAGE").ok());
        let command = if canary_command.is_empty() {
            std::env::var("CADUCEUS_DOCTOR_CANARY_COMMAND")
                .ok()
                .map(|value| value.split_whitespace().map(str::to_string).collect())
                .unwrap_or_default()
        } else {
            canary_command
        };
        let canary = runtime.block_on(run_canary(&config, &report, image, command));
        report.diagnostic_canary = Some(canary);
    } else {
        report.diagnostic_canary = Some(DiagnosticCanary {
            status: DiagnosticStatus::Skip,
            detail: "disabled by --skip-canary".to_string(),
        });
    }
    if let Err(err) = readiness::write_informational_report(&config.state_dir, &report) {
        eprintln!("caduceus doctor: could not write informational report: {err}");
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", readiness::render_human(&report));
    }
    if report.verdict == ReadinessVerdict::Unavailable {
        std::process::exit(1);
    }
    Ok(())
}

async fn run_canary(
    config: &Config,
    report: &caduceus::readiness::ReadinessReport,
    image: Option<String>,
    command: Vec<String>,
) -> DiagnosticCanary {
    let Some(image) = image else {
        return DiagnosticCanary {
            status: DiagnosticStatus::Skip,
            detail:
                "no canary image configured (use --canary-image or CADUCEUS_DOCTOR_CANARY_IMAGE)"
                    .to_string(),
        };
    };
    if command.is_empty() {
        return DiagnosticCanary {
            status: DiagnosticStatus::Skip,
            detail: "no canary command configured (use --canary-command or CADUCEUS_DOCTOR_CANARY_COMMAND)".to_string(),
        };
    }
    if report.verdict != ReadinessVerdict::Ready {
        return DiagnosticCanary {
            status: DiagnosticStatus::Skip,
            detail: "mandatory readiness is unavailable; canary was not attempted".to_string(),
        };
    }
    let Some(sandbox) = config.sandbox.as_ref() else {
        return DiagnosticCanary {
            status: DiagnosticStatus::Skip,
            detail: "OCI sandbox is not configured".to_string(),
        };
    };
    let mut canary_config = config.clone();
    let mut canary_sandbox = sandbox.clone();
    canary_sandbox.image = image;
    canary_sandbox.pull_policy = caduceus::config::OciPullPolicy::IfMissing;
    canary_config.sandbox = Some(canary_sandbox);

    let run_id = format!("doctor-canary-{}", uuid::Uuid::new_v4().simple());
    let canary_root = std::env::temp_dir().join(&run_id);
    canary_config.state_dir = canary_root.join("state");
    canary_config.repo_storage_root = canary_root.join("repos");
    canary_config.workdir_base = canary_root.join("workdirs");
    canary_config.log_path = canary_root.join("doctor-canary.log");
    let canary_paths = [
        canary_config.state_dir.clone(),
        canary_config.repo_storage_root.clone(),
        canary_config.workdir_base.clone(),
    ];
    if let Err(err) = canary_paths.iter().try_for_each(std::fs::create_dir_all) {
        return DiagnosticCanary {
            status: DiagnosticStatus::Failure,
            detail: format!("cannot create canary storage: {err}"),
        };
    }
    #[cfg(unix)]
    for path in &canary_paths {
        if let Err(err) =
            std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o700))
        {
            let _ = std::fs::remove_dir_all(&canary_root);
            return DiagnosticCanary {
                status: DiagnosticStatus::Failure,
                detail: format!("cannot secure canary storage: {err}"),
            };
        }
    }
    let worktree = canary_config.workdir_base.join(&run_id);
    if let Err(err) = std::fs::create_dir_all(&worktree) {
        let _ = std::fs::remove_dir_all(&canary_root);
        return DiagnosticCanary {
            status: DiagnosticStatus::Failure,
            detail: format!("cannot create canary worktree: {err}"),
        };
    }
    let issue = match IssueKey::parse("caduceus/doctor#1") {
        Ok(issue) => issue,
        Err(err) => {
            let _ = std::fs::remove_dir_all(&canary_root);
            return DiagnosticCanary {
                status: DiagnosticStatus::Failure,
                detail: format!("cannot create canary issue key: {err}"),
            };
        }
    };
    let spec = ExecutorSpec {
        self_exe: std::env::current_exe().unwrap_or_else(|_| std::path::PathBuf::from("caduceus")),
        target: WorkTarget::Issue(IssueWorkTarget {
            key: issue,
            title: "OCI readiness canary".to_string(),
            body: "Diagnostic only".to_string(),
            labels: Vec::new(),
            branch_name: "doctor-canary".to_string(),
        }),
        worktree: worktree.clone(),
        run_id,
        context_json: "{}".to_string(),
        worker_command: command,
        cancellation: tokio_util::sync::CancellationToken::new(),
    };
    let executor = OciExecutor::new(
        canary_config.clone(),
        std::sync::Arc::new(caduceus::infra::disk::DiskPressureGuard::from_config(
            &canary_config,
        )),
    );
    let outcome = executor.run(&spec).await;
    let issue_key = match &spec.target {
        WorkTarget::Issue(issue) => &issue.key,
        WorkTarget::PullRequest(_) => {
            return DiagnosticCanary {
                status: DiagnosticStatus::Failure,
                detail: "doctor canary only supports issue targets".to_string(),
            };
        }
    };
    let result = match outcome {
        Ok(outcome) => match caduceus::worker::parse_result_file(&outcome.result_path, issue_key) {
            Ok(result) => DiagnosticCanary {
                status: DiagnosticStatus::Pass,
                detail: format!("production path completed with {:?} result", result.status),
            },
            Err(err) => DiagnosticCanary {
                status: DiagnosticStatus::Failure,
                detail: format!("result artifact validation failed: {err}"),
            },
        },
        Err(err) => DiagnosticCanary {
            status: DiagnosticStatus::Failure,
            detail: format!("production path failed: {err}"),
        },
    };
    let _ = std::fs::remove_dir_all(canary_root);
    result
}

/// `caduceus worktree-gc [--older-than-days N] [--dry-run]` —
/// the early-release maintenance entry point that sweeps stale
/// worktrees across every repository in
/// `config.watched_repos`.
///
/// The action is a thin wrapper around
/// [`caduceus::worktree::gc`]; it owns config loading, the
/// `DaemonLock` (so a tick is not concurrent with the sweep),
/// and the report rendering.
fn run_worktree_gc(older_than_days: u64, dry_run: bool) -> CaduceusResult<()> {
    let config = Config::load_for_cli()?;
    let state_dir = config.state_dir.clone();
    // The GC may legitimately take seconds when many
    // worktrees are present; the daemon lock is non-blocking
    // so a concurrent tick wins the race. We log a clear
    // error so the operator can re-run later.
    let _daemon = match DaemonLock::try_acquire(&state_dir)? {
        Some(lock) => lock,
        None => {
            eprintln!(
                "caduceus: another tick holds {}/daemon.lock; refusing to GC",
                state_dir.display()
            );
            return Err(CaduceusError::Worktree {
                context: "gc",
                stderr: "another tick is in progress; refusing to GC".to_string(),
            });
        }
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| CaduceusError::Worktree {
            context: "gc",
            stderr: format!("build tokio runtime: {err}"),
        })?;
    let removed = rt.block_on(caduceus::worktree::gc(&config, older_than_days, dry_run))?;
    let review_removed = {
        let runner = caduceus::worktree::GitRunner::new(&config);
        rt.block_on(caduceus::repo::review_worktree::gc_review_worktrees(
            &config,
            &runner,
            older_than_days,
            dry_run,
        ))?
    };
    if dry_run {
        println!("caduceus worktree-gc: dry-run complete; 0 worktrees removed (use without --dry-run to apply)");
    } else {
        println!(
            "caduceus worktree-gc: removed {removed} worktree(s) and {review_removed} review worktree(s)"
        );
    }
    Ok(())
}

/// `caduceus queue reset <owner/repo#number>` — the early-release
/// recovery operation for a `Failed` or `Skipped` entry.
///
/// The CLI acquires `DaemonLock` and the `state.lock` (so it
/// cannot run concurrently with a tick) and refuses entries
/// with an active claim file. The persisted
/// `FinalizationCheckpoint` is preserved by default; the
/// `--force-finalization-reset` flag drops it and surfaces the
/// branch / PR in a warning so the operator can reconcile
/// manually. The daemon never deletes the remote branch or PR
/// itself.
fn run_queue_reset(
    issue: &str,
    dry_run: bool,
    json: bool,
    force_finalization_reset: bool,
) -> CaduceusResult<()> {
    let key = IssueKey::parse(issue)?;
    // Honour $CADUCEUS_CONFIG for explicit operator scripts; fall
    // back to the canonical resolution chain otherwise. The cron
    // tick uses `Config::load`, but a CLI reset typically runs
    // from a script that already has the config path in env.
    let config = resolve_queue_config()?;
    let state_dir = config.state_dir.clone();
    if dry_run {
        // Dry-run: read-only. Don't take the daemon lock — we
        // still need to load the state to report what would
        // change, but we never write.
        let store = StateStore::open(&state_dir)?;
        let snap = store.snapshot()?;
        let entry = snap.entry(&key).ok_or_else(|| CaduceusError::Queue {
            context: "reset",
            stderr: format!("no entry for {}", key.display_key()),
        })?;
        let checkpoint = store.finalization_for(&key)?;
        if json {
            print_queue_json(
                &state_dir,
                serde_json::json!({
                    "action": "reset",
                    "dry_run": true,
                    "key": key.display_key(),
                    "cleared_finalization": force_finalization_reset,
                    "dropped_checkpoint": checkpoint,
                }),
            )?;
            return Ok(());
        }
        println!(
            "would reset {} (phase={:?}, attempts={}, last_error={:?}, last_run_id={:?})",
            key.display_key(),
            entry.phase,
            entry.attempts,
            entry.last_error,
            entry.last_run_id
        );
        if let Some(check) = checkpoint.as_ref() {
            println!(
                "  finalization checkpoint (would {}): branch={:?}, run_id={:?}, stage={:?}, pr_url={:?}",
                if force_finalization_reset { "drop" } else { "preserve" },
                check.branch_name,
                check.run_id,
                check.stage,
                check.pr_url
            );
        }
        return Ok(());
    }
    // Live path: take the daemon lock first so a concurrent tick
    // can't run while we're mutating state. Then take the
    // state.lock (acquired inside `StateStore::reset_entry`).
    let _daemon = match DaemonLock::try_acquire(&state_dir)? {
        Some(lock) => lock,
        None => {
            eprintln!(
                "caduceus: another tick holds {}/daemon.lock; refusing to reset",
                state_dir.display()
            );
            return Err(CaduceusError::Queue {
                context: "reset",
                stderr: "another tick is in progress; refusing to reset".to_string(),
            });
        }
    };
    let store = StateStore::open(&state_dir)?;
    let outcome = store.reset_entry(&key, force_finalization_reset)?;
    if json {
        print_queue_json(&state_dir, serde_json::to_value(&outcome)?)?;
        return Ok(());
    }
    println!("reset {} to Queued", key.display_key());
    if let Some(check) = outcome.dropped_checkpoint.as_ref() {
        eprintln!(
            "warning: dropped finalization checkpoint branch={:?} run_id={:?} stage={:?} pr_url={:?} pr_number={:?} commit_oid={:?}",
            check.branch_name,
            check.run_id,
            check.stage,
            check.pr_url,
            check.pr_number,
            check.commit_oid
        );
        eprintln!(
            "warning: the remote branch and PR were NOT deleted; reconcile manually if appropriate"
        );
    }
    Ok(())
}

/// `caduceus queue show [<issue>] [--json]` — read-only inspection
/// of the queue. The list form renders every entry as a table in
/// `BTreeMap` (lexical) order; the detail form renders one entry
/// including its finalization checkpoint. Both forms support
/// `--json` with the versioned queue envelope. `show` never takes
/// the daemon lock and never writes state.
fn run_queue_show(issue: Option<&str>, json: bool) -> CaduceusResult<()> {
    let config = resolve_queue_config()?;
    let state_dir = config.state_dir.clone();
    let store = StateStore::open(&state_dir)?;
    let snap = store.snapshot()?;
    match issue {
        None => {
            if json {
                let entries: Vec<&QueueEntry> = snap.entries.values().collect();
                print_queue_json(&state_dir, serde_json::json!({ "entries": entries }))?;
            } else {
                println!("{}", render_queue_table(&snap));
            }
        }
        Some(issue_text) => {
            let key = IssueKey::parse(issue_text)?;
            match snap.entry(&key) {
                Some(entry) => {
                    if json {
                        print_queue_json(&state_dir, serde_json::to_value(entry)?)?;
                    } else {
                        println!("{}", render_entry_detail(entry));
                    }
                }
                None => {
                    let err = CaduceusError::Queue {
                        context: "show",
                        stderr: format!("no entry for {}", key.display_key()),
                    };
                    if json {
                        print_queue_json_with_diagnostic(
                            &state_dir,
                            serde_json::Value::Null,
                            Some("no_entry"),
                        )?;
                    }
                    return Err(err);
                }
            }
        }
    }
    Ok(())
}

/// `caduceus queue remove <issue> [--dry-run] [--force] [--json]` —
/// drop a queue entry entirely. Only the queue entry is removed:
/// the worktree, claim file, remote branch, and PR are left for the
/// reaper / `worktree-gc` and are never touched. `--force` relaxes
/// the phase guard only; an active claim file is always refused.
/// The live path takes the daemon lock so a concurrent tick cannot
/// run while state is mutated; the dry-run path is read-only and
/// never takes the lock.
fn run_queue_remove(issue: &str, dry_run: bool, force: bool, json: bool) -> CaduceusResult<()> {
    let key = IssueKey::parse(issue)
        .map_err(|e| CaduceusError::Config(format!("invalid issue key: {e}")))?;
    let config = resolve_queue_config()?;
    let state_dir = config.state_dir.clone();
    if dry_run {
        // Dry-run: read-only. Don't take the daemon lock — we
        // still need to load the state to report what would
        // change, but we never write.
        let store = StateStore::open(&state_dir)?;
        let snap = store.snapshot()?;
        let entry = snap.entry(&key).ok_or_else(|| CaduceusError::Queue {
            context: "remove",
            stderr: format!("no entry for {}", key.display_key()),
        })?;
        // Mirror the live guards so a dry-run surfaces the same
        // refusal the operator would hit on the real remove.
        if !force {
            match entry.phase {
                Phase::InProgress | Phase::AwaitingReview | Phase::Done => {
                    return Err(CaduceusError::Queue {
                        context: "remove",
                        stderr: format!(
                            "refusing to remove entry {}: phase is {:?}; use --force to override",
                            key.display_key(),
                            entry.phase
                        ),
                    });
                }
                _ => {}
            }
        }
        let digest = display_digest(&key.display_key());
        let claim_path = store.claims_dir().join(format!("{digest}.claim"));
        if claim_path.is_file() {
            return Err(CaduceusError::Queue {
                context: "remove",
                stderr: format!(
                    "refusing to remove entry {}: active claim file exists",
                    key.display_key()
                ),
            });
        }
        let outcome = RemoveOutcome {
            key: key.display_key(),
            phase: entry.phase.as_str().to_string(),
            dropped_checkpoint: entry.finalization.clone(),
        };
        if json {
            print_queue_json(&state_dir, serde_json::to_value(&outcome)?)?;
        } else {
            println!("would remove {} (phase={})", outcome.key, outcome.phase);
            if outcome.dropped_checkpoint.is_some() {
                println!("  finalization checkpoint would be dropped");
            }
        }
        return Ok(());
    }
    // Live path: take the daemon lock first so a concurrent tick
    // can't run while we're mutating state. Then take the
    // state.lock (acquired inside `StateStore::remove_entry`).
    let _daemon = match DaemonLock::try_acquire(&state_dir)? {
        Some(lock) => lock,
        None => {
            eprintln!(
                "caduceus: another tick holds {}/daemon.lock; refusing to remove",
                state_dir.display()
            );
            return Err(CaduceusError::Queue {
                context: "remove",
                stderr: "another tick is in progress; refusing to remove".to_string(),
            });
        }
    };
    let store = StateStore::open(&state_dir)?;
    let outcome = store.remove_entry(&key, force)?;
    if json {
        print_queue_json(&state_dir, serde_json::to_value(&outcome)?)?;
        return Ok(());
    }
    println!("removed {}", outcome.key);
    if let Some(check) = outcome.dropped_checkpoint.as_ref() {
        eprintln!(
            "warning: dropped finalization checkpoint branch={:?} run_id={:?} stage={:?} pr_url={:?} pr_number={:?} commit_oid={:?}",
            check.branch_name,
            check.run_id,
            check.stage,
            check.pr_url,
            check.pr_number,
            check.commit_oid
        );
        eprintln!(
            "warning: the remote branch and PR were NOT deleted; reconcile manually if appropriate"
        );
    }
    Ok(())
}

/// Resolve the queue CLI config through `$CADUCEUS_CONFIG` first,
/// then the canonical chain — the same resolution every queue
/// subcommand uses (single CLI seam: [`Config::load_for_cli`]).
fn resolve_queue_config() -> CaduceusResult<Config> {
    Config::load_for_cli()
}

/// Print a versioned `queue/1.0` JSON envelope to stdout.
fn print_queue_json(state_dir: &Path, payload: serde_json::Value) -> CaduceusResult<()> {
    print_queue_json_with_diagnostic(state_dir, payload, None)
}

/// Print a versioned `queue/1.0` JSON envelope with an optional
/// top-level `diagnostic` string, mirroring the `status --json`
/// envelope convention.
fn print_queue_json_with_diagnostic(
    state_dir: &Path,
    payload: serde_json::Value,
    diagnostic: Option<&str>,
) -> CaduceusResult<()> {
    let envelope = serde_json::json!({
        "app_version": env!("CARGO_PKG_VERSION"),
        "schema": QUEUE_SCHEMA_VERSION,
        "state_dir": state_dir.display().to_string(),
        "diagnostic": diagnostic,
        "payload": payload,
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&envelope).map_err(|err| {
            CaduceusError::Other(format!("serialise queue JSON envelope: {err}"))
        })?
    );
    Ok(())
}

/// Render the human list table for `queue show`. Columns: key,
/// phase, ticket type, attempts, generation, and age (seconds since
/// `updated_at`). Entries iterate in `BTreeMap` lexical order.
///
/// The rendering policy lives in [`caduceus::daemon::display`]: plain
/// mode (piped / CI / `NO_COLOR` / `TERM=dumb`) reproduces the
/// tab-separated legacy bytes verbatim; interactive mode aligns the
/// columns and colours the phase cells.
fn render_queue_table(state: &QueueState) -> String {
    display::render_queue_table(state, display::detect_style(), display::terminal_width())
}

/// Render the human detail view for `queue show <key>`, including
/// the finalization checkpoint (branch, run id, stage, PR).
fn render_entry_detail(entry: &QueueEntry) -> String {
    display::render_queue_entry_detail(entry, display::detect_style(), display::terminal_width())
}

/// `caduceus queue reprocess <issue> [--dry-run] [--json]` — create a
/// new generation for the issue, incrementing its generation counter
/// and moving it back to `Queued` if it was in a terminal phase.
///
/// `--json` emits the same versioned `queue/1.0` envelope as
/// reset/remove/show, with an `action: "reprocess"` payload carrying
/// the previous and new generation.
fn run_queue_reprocess(issue: &str, dry_run: bool, json: bool) -> CaduceusResult<()> {
    let key = IssueKey::parse(issue)
        .map_err(|e| CaduceusError::Config(format!("invalid issue key: {e}")))?;
    let config = resolve_queue_config()?;
    let state_dir = config.state_dir.clone();
    let store = StateStore::open(&state_dir)?;
    let snap = store.snapshot()?;
    let previous_generation = snap
        .entry(&key)
        .ok_or_else(|| CaduceusError::Queue {
            context: "reprocess",
            stderr: format!("entry {} not found in queue", key.display_key()),
        })?
        .generation;

    if dry_run {
        if json {
            print_queue_json(
                &state_dir,
                serde_json::json!({
                    "action": "reprocess",
                    "dry_run": true,
                    "key": key.display_key(),
                    "previous_generation": previous_generation,
                    "new_generation": previous_generation.saturating_add(1),
                }),
            )?;
            return Ok(());
        }
        println!(
            "reprocess {}: current generation={}, would set generation={}",
            key.display_key(),
            previous_generation,
            previous_generation.saturating_add(1),
        );
        return Ok(());
    }

    store.reprocess_entry(&key)?;
    // Re-read the persisted entry so the report carries the generation
    // the store actually wrote rather than a locally computed guess.
    let persisted = store.snapshot()?;
    let new_generation = persisted
        .entry(&key)
        .map(|entry| entry.generation)
        .unwrap_or_else(|| previous_generation.saturating_add(1));
    if json {
        print_queue_json(
            &state_dir,
            serde_json::json!({
                "action": "reprocess",
                "dry_run": false,
                "key": key.display_key(),
                "previous_generation": previous_generation,
                "new_generation": new_generation,
            }),
        )?;
        return Ok(());
    }
    println!(
        "reprocessed {}: new generation={}",
        key.display_key(),
        new_generation,
    );
    Ok(())
}

/// `caduceus migrate-state --to-sqlite [--dry-run]` —
/// migrate the current JSON state to the SQLite store.
fn run_migrate_state_to_sqlite(dry_run: bool) -> CaduceusResult<()> {
    let cfg_path = resolve_config_path_for_write();
    let config = match cfg_path.as_ref() {
        Some(path) => Config::load_from_captured(path, &RawEnv::from_process_env())?,
        None => Config::load()?,
    };
    let state_dir = config.state_dir.clone();
    let report = caduceus::migrate_to_sqlite::migrate_to_sqlite(
        &state_dir,
        dry_run,
        caduceus::migrate_to_sqlite::LockPolicy::Acquire,
        cfg_path.as_deref(),
    )?;
    match &report.outcome {
        caduceus::migrate_to_sqlite::SqliteMigrationOutcome::Migrated {
            entries,
            review,
            skipped_review_tables,
        } => {
            println!(
                "caduceus migrate-state: migrated {entries} issue entries and review rows \
                 (queue={}, state={}, history={}, ci_rejections={}) to SQLite (backend: sqlite)",
                review.queue, review.state, review.history, review.ci_rejections
            );
            if !skipped_review_tables.is_empty() {
                println!(
                    "caduceus migrate-state: skipped non-empty review tables: {}",
                    skipped_review_tables.join(", ")
                );
            }
        }
        caduceus::migrate_to_sqlite::SqliteMigrationOutcome::DryRun {
            would_migrate,
            review,
        } => {
            println!(
                "caduceus migrate-state: dry-run; would migrate {would_migrate} issue entries \
                 and review rows (queue={}, state={}, history={}, ci_rejections={}) \
                 (backend would be: sqlite)",
                review.queue, review.state, review.history, review.ci_rejections
            );
        }
        caduceus::migrate_to_sqlite::SqliteMigrationOutcome::AlreadyCurrent => {
            println!("caduceus migrate-state: already current; backend: json");
        }
    }
    Ok(())
}

/// `caduceus migrate-state --rebuild-incremental-vacuum [--dry-run]` —
/// retrofit `auto_vacuum=INCREMENTAL` onto the SQLite store via a
/// verified `VACUUM INTO` rebuild. Refuses while another process
/// holds the daemon lock.
fn run_migrate_state_rebuild_vacuum(dry_run: bool) -> CaduceusResult<()> {
    let config = Config::load_for_cli()?;
    let report =
        caduceus::migrate_to_sqlite::rebuild_incremental_vacuum(&config.state_dir, dry_run)?;
    match &report.outcome {
        caduceus::migrate_to_sqlite::VacuumRebuildOutcome::Rebuilt {
            rows_verified,
            bytes_before,
            bytes_after,
            backup_path,
        } => {
            println!(
                "caduceus migrate-state: rebuilt SQLite store with auto_vacuum=INCREMENTAL \
                 ({rows_verified} rows verified, {bytes_before} -> {bytes_after} bytes); \
                 prior database preserved at {}",
                backup_path.display()
            );
        }
        caduceus::migrate_to_sqlite::VacuumRebuildOutcome::AlreadyIncremental { bytes } => {
            println!(
                "caduceus migrate-state: SQLite store already uses auto_vacuum=INCREMENTAL \
                 ({bytes} bytes); nothing to rebuild"
            );
        }
        caduceus::migrate_to_sqlite::VacuumRebuildOutcome::DryRun { auto_vacuum_mode } => {
            println!(
                "caduceus migrate-state: dry-run; SQLite store auto_vacuum={auto_vacuum_mode} \
                 (rebuild would set INCREMENTAL)"
            );
        }
    }
    Ok(())
}

/// `caduceus migrate-state --full-vacuum [--dry-run]` — reclaim the
/// whole freelist now. Refuses while another process holds the
/// daemon lock.
fn run_migrate_state_full_vacuum(dry_run: bool) -> CaduceusResult<()> {
    let config = Config::load_for_cli()?;
    let report = caduceus::migrate_to_sqlite::full_vacuum(&config.state_dir, dry_run)?;
    if report.dry_run {
        println!(
            "caduceus migrate-state: dry-run; SQLite store is {} bytes with {} freelist pages",
            report.bytes_before, report.freelist_pages_before
        );
    } else {
        println!(
            "caduceus migrate-state: full VACUUM complete ({} -> {} bytes, freelist {} -> {} pages)",
            report.bytes_before,
            report.bytes_after,
            report.freelist_pages_before,
            report.freelist_pages_after
        );
    }
    Ok(())
}

/// Best-effort resolution of the config file path so the migration
/// command can write `state_backend` back to the same file the daemon
/// loads from. Returns `None` when no canonical path is known (the
/// migration still succeeds, but the config is left untouched).
fn resolve_config_path_for_write() -> Option<std::path::PathBuf> {
    if let Some(path) = std::env::var_os("CADUCEUS_CONFIG") {
        return Some(std::path::PathBuf::from(path));
    }
    if let Some(hermes_home) = std::env::var_os("HERMES_HOME") {
        return Some(std::path::PathBuf::from(hermes_home).join("config.yaml"));
    }
    if let Ok(home) = std::env::var("HOME") {
        return Some(std::path::PathBuf::from(home).join(".config/caduceus/config.yaml"));
    }
    None
}

/// `caduceus migrate-state --from <path> [--dry-run]` —
/// import a legacy v0 state file into the current schema
/// under `<state_dir>/state.json`. The import path is
/// idempotent: a second invocation with the same input
/// against an unchanged live state is a no-op. See
/// "The migrate-state Subcommand" in
/// https://github.com/jrpbuilds/caduceus/wiki/State-Recovery for
/// the rollout, rollback, and recovery procedures.
fn run_migrate_state(from: &std::path::Path, dry_run: bool) -> CaduceusResult<()> {
    let config = Config::load_for_cli()?;
    let state_dir = config.state_dir.clone();
    let report = caduceus::migrate::run(from, &state_dir, dry_run)?;
    match &report.outcome {
        caduceus::migrate::MigrationOutcome::Imported { migrated, skipped } => {
            println!("caduceus migrate-state: imported {migrated} entries, skipped {skipped}");
        }
        caduceus::migrate::MigrationOutcome::DryRun {
            would_migrate,
            would_skip,
        } => {
            println!(
                "caduceus migrate-state: dry-run; would import {would_migrate}, would skip {would_skip}"
            );
        }
        caduceus::migrate::MigrationOutcome::AlreadyCurrent => {
            println!("caduceus migrate-state: already current; no changes");
        }
    }
    Ok(())
}
