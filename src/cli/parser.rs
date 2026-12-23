//! Clap parser types for the `caduceus` binary.
//!
//! Re-exported by the `cli` facade (`cli::Cli`, `cli::Command`,
//! `cli::QueueAction`, `cli::ThinkingArg`) so existing paths are unchanged.

use clap::{Parser, Subcommand, ValueEnum};

use caduceus::llm::ThinkingClass;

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
    /// Print the roff man page to stdout and exit. Hidden; used by
    /// OS packaging to install a `caduceus.1` generated from this
    /// single CLI definition.
    #[arg(long = "generate-man", hide = true)]
    pub generate_man: bool,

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
        /// (corrupt state, bad config, GitHub 401) exit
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
        action: Option<super::review::ReviewAction>,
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
        long_about = "Generate minimal non-secret configuration.\n\nWrites a \
standalone config under ~/.config/caduceus/ and leaves an existing \
configuration untouched."
    )]
    Setup {
        /// Print the planned action without writing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Print recent daemon log lines from the configured log file
    /// (P6-1/L9 port of the former chat-only `logs` surface).
    Logs {
        /// Number of trailing lines to print.
        #[arg(long, default_value_t = 100)]
        lines: usize,
        /// Keep printing lines as they are appended (Ctrl-C stops).
        #[arg(long, short = 'f')]
        follow: bool,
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
