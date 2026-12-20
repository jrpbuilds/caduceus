//! `caduceus review` — review operator CLI.
//!
//! Symmetric with `caduceus queue`: bare invocation lists the queue,
//! `show` prints detail, and `reset` / `reprocess` / `remove` recover
//! terminal entries. Both JSON and SQLite backends are supported
//! (`config.state_backend`). Read paths never take the daemon lock;
//! live mutations take `daemon.lock` (except `reprocess`, which
//! mirrors queue and uses only the review exclusive lock).
//!
//! Envelope: `review/1.2` (list folds former `status` counts into the
//! payload; mutation outcomes join the family and carry a uniform
//! `action` + `dry_run` wrapper in both dry-run and live modes).

use std::collections::BTreeMap;
use std::path::Path;

use clap::Subcommand;
use serde::Serialize;

use caduceus::config::Config;
use caduceus::daemon::display;
use caduceus::error::{CaduceusError, CaduceusResult};
use caduceus::review::{
    validate_review_result_v2, ExecutionStatus, PublicationState, RepositoryId, ReviewResult,
    ReviewResultV2, ReviewResultV3, ReviewState, Verdict, REVIEW_SCHEMA_VERSION,
    REVIEW_SCHEMA_VERSION_V2, REVIEW_SCHEMA_VERSION_V3,
};
use caduceus::state::review::{ReviewHistoryRow, ReviewPhase, ReviewQueueEntry, ReviewStore};
use caduceus::DaemonLock;

/// Schema version of the `review` JSON envelope emitted by
/// `review list|show|reset|reprocess|remove --json`. Bumped to
/// `review/1.1` when list folded status counts and mutation outcomes
/// joined the envelope family; to `review/1.2` when every mutation
/// payload gained the uniform `action` + `dry_run` wrapper
/// (additive fields only).
const REVIEW_CLI_SCHEMA_VERSION: &str = "review/1.2";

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
}

/// One per-row view: the queue entry joined with its `(repo, pr)`
/// state row and, for terminal rows, the latest same-generation
/// history row's execution status and verdict (the entry's own run
/// outcome — the per-PR last verdict is only a fallback for entries
/// with no run). The same field set is rendered by
/// the human and JSON paths (`--json` only changes the rendering).
#[derive(Serialize)]
struct ReviewRow {
    repo: String,
    pr: u64,
    base_sha: String,
    head_sha: String,
    merge_base: String,
    review_state: String,
    run_id: Option<String>,
    review_generation: u64,
    execution_attempts: u32,
    execution_status: Option<String>,
    /// Entry's own run verdict (latest same-generation history row);
    /// falls back to the PR's last verdict only when the entry has
    /// no completed run.
    verdict: Option<String>,
    last_error: Option<String>,
    reviewed_at: Option<String>,
    publication_state: String,
    publication_attempt_count: u32,
    next_publication_attempt: Option<String>,
    /// Publication-terminal sentinel from `ReviewState` (e.g.
    /// `merged`, `closed_unmerged`); distinct from queue `last_error`.
    last_publish_error: Option<String>,
}

/// Defensively parsed fields of one history row's `result_json`
/// document. Old schema versions surface as raw
/// `result_json` + a `parse_error`; they are never back-migrated.
#[derive(Serialize)]
struct HistorySummary {
    run_id: String,
    head_sha: String,
    review_generation: u64,
    completed_at: String,
    status: Option<String>,
    verdict: Option<String>,
    summary: Option<String>,
    result_json: String,
    parse_error: Option<String>,
}

/// Dispatch `caduceus review [<action>]` using the same env-aware
/// config resolution the other CLI subcommands use. Bare invocation
/// (`action == None`) defaults to list.
pub fn run(action: Option<ReviewAction>) -> CaduceusResult<()> {
    let config = super::resolve_queue_config()?;
    match action {
        None => run_review_list(&config, None, false),
        Some(ReviewAction::List { repo, json }) => run_review_list(&config, repo.as_deref(), json),
        Some(ReviewAction::Show { repo, pr, json }) => run_review_show(&config, &repo, pr, json),
        Some(ReviewAction::Reset {
            repo,
            pr,
            dry_run,
            json,
        }) => run_review_reset(&config, &repo, pr, dry_run, json),
        Some(ReviewAction::Reprocess {
            repo,
            pr,
            dry_run,
            json,
        }) => run_review_reprocess(&config, &repo, pr, dry_run, json),
        Some(ReviewAction::Remove {
            repo,
            pr,
            dry_run,
            json,
            force,
        }) => run_review_remove(&config, &repo, pr, dry_run, force, json),
    }
}

/// Zero-filled phase counts over a set of entries (stable JSON shape).
fn phase_counts(entries: &[&ReviewQueueEntry]) -> BTreeMap<String, u64> {
    let mut counts: BTreeMap<String, u64> = BTreeMap::new();
    for phase in [
        ReviewPhase::Queued,
        ReviewPhase::InProgress,
        ReviewPhase::Done,
        ReviewPhase::Failed,
        ReviewPhase::Skipped,
        ReviewPhase::NeedsAttention,
    ] {
        counts.insert(phase.as_str().to_string(), 0);
    }
    for entry in entries {
        *counts.entry(entry.phase.as_str().to_string()).or_insert(0) += 1;
    }
    counts
}

/// `caduceus review` / `caduceus review list [<owner/repo>] [--json]` —
/// every review queue entry as a table, with aggregate phase counts in
/// the header (folded from the former `review status` surface). An
/// optional `owner/repo` scopes both the rows and the counts.
fn run_review_list(config: &Config, repo_filter: Option<&str>, json: bool) -> CaduceusResult<()> {
    let store = open_store(config, json)?;
    let queue = store.review_queue_snapshot()?;
    let filter = match repo_filter {
        Some(text) => Some(parse_repo(text)?),
        None => None,
    };
    let entries: Vec<&ReviewQueueEntry> = queue
        .entries
        .values()
        .filter(|entry| match &filter {
            Some(repo) => entry_matches_repo(entry, repo),
            None => true,
        })
        .collect();
    let counts = phase_counts(&entries);
    let rows = rows_for(&store, &entries)?;
    if json {
        print_review_json(
            &config.state_dir,
            serde_json::json!({ "counts": counts, "entries": rows }),
        )?;
        return Ok(());
    }
    println!("{}", render_list_human(config, &counts, &entries, &rows));
    Ok(())
}

/// `caduceus review show <owner/repo> <pr> [--json]` — full detail +
/// run history for one PR. The history rows' `result_json` documents
/// are parsed defensively (see [`parse_result_document`]).
fn run_review_show(config: &Config, repo_text: &str, pr: u64, json: bool) -> CaduceusResult<()> {
    let repo = parse_repo(repo_text)?;
    let store = open_store(config, json)?;
    let queue = store.review_queue_snapshot()?;
    let entry = queue
        .entries
        .values()
        .find(|entry| entry_matches_repo_pr(entry, &repo, pr))
        .cloned();
    let Some(entry) = entry else {
        let err = CaduceusError::Queue {
            context: "review show",
            stderr: format!("no entry for {}#{pr}", canonical_repo(&repo)),
        };
        if json {
            print_review_json_with_diagnostic(
                &config.state_dir,
                serde_json::Value::Null,
                Some("no_entry"),
            )?;
        }
        return Err(err);
    };
    let state = store.review_state(&entry.target.repository, pr)?;
    let history = store.history_for_pull_request(&entry.target.repository, pr)?;
    let row = row_for(&entry, state.as_ref(), &history);
    let history_summaries: Vec<HistorySummary> = history.iter().map(history_summary).collect();
    if json {
        print_review_json(
            &config.state_dir,
            serde_json::json!({ "entry": row, "history": history_summaries }),
        )?;
        return Ok(());
    }
    print!("{}", render_show_human(&entry, &row, &history_summaries));
    Ok(())
}

/// `caduceus review reset <owner/repo> <pr> [--dry-run] [--json]` —
/// terminal → `Queued`, same generation, publication preserved.
fn run_review_reset(
    config: &Config,
    repo_text: &str,
    pr: u64,
    dry_run: bool,
    json: bool,
) -> CaduceusResult<()> {
    let repo = parse_repo(repo_text)?;
    let store = open_store(config, json)?;
    if dry_run {
        let queue = store.review_queue_snapshot()?;
        let entry = find_unique_entry(&queue, &repo, pr, "reset")?;
        refuse_claim_for_entry(&store, entry, "reset")?;
        match entry.phase {
            ReviewPhase::Failed | ReviewPhase::Skipped | ReviewPhase::NeedsAttention => {}
            other => {
                return Err(CaduceusError::Queue {
                    context: "reset",
                    stderr: format!(
                        "refusing to reset entry {}: phase is {:?}, must be Failed, Skipped, or NeedsAttention",
                        review_queue_display_key(entry),
                        other
                    ),
                });
            }
        }
        if json {
            print_review_json(
                &config.state_dir,
                mutation_envelope(
                    "reset",
                    true,
                    serde_json::json!({
                        "key": review_queue_display_key(entry),
                        "previous_phase": entry.phase.as_str(),
                        "review_generation": entry.review_generation,
                    }),
                )?,
            )?;
            return Ok(());
        }
        println!(
            "would reset {} (phase={}, generation={})",
            review_queue_display_key(entry),
            entry.phase.as_str(),
            entry.review_generation
        );
        return Ok(());
    }
    let _daemon = acquire_daemon_lock(&config.state_dir, "reset")?;
    let outcome = store.reset_review(&repo, pr)?;
    if json {
        print_review_json(
            &config.state_dir,
            mutation_envelope("reset", false, serde_json::to_value(&outcome)?)?,
        )?;
        return Ok(());
    }
    println!(
        "reset {} to Queued (generation={})",
        outcome.key, outcome.review_generation
    );
    Ok(())
}

/// `caduceus review reprocess <owner/repo> <pr> [--dry-run] [--json]` —
/// bump generation, re-arm publication, terminal → `Queued`.
fn run_review_reprocess(
    config: &Config,
    repo_text: &str,
    pr: u64,
    dry_run: bool,
    json: bool,
) -> CaduceusResult<()> {
    let repo = parse_repo(repo_text)?;
    let store = open_store(config, json)?;
    let queue = store.review_queue_snapshot()?;
    let entry = find_unique_entry(&queue, &repo, pr, "reprocess")?;
    if entry.phase.is_active() {
        return Err(CaduceusError::Queue {
            context: "reprocess",
            stderr: format!(
                "refusing to reprocess entry {}: phase is {:?}; only terminal phases can be reprocessed",
                review_queue_display_key(entry),
                entry.phase
            ),
        });
    }
    refuse_claim_for_entry(&store, entry, "reprocess")?;
    // Dry-run prediction must match the live store rule: bump from the
    // max of entry and ReviewState generations so a drifted store cannot
    // make dry-run and live disagree.
    let state_gen = store
        .review_state(&repo, pr)?
        .map(|s| s.review_generation)
        .unwrap_or(0);
    let previous_generation = entry.review_generation.max(state_gen);
    let predicted_new = previous_generation.saturating_add(1);
    if dry_run {
        if json {
            print_review_json(
                &config.state_dir,
                mutation_envelope(
                    "reprocess",
                    true,
                    serde_json::json!({
                        "key": review_queue_display_key(entry),
                        "previous_generation": previous_generation,
                        "new_generation": predicted_new,
                    }),
                )?,
            )?;
            return Ok(());
        }
        println!(
            "reprocess {}: current generation={}, would set generation={}",
            review_queue_display_key(entry),
            previous_generation,
            predicted_new,
        );
        return Ok(());
    }
    // Mirror queue reprocess: exclusive store lock only (no daemon.lock).
    let outcome = store.reprocess_review(&repo, pr)?;
    if json {
        print_review_json(
            &config.state_dir,
            mutation_envelope("reprocess", false, serde_json::to_value(&outcome)?)?,
        )?;
        return Ok(());
    }
    println!(
        "reprocessed {}: new generation={}",
        outcome.key, outcome.new_generation
    );
    Ok(())
}

/// `caduceus review remove <owner/repo> <pr> [--dry-run] [--force] [--json]` —
/// drop queue entry/entries + ReviewState; history retained.
fn run_review_remove(
    config: &Config,
    repo_text: &str,
    pr: u64,
    dry_run: bool,
    force: bool,
    json: bool,
) -> CaduceusResult<()> {
    let repo = parse_repo(repo_text)?;
    let store = open_store(config, json)?;
    let queue = store.review_queue_snapshot()?;
    let matching: Vec<&ReviewQueueEntry> = queue
        .entries
        .values()
        .filter(|entry| entry_matches_repo_pr(entry, &repo, pr))
        .collect();
    let repo_label = canonical_repo(&repo);
    if matching.is_empty() {
        return Err(CaduceusError::Queue {
            context: "remove",
            stderr: format!("no entry for {repo_label}#{pr}"),
        });
    }
    for entry in &matching {
        if !force && entry.phase == ReviewPhase::InProgress {
            return Err(CaduceusError::Queue {
                context: "remove",
                stderr: format!(
                    "refusing to remove entry {}: phase is {:?}; use --force to override",
                    review_queue_display_key(entry),
                    entry.phase
                ),
            });
        }
        refuse_claim_for_entry(&store, entry, "remove")?;
    }
    let primary = matching[0];
    let state = store.review_state(&repo, pr)?;
    if dry_run {
        let removed_keys: Vec<String> = matching
            .iter()
            .map(|entry| review_queue_display_key(entry))
            .collect();
        if json {
            print_review_json(
                &config.state_dir,
                mutation_envelope(
                    "remove",
                    true,
                    serde_json::json!({
                        "key": format!("{repo_label}#{pr}"),
                        "phase": primary.phase.as_str(),
                        "dropped_state": state.is_some(),
                        "removed_queue_keys": removed_keys,
                    }),
                )?,
            )?;
        } else {
            println!(
                "would remove {repo_label}#{pr} (phase={}, entries={}, dropped_state={})",
                primary.phase.as_str(),
                matching.len(),
                state.is_some()
            );
        }
        return Ok(());
    }
    let _daemon = acquire_daemon_lock(&config.state_dir, "remove")?;
    let outcome = store.remove_review(&repo, pr, force)?;
    if json {
        print_review_json(
            &config.state_dir,
            mutation_envelope("remove", false, serde_json::to_value(&outcome)?)?,
        )?;
        return Ok(());
    }
    println!(
        "removed {} (dropped_state={})",
        outcome.key, outcome.dropped_state
    );
    Ok(())
}

/// Open the review store on the backend the daemon would use
/// (`config.state_backend == "sqlite"`), mirroring the daemon's
/// `src/daemon/tick/mod.rs` branch rather than the JSON-only `queue`
/// CLI. On a corrupt store the `--json` path still emits the
/// versioned envelope with `diagnostic: "corrupt_review_state"`
/// before propagating the error.
fn open_store(config: &Config, json: bool) -> CaduceusResult<ReviewStore> {
    let result = if config.state_backend == "sqlite" {
        ReviewStore::open_sqlite(&config.state_dir)
    } else {
        ReviewStore::open(&config.state_dir)
    };
    match result {
        Ok(store) => Ok(store),
        Err(err) => {
            if json {
                print_review_json_with_diagnostic(
                    &config.state_dir,
                    serde_json::Value::Null,
                    Some("corrupt_review_state"),
                )?;
            }
            Err(err)
        }
    }
}

/// Build the per-row views for the given queue entries.
fn rows_for(store: &ReviewStore, entries: &[&ReviewQueueEntry]) -> CaduceusResult<Vec<ReviewRow>> {
    entries
        .iter()
        .map(|entry| {
            let state = store.review_state(&entry.target.repository, entry.target.pull_request)?;
            let history = store
                .history_for_pull_request(&entry.target.repository, entry.target.pull_request)?;
            Ok(row_for(entry, state.as_ref(), &history))
        })
        .collect()
}

/// Join one queue entry with its state row and history.
fn row_for(
    entry: &ReviewQueueEntry,
    state: Option<&ReviewState>,
    history: &[ReviewHistoryRow],
) -> ReviewRow {
    ReviewRow {
        repo: canonical_repo(&entry.target.repository),
        pr: entry.target.pull_request,
        base_sha: entry.target.base_sha.clone(),
        head_sha: entry.target.head_sha.clone(),
        merge_base: entry.target.merge_base.clone(),
        review_state: entry.phase.as_str().to_string(),
        run_id: entry
            .last_run_id
            .clone()
            .or_else(|| state.and_then(|s| s.last_run_id.clone())),
        review_generation: entry.review_generation,
        execution_attempts: entry.attempts,
        execution_status: derive_execution_status(entry, history),
        verdict: derive_verdict(entry, history, state),
        last_error: entry.last_error.clone(),
        reviewed_at: state
            .and_then(|s| s.last_reviewed_at)
            .map(|t| t.to_rfc3339()),
        publication_state: state
            .map(|s| publication_state_label(s.publication_state).to_string())
            .unwrap_or_else(|| "pending".to_string()),
        publication_attempt_count: state.map(|s| s.publication_attempt_count).unwrap_or(0),
        next_publication_attempt: state
            .and_then(|s| s.next_publish_at)
            .map(|t| t.to_rfc3339()),
        last_publish_error: state.and_then(|s| s.last_publish_error.clone()),
    }
}

/// Execution status is a presentation field, not a stored column: it
/// is derived from the latest same-generation history row's durable
/// `ReviewResult.status` once the run completed. Active and
/// non-terminal rows (no history row for their generation) carry
/// `None`. A `failed` verdict run is still `success` here —
/// `status` describes execution, `verdict` describes the outcome
/// (the two never conflate).
fn derive_execution_status(
    entry: &ReviewQueueEntry,
    history: &[ReviewHistoryRow],
) -> Option<String> {
    latest_same_generation_row(entry, history)
        .and_then(|row| parse_result_document(&row.result_json).0)
}

/// The history row that owns this entry's outcome: the latest (append
/// order) row for the entry's own generation, or `None` while the
/// entry has no completed run. Generation matching implies head-SHA
/// matching: every admission bumps the per-PR generation (a same-SHA
/// re-review replaces the entry under a new one), and a run completes
/// under the claimed entry's own target.
fn latest_same_generation_row<'a>(
    entry: &ReviewQueueEntry,
    history: &'a [ReviewHistoryRow],
) -> Option<&'a ReviewHistoryRow> {
    history
        .iter()
        .rfind(|row| row.review_generation == entry.review_generation)
}

/// Per-entry verdict: an entry that HAS a completed run
/// shows that run's verdict — the latest same-generation history
/// row's `ReviewResult.review.verdict` — never the PR's current
/// verdict, so a superseded FAIL review no longer displays as PASS.
/// When the row's document cannot be read (old schema version,
/// malformed document, or an execution failure with no review
/// payload) the defensive-parse contract surfaces `None`;
/// the PR-level verdict is NOT substituted for a run that exists.
/// Only entries with no same-generation run (queued, in-progress)
/// fall back to the PR-level `ReviewState.last_verdict`.
fn derive_verdict(
    entry: &ReviewQueueEntry,
    history: &[ReviewHistoryRow],
    state: Option<&ReviewState>,
) -> Option<String> {
    match latest_same_generation_row(entry, history) {
        Some(row) => parse_result_document(&row.result_json).1,
        None => state
            .and_then(|s| s.last_verdict)
            .map(|v| verdict_label(v).to_string()),
    }
}

/// Render one history row's `result_json` into the defensively parsed
/// [`HistorySummary`].
fn history_summary(row: &ReviewHistoryRow) -> HistorySummary {
    let (status, verdict, summary, parse_error) = parse_result_document(&row.result_json);
    HistorySummary {
        run_id: row.review_run_id.clone(),
        head_sha: row.head_sha.clone(),
        review_generation: row.review_generation,
        completed_at: row.completed_at.to_rfc3339(),
        status,
        verdict,
        summary,
        result_json: row.result_json.clone(),
        parse_error,
    }
}

/// Parse a version-tagged `result_json` document defensively. Never
/// panics and never back-migrates: schema versions other than the
/// current one (and malformed documents) surface as
/// `(None, None, None, Some(parse_error))` with the raw document kept
/// in the caller's `result_json` field.
///
/// Returns `(status, verdict, summary, parse_error)`.
fn parse_result_document(
    json: &str,
) -> (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
) {
    let value: serde_json::Value = match serde_json::from_str(json) {
        Ok(value) => value,
        Err(err) => return (None, None, None, Some(format!("malformed document: {err}"))),
    };
    let schema_version = value.get("schema_version").and_then(|v| v.as_u64());
    match schema_version {
        Some(version) if version == REVIEW_SCHEMA_VERSION as u64 => {
            match serde_json::from_str::<ReviewResult>(json) {
                Ok(result) => {
                    let status = match result.status {
                        ExecutionStatus::Success => Some("success".to_string()),
                        ExecutionStatus::Failure => Some("failure".to_string()),
                    };
                    let (verdict, summary) = match result.review {
                        Some(review) => (
                            Some(verdict_label(review.verdict).to_string()),
                            Some(review.summary),
                        ),
                        None => (None, None),
                    };
                    (status, verdict, summary, None)
                }
                Err(err) => (
                    None,
                    None,
                    None,
                    Some(format!("schema v{version} parse: {err}")),
                ),
            }
        }
        Some(version) if version == REVIEW_SCHEMA_VERSION_V2 as u64 => {
            match serde_json::from_str::<ReviewResultV2>(json) {
                Ok(result) => {
                    // Validate before rendering (#829 G3): a v2 doc
                    // that deserialises but fails validation (e.g.
                    // success status with no review) surfaces as a
                    // parse error, never as rendered verdict/summary.
                    if let Err(err) = validate_review_result_v2(&result) {
                        return (
                            None,
                            None,
                            None,
                            Some(format!("schema v{version} validation: {err}")),
                        );
                    }
                    let status = match result.status {
                        ExecutionStatus::Success => Some("success".to_string()),
                        ExecutionStatus::Failure => Some("failure".to_string()),
                    };
                    let (verdict, summary) = match result.review {
                        Some(review) => (
                            Some(verdict_label(review.verdict).to_string()),
                            Some(review.summary),
                        ),
                        None => (None, None),
                    };
                    (status, verdict, summary, None)
                }
                Err(err) => (
                    None,
                    None,
                    None,
                    Some(format!("schema v{version} parse: {err}")),
                ),
            }
        }
        Some(version) if version == REVIEW_SCHEMA_VERSION_V3 as u64 => {
            match serde_json::from_str::<ReviewResultV3>(json) {
                Ok(result) => {
                    let status = match result.status {
                        ExecutionStatus::Success => Some("success".to_string()),
                        ExecutionStatus::Failure => Some("failure".to_string()),
                    };
                    let (verdict, summary) = match result.review {
                        Some(review) => (
                            Some(verdict_label(review.verdict).to_string()),
                            Some(review.summary),
                        ),
                        None => (None, None),
                    };
                    (status, verdict, summary, None)
                }
                Err(err) => (
                    None,
                    None,
                    None,
                    Some(format!("schema v{version} parse: {err}")),
                ),
            }
        }
        Some(version) => (
            None,
            None,
            None,
            Some(format!("unsupported schema_version {version}")),
        ),
        None => (None, None, None, Some("missing schema_version".to_string())),
    }
}

/// Stable snake_case verdict label.
fn verdict_label(verdict: Verdict) -> &'static str {
    match verdict {
        Verdict::Pass => "pass",
        Verdict::Fail => "fail",
    }
}

/// Stable snake_case publication-state label.
fn publication_state_label(state: PublicationState) -> &'static str {
    match state {
        PublicationState::Pending => "pending",
        PublicationState::Publishing => "publishing",
        PublicationState::Published => "published",
        PublicationState::FailedRetryable => "failed_retryable",
    }
}

/// Parse the `owner/repo` positional into a [`RepositoryId`]. No case
/// normalisation — matching against store rows is case-insensitive.
fn parse_repo(text: &str) -> CaduceusResult<RepositoryId> {
    let (owner, repo) = text.split_once('/').ok_or_else(|| {
        CaduceusError::Config(format!("invalid repository {text:?}: expected owner/repo"))
    })?;
    if owner.is_empty() || repo.is_empty() || repo.contains('/') {
        return Err(CaduceusError::Config(format!(
            "invalid repository {text:?}: expected owner/repo"
        )));
    }
    Ok(RepositoryId {
        owner: owner.to_string(),
        repo: repo.to_string(),
    })
}

fn entry_matches_repo(entry: &ReviewQueueEntry, repo: &RepositoryId) -> bool {
    entry
        .target
        .repository
        .owner
        .eq_ignore_ascii_case(&repo.owner)
        && entry
            .target
            .repository
            .repo
            .eq_ignore_ascii_case(&repo.repo)
}

fn entry_matches_repo_pr(entry: &ReviewQueueEntry, repo: &RepositoryId, pr: u64) -> bool {
    entry.target.pull_request == pr && entry_matches_repo(entry, repo)
}

/// Compact queue-entry display key: `owner/repo#pr@<sha12>` (the repo
/// is rendered in its canonical lowercase form so both backends agree).
fn display_key(entry: &ReviewQueueEntry) -> String {
    format!(
        "{}#{}@{}",
        canonical_repo(&entry.target.repository),
        entry.target.pull_request,
        short_sha(&entry.target.head_sha)
    )
}

/// Full canonical queue key (`owner/repo#pr@sha`) used in mutation
/// reports — matches the store map key form after lowercasing.
fn review_queue_display_key(entry: &ReviewQueueEntry) -> String {
    format!(
        "{}#{}@{}",
        canonical_repo(&entry.target.repository),
        entry.target.pull_request,
        entry.target.head_sha
    )
}

/// Read-only unique-entry lookup mirroring the store mutation guard.
fn find_unique_entry<'a>(
    queue: &'a caduceus::state::review::ReviewQueueState,
    repo: &RepositoryId,
    pr: u64,
    context: &'static str,
) -> CaduceusResult<&'a ReviewQueueEntry> {
    let matching: Vec<&ReviewQueueEntry> = queue
        .entries
        .values()
        .filter(|entry| entry_matches_repo_pr(entry, repo, pr))
        .collect();
    match matching.as_slice() {
        [] => Err(CaduceusError::Queue {
            context,
            stderr: format!("no entry for {}#{pr}", canonical_repo(repo)),
        }),
        [entry] => Ok(*entry),
        many => Err(CaduceusError::Queue {
            context,
            stderr: format!(
                "ambiguous {context} for {}#{pr}: {} queue entries ({}); remove extras or wait for a single terminal entry",
                canonical_repo(repo),
                many.len(),
                many.iter()
                    .map(|e| review_queue_display_key(e))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }),
    }
}

fn refuse_claim_for_entry(
    store: &ReviewStore,
    entry: &ReviewQueueEntry,
    context: &'static str,
) -> CaduceusResult<()> {
    let key = caduceus::state::review::review_queue_key(&entry.target);
    let digest = caduceus::state::review::review_claim_digest(&key);
    let claim_path = store.claims_dir().join(format!("{digest}.claim"));
    if claim_path.is_file() {
        return Err(CaduceusError::Queue {
            context,
            stderr: format!(
                "refusing to {context} entry {}: active claim file exists",
                review_queue_display_key(entry)
            ),
        });
    }
    Ok(())
}

fn acquire_daemon_lock(state_dir: &Path, context: &'static str) -> CaduceusResult<DaemonLock> {
    match DaemonLock::try_acquire(state_dir)? {
        Some(lock) => Ok(lock),
        None => {
            eprintln!(
                "caduceus: another tick holds {}/daemon.lock; refusing to {context}",
                state_dir.display()
            );
            Err(CaduceusError::Queue {
                context,
                stderr: format!("another tick is in progress; refusing to {context}"),
            })
        }
    }
}

/// Canonical lowercase `owner/repo` display form, matching the store's
/// lowercase identity keys and the issue queue CLI's display keys.
fn canonical_repo(repository: &RepositoryId) -> String {
    format!(
        "{}/{}",
        repository.owner.to_lowercase(),
        repository.repo.to_lowercase()
    )
}

/// First 12 characters of a SHA, or the whole string when shorter.
/// Char-boundary safe: head SHAs are validated as ≤64-byte non-empty
/// strings at the store layer (hex from git in practice), so a
/// multi-byte value must never panic the CLI.
fn short_sha(sha: &str) -> &str {
    if sha.len() > 12 && sha.is_char_boundary(12) {
        &sha[..12]
    } else {
        sha
    }
}

/// Human list renderer: aggregate phase counts (folded from the former
/// `review status` header) above the table. Tab-separated in plain
/// mode; aligned, coloured columns on an interactive terminal.
fn render_list_human(
    config: &Config,
    counts: &BTreeMap<String, u64>,
    entries: &[&ReviewQueueEntry],
    rows: &[ReviewRow],
) -> String {
    let style = display::detect_style();
    let mut out = String::new();
    let total: u64 = counts.values().sum();
    out.push_str(&format!(
        "caduceus review list  (state_dir={} backend={})\n",
        config.state_dir.display(),
        config.state_backend
    ));
    out.push_str(&format!("  review queue: {total} entries\n"));
    out.push_str("  phases:");
    for (label, count) in counts {
        let glyph = display::phase_glyph(style, label);
        let marker = if glyph.is_empty() {
            String::new()
        } else {
            format!("{glyph} ")
        };
        out.push_str(&format!(
            "  {marker}{label}={}",
            display::paint_opt(style, display::phase_color(label), &count.to_string())
        ));
    }
    out.push('\n');
    if rows.is_empty() {
        out.push_str("review queue: no entries");
        return out;
    }
    let headers = [
        "key",
        "phase",
        "attempts",
        "generation",
        "verdict",
        "publication",
        "run_id",
    ];
    let mut table: Vec<Vec<display::TableCell>> = Vec::with_capacity(rows.len());
    for (entry, row) in entries.iter().zip(rows) {
        let verdict = row.verdict.as_deref().unwrap_or("-");
        table.push(vec![
            display::TableCell::plain(display_key(entry)),
            display::TableCell::status(display::phase_color(&row.review_state), &row.review_state),
            display::TableCell::plain(row.execution_attempts.to_string()),
            display::TableCell::plain(row.review_generation.to_string()),
            display::TableCell::status(display::verdict_color(verdict), verdict),
            display::TableCell::plain(&row.publication_state),
            display::TableCell::plain(row.run_id.as_deref().unwrap_or("-")),
        ]);
    }
    out.push_str(&display::render_table(
        style,
        display::terminal_width(),
        &headers,
        &table,
    ));
    out
}

/// Human show renderer: full detail + history rows.
fn render_show_human(
    entry: &ReviewQueueEntry,
    row: &ReviewRow,
    history: &[HistorySummary],
) -> String {
    let style = display::detect_style();
    let width = display::terminal_width();
    let mut out = String::new();
    out.push_str(&format!("entry {}\n", display_key(entry)));
    display::push_labelled(&mut out, style, width, 2, "repo", &row.repo, None);
    display::push_labelled(&mut out, style, width, 2, "pr", &row.pr.to_string(), None);
    display::push_labelled(&mut out, style, width, 2, "base_sha", &row.base_sha, None);
    display::push_labelled(&mut out, style, width, 2, "head_sha", &row.head_sha, None);
    display::push_labelled(
        &mut out,
        style,
        width,
        2,
        "merge_base",
        &row.merge_base,
        None,
    );
    display::push_labelled(
        &mut out,
        style,
        width,
        2,
        "phase",
        &row.review_state,
        display::phase_color(&row.review_state),
    );
    display::push_labelled(
        &mut out,
        style,
        width,
        2,
        "run_id",
        row.run_id.as_deref().unwrap_or("-"),
        None,
    );
    display::push_labelled(
        &mut out,
        style,
        width,
        2,
        "generation",
        &row.review_generation.to_string(),
        None,
    );
    display::push_labelled(
        &mut out,
        style,
        width,
        2,
        "attempts",
        &row.execution_attempts.to_string(),
        None,
    );
    display::push_labelled(
        &mut out,
        style,
        width,
        2,
        "execution_status",
        row.execution_status.as_deref().unwrap_or("-"),
        None,
    );
    let verdict = row.verdict.as_deref().unwrap_or("-");
    display::push_labelled(
        &mut out,
        style,
        width,
        2,
        "verdict",
        &display::with_glyph(
            display::verdict_glyph(style, verdict),
            &display::paint_opt(style, display::verdict_color(verdict), verdict),
        ),
        None,
    );
    display::push_labelled(
        &mut out,
        style,
        width,
        2,
        "last_error",
        row.last_error.as_deref().unwrap_or("-"),
        row.last_error.as_ref().map(|_| display::RED),
    );
    display::push_labelled(
        &mut out,
        style,
        width,
        2,
        "reviewed_at",
        row.reviewed_at.as_deref().unwrap_or("-"),
        None,
    );
    display::push_labelled(
        &mut out,
        style,
        width,
        2,
        "publication_state",
        &row.publication_state,
        None,
    );
    display::push_labelled(
        &mut out,
        style,
        width,
        2,
        "publication_attempt_count",
        &row.publication_attempt_count.to_string(),
        None,
    );
    display::push_labelled(
        &mut out,
        style,
        width,
        2,
        "next_publication_attempt",
        row.next_publication_attempt.as_deref().unwrap_or("-"),
        None,
    );
    display::push_labelled(
        &mut out,
        style,
        width,
        2,
        "last_publish_error",
        row.last_publish_error.as_deref().unwrap_or("-"),
        row.last_publish_error.as_ref().map(|_| display::RED),
    );
    out.push_str("  history:\n");
    if history.is_empty() {
        out.push_str("    (none)\n");
    }
    for entry in history {
        out.push_str(&format!(
            "    {} head={} gen={} completed={}\n",
            entry.run_id,
            short_sha(&entry.head_sha),
            entry.review_generation,
            entry.completed_at
        ));
        let status = entry.status.as_deref().unwrap_or("-");
        let history_verdict = entry.verdict.as_deref().unwrap_or("-");
        let line = format!(
            "      status: {}  verdict: {}",
            display::paint_opt(style, verdict_color_for(status), status),
            display::with_glyph(
                display::verdict_glyph(style, history_verdict),
                &display::paint_opt(
                    style,
                    display::verdict_color(history_verdict),
                    history_verdict
                ),
            ),
        );
        display::push_row_line(&mut out, style, width, 6, &line);
        match (&entry.summary, &entry.parse_error) {
            (Some(summary), _) => {
                display::push_labelled(&mut out, style, width, 6, "summary", summary, None)
            }
            (None, Some(err)) => display::push_labelled(
                &mut out,
                style,
                width,
                6,
                "parse_error",
                err,
                Some(display::RED),
            ),
            (None, None) => display::push_labelled(&mut out, style, width, 6, "summary", "-", None),
        }
    }
    out
}

/// The execution-status word is not a verdict: `success` is healthy,
/// `failed` is not, and anything else (including `-`) is uncoloured.
fn verdict_color_for(status: &str) -> Option<&'static str> {
    match status.to_ascii_lowercase().as_str() {
        "success" => Some(display::GREEN),
        "failed" | "failure" | "error" => Some(display::RED),
        _ => None,
    }
}

/// Uniform mutation envelope (#475, `review/1.2`): merge
/// `action` + `dry_run` into the outcome object so every
/// `reset` / `reprocess` / `remove` `--json` payload — dry-run
/// or live — shares one keyable shape. Wrapper keys are
/// inserted after the outcome fields so they win any collision;
/// a non-object outcome is an error, never silently dropped.
fn mutation_envelope(
    action: &str,
    dry_run: bool,
    outcome: serde_json::Value,
) -> CaduceusResult<serde_json::Value> {
    let serde_json::Value::Object(mut envelope) = outcome else {
        return Err(CaduceusError::Other(format!(
            "mutation outcome for {action} is not a JSON object"
        )));
    };
    envelope.insert(
        "action".to_string(),
        serde_json::Value::String(action.to_string()),
    );
    envelope.insert("dry_run".to_string(), serde_json::Value::Bool(dry_run));
    Ok(serde_json::Value::Object(envelope))
}

/// Print a versioned JSON envelope to stdout.
fn print_review_json(state_dir: &Path, payload: serde_json::Value) -> CaduceusResult<()> {
    print_review_json_with_diagnostic(state_dir, payload, None)
}

/// Print a versioned JSON envelope with an optional
/// top-level `diagnostic` string, mirroring the `queue` / `status`
/// envelope convention.
fn print_review_json_with_diagnostic(
    state_dir: &Path,
    payload: serde_json::Value,
    diagnostic: Option<&str>,
) -> CaduceusResult<()> {
    let envelope = serde_json::json!({
        "app_version": env!("CARGO_PKG_VERSION"),
        "schema": REVIEW_CLI_SCHEMA_VERSION,
        "state_dir": state_dir.display().to_string(),
        "diagnostic": diagnostic,
        "payload": payload,
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&envelope).map_err(|err| {
            CaduceusError::Other(format!("serialise review JSON envelope: {err}"))
        })?
    );
    Ok(())
}
