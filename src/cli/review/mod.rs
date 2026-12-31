//! `caduceus review` — review operator CLI.
//!
//! Symmetric with `caduceus queue`: bare invocation lists the queue,
//! `show` prints detail, and `reset` / `reprocess` / `remove` recover
//! terminal entries. Both JSON and SQLite backends are supported
//! (`config.state_backend`). Read paths never take the daemon lock;
//! live mutations take `daemon.lock` (except `reprocess`, which
//! mirrors queue and uses only the review exclusive lock).
//!
//! Envelope: `review/1.0` (list folds former `status` counts into the
//! payload; mutation outcomes join the family and carry a uniform
//! `action` + `dry_run` wrapper in both dry-run and live modes).
//!
//! Facade: holds `ReviewAction` and the `run` dispatch; handlers, row
//! derivation, matchers/locking, and rendering live in submodules.

use clap::{Subcommand, ValueEnum};

use caduceus::error::CaduceusResult;
use caduceus::review::engine::capture::{BandFilter, CaptureQueryFilter, DispositionFilter};
use caduceus::ui::TermCaps;

mod handlers;
mod matchers;
mod render;
mod rows;

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
pub enum CliDisposition {
    #[default]
    All,
    Persisted,
    Dropped,
    #[value(name = "finder_drop")]
    FinderDrop,
}

impl From<CliDisposition> for DispositionFilter {
    fn from(value: CliDisposition) -> Self {
        match value {
            CliDisposition::All => DispositionFilter::All,
            CliDisposition::Persisted => DispositionFilter::Persisted,
            CliDisposition::Dropped => DispositionFilter::Dropped,
            CliDisposition::FinderDrop => DispositionFilter::FinderDrop,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
pub enum CliBand {
    #[default]
    All,
    High,
    Mid,
    Low,
}

impl From<CliBand> for BandFilter {
    fn from(value: CliBand) -> Self {
        match value {
            CliBand::All => BandFilter::All,
            CliBand::High => BandFilter::High,
            CliBand::Mid => BandFilter::Mid,
            CliBand::Low => BandFilter::Low,
        }
    }
}

/// Nested subcommand for `caduceus review`. `None` (bare
/// `caduceus review`) defaults to list.
#[derive(Debug, Subcommand)]
pub enum ReviewAction {
    /// List every review queue entry (aggregate phase counts in the header).
    List {
        /// Optional `owner/repo` filter (scopes rows and phase counts).
        repo: Option<String>,
        /// Print machine-readable JSON instead of the human summary.
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Show full detail + history for one `(repo, pr)`.
    Show {
        /// `owner/repo` repository.
        repo: String,
        /// Pull request number.
        pr: u64,
        /// Print machine-readable JSON instead of the human summary.
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Move a terminal review (`Failed`/`Skipped`/`NeedsAttention`) back to `Queued`.
    Reset {
        /// `owner/repo` repository.
        repo: String,
        /// Pull request number.
        pr: u64,
        /// Print the planned change without applying it.
        #[arg(long, default_value_t = false)]
        dry_run: bool,
        /// Print machine-readable JSON instead of the human summary.
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Bump generation, re-arm publication, and re-queue a terminal review.
    Reprocess {
        /// `owner/repo` repository.
        repo: String,
        /// Pull request number.
        pr: u64,
        /// Print the planned change without applying it.
        #[arg(long, default_value_t = false)]
        dry_run: bool,
        /// Print machine-readable JSON instead of the human summary.
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Drop the review queue entry and per-PR state (history retained).
    Remove {
        /// `owner/repo` repository.
        repo: String,
        /// Pull request number.
        pr: u64,
        /// Print the planned change without applying it.
        #[arg(long, default_value_t = false)]
        dry_run: bool,
        /// Print machine-readable JSON instead of the human summary.
        #[arg(long, default_value_t = false)]
        json: bool,
        /// Relax the phase guard (allow `InProgress`). Claim files are never relaxable.
        #[arg(long, default_value_t = false)]
        force: bool,
    },
    /// Query persisted review captures (read-only).
    Captures {
        /// Filter by `owner/repo` repository.
        #[arg(long)]
        repo: Option<String>,
        /// Filter by pull request number.
        #[arg(long)]
        pr: Option<u64>,
        /// Filter by head SHA prefix.
        #[arg(long)]
        sha: Option<String>,
        /// Filter by capture or review run ULID.
        #[arg(long)]
        run_id: Option<String>,
        /// Filter by candidate disposition.
        #[arg(long, value_enum, default_value_t = CliDisposition::All)]
        disposition: CliDisposition,
        /// Filter by confidence band (`high` >=70, `mid` 40..=69, `low` <40).
        #[arg(long, value_enum, default_value_t = CliBand::All)]
        band: CliBand,
        /// Filter by gate or drop reason.
        #[arg(long)]
        reason: Option<String>,
        /// Maximum number of candidate rows to return.
        #[arg(long)]
        limit: Option<usize>,
        /// Print machine-readable JSON instead of the human summary.
        #[arg(long, default_value_t = false)]
        json: bool,
    },
}

/// Dispatch `caduceus review [<action>]` using the same env-aware
/// config resolution the other CLI subcommands use. Bare invocation
/// (`action == None`) defaults to list.
pub fn run(action: Option<ReviewAction>, caps: TermCaps) -> CaduceusResult<()> {
    let config = super::resolve_queue_config()?;
    match action {
        None => handlers::run_review_list(&config, None, false, caps.stdout),
        Some(ReviewAction::List { repo, json }) => {
            handlers::run_review_list(&config, repo.as_deref(), json, caps.stdout)
        }
        Some(ReviewAction::Show { repo, pr, json }) => {
            handlers::run_review_show(&config, &repo, pr, json, caps.stdout)
        }
        Some(ReviewAction::Reset {
            repo,
            pr,
            dry_run,
            json,
        }) => handlers::run_review_reset(&config, &repo, pr, dry_run, json, caps.stdout),
        Some(ReviewAction::Reprocess {
            repo,
            pr,
            dry_run,
            json,
        }) => handlers::run_review_reprocess(&config, &repo, pr, dry_run, json, caps.stdout),
        Some(ReviewAction::Remove {
            repo,
            pr,
            dry_run,
            json,
            force,
        }) => handlers::run_review_remove(&config, &repo, pr, dry_run, force, json, caps.stdout),
        Some(ReviewAction::Captures {
            repo,
            pr,
            sha,
            run_id,
            disposition,
            band,
            reason,
            limit,
            json,
        }) => handlers::run_review_captures(
            &config,
            CaptureQueryFilter {
                repo,
                pr,
                sha_prefix: sha,
                run_id,
                disposition: disposition.into(),
                band: band.into(),
                reason,
                limit,
            },
            json,
            caps.stdout,
        ),
    }
}
