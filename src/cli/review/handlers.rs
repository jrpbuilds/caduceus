//! `caduceus review` command handlers (list/show/reset/reprocess/remove).

use std::collections::BTreeMap;

use caduceus::config::Config;
use caduceus::error::{CaduceusError, CaduceusResult};
use caduceus::review::engine::capture::{query_captures, CaptureQueryFilter};
use caduceus::state::review::{ReviewPhase, ReviewQueueEntry, ReviewStore};
use caduceus::ui::sanitize::neutralize_controls;
use caduceus::ui::{layout, Glyphs, LayoutMode, StreamCaps, Theme};

use super::matchers::{
    acquire_daemon_lock, canonical_repo, entry_matches_repo, entry_matches_repo_pr,
    find_unique_entry, parse_repo, refuse_claim_for_entry, review_queue_display_key,
};
use super::render::{
    mutation_envelope, print_review_json, print_review_json_with_diagnostic, render_captures_human,
    render_list_human, render_show_human,
};
use super::rows::{history_summary, row_for, rows_for, HistorySummary};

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
pub(super) fn run_review_list(
    config: &Config,
    repo_filter: Option<&str>,
    json: bool,
    caps: StreamCaps,
) -> CaduceusResult<()> {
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
    println!(
        "{}",
        render_list_human(config, &counts, &entries, &rows, caps)
    );
    Ok(())
}

/// `caduceus review show <owner/repo> <pr> [--json]` — full detail +
/// run history for one PR. The history rows' `result_json` documents
/// are parsed defensively (see [`super::rows::parse_result_document`]).
pub(super) fn run_review_show(
    config: &Config,
    repo_text: &str,
    pr: u64,
    json: bool,
    caps: StreamCaps,
) -> CaduceusResult<()> {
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
    print!(
        "{}",
        render_show_human(config, &entry, &row, &history_summaries, caps)
    );
    Ok(())
}

/// `caduceus review reset <owner/repo> <pr> [--dry-run] [--json]` —
/// terminal → `Queued`, same generation, publication preserved.
pub(super) fn run_review_reset(
    config: &Config,
    repo_text: &str,
    pr: u64,
    dry_run: bool,
    json: bool,
    caps: StreamCaps,
) -> CaduceusResult<()> {
    let repo = parse_repo(repo_text)?;
    let store = open_store(config, json)?;
    let theme = Theme::for_stream(caps);
    let glyphs = Glyphs::for_stream(caps);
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
        let key = neutralize_controls(&review_queue_display_key(entry));
        if caps.layout == LayoutMode::Rich {
            print!(
                "{}",
                layout::dry_run_callout(
                    "review reset",
                    &[format!(
                        "{key}  {} {} queued  (generation {})",
                        entry.phase.as_str(),
                        glyphs.arrow,
                        entry.review_generation
                    )],
                    caps,
                    &theme,
                )
            );
        } else {
            println!(
                "would reset {} (phase={}, generation={})",
                key,
                entry.phase.as_str(),
                entry.review_generation
            );
        }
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
    let key = neutralize_controls(&outcome.key);
    if caps.layout == LayoutMode::Rich {
        println!(
            "{} reset {key} {} Queued (generation={})",
            theme.paint(theme.ok, glyphs.ok),
            glyphs.arrow,
            outcome.review_generation
        );
    } else {
        println!(
            "reset {key} to Queued (generation={})",
            outcome.review_generation
        );
    }
    Ok(())
}

/// `caduceus review reprocess <owner/repo> <pr> [--dry-run] [--json]` —
/// bump generation, re-arm publication, terminal → `Queued`.
pub(super) fn run_review_reprocess(
    config: &Config,
    repo_text: &str,
    pr: u64,
    dry_run: bool,
    json: bool,
    caps: StreamCaps,
) -> CaduceusResult<()> {
    let repo = parse_repo(repo_text)?;
    let store = open_store(config, json)?;
    let theme = Theme::for_stream(caps);
    let glyphs = Glyphs::for_stream(caps);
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
        let key = neutralize_controls(&review_queue_display_key(entry));
        if caps.layout == LayoutMode::Rich {
            print!(
                "{}",
                layout::dry_run_callout(
                    "review reprocess",
                    &[format!(
                        "{key}  generation {previous_generation} {} {predicted_new}",
                        glyphs.arrow
                    )],
                    caps,
                    &theme,
                )
            );
        } else {
            println!(
                "reprocess {key}: current generation={previous_generation}, would set generation={predicted_new}"
            );
        }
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
    let key = neutralize_controls(&outcome.key);
    if caps.layout == LayoutMode::Rich {
        println!(
            "{} reprocessed {key} (generation={})",
            theme.paint(theme.ok, glyphs.ok),
            outcome.new_generation
        );
    } else {
        println!(
            "reprocessed {key}: new generation={}",
            outcome.new_generation
        );
    }
    Ok(())
}

/// `caduceus review remove <owner/repo> <pr> [--dry-run] [--force] [--json]` —
/// drop queue entry/entries + ReviewState; history retained.
pub(super) fn run_review_remove(
    config: &Config,
    repo_text: &str,
    pr: u64,
    dry_run: bool,
    force: bool,
    json: bool,
    caps: StreamCaps,
) -> CaduceusResult<()> {
    let repo = parse_repo(repo_text)?;
    let store = open_store(config, json)?;
    let theme = Theme::for_stream(caps);
    let glyphs = Glyphs::for_stream(caps);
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
        } else if caps.layout == LayoutMode::Rich {
            let safe_repo = neutralize_controls(&repo_label);
            print!(
                "{}",
                layout::dry_run_callout(
                    "review remove",
                    &[format!(
                        "{safe_repo}#{pr}  {} {} removed  (entries={}, dropped_state={})",
                        primary.phase.as_str(),
                        glyphs.arrow,
                        matching.len(),
                        state.is_some()
                    )],
                    caps,
                    &theme,
                )
            );
        } else {
            println!(
                "would remove {}#{pr} (phase={}, entries={}, dropped_state={})",
                neutralize_controls(&repo_label),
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
    let key = neutralize_controls(&outcome.key);
    if caps.layout == LayoutMode::Rich {
        println!(
            "{} removed {key} (dropped_state={})",
            theme.paint(theme.ok, glyphs.ok),
            outcome.dropped_state
        );
    } else {
        println!("removed {key} (dropped_state={})", outcome.dropped_state);
    }
    Ok(())
}

/// `caduceus review captures [filters...] [--json]` — read-only query
/// over persisted `<state_dir>/capture/run-*.json` records. Never
/// takes the daemon lock.
pub(super) fn run_review_captures(
    config: &Config,
    mut filter: CaptureQueryFilter,
    json: bool,
    caps: StreamCaps,
) -> CaduceusResult<()> {
    if let Some(repo_text) = filter.repo.as_deref() {
        let parsed = parse_repo(repo_text)?;
        filter.repo = Some(canonical_repo(&parsed));
    }
    let result = query_captures(&config.state_dir, &filter);
    if json {
        print_review_json(&config.state_dir, serde_json::to_value(&result)?)?;
        return Ok(());
    }
    println!("{}", render_captures_human(config, &result, caps));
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
