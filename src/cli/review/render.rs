//! `caduceus review` rendering: human list/show output, the mutation
//! envelope, and the versioned JSON envelope printer.

use std::collections::BTreeMap;
use std::path::Path;

use caduceus::config::Config;
use caduceus::daemon::display;
use caduceus::error::{CaduceusError, CaduceusResult};
use caduceus::state::review::ReviewQueueEntry;

use super::matchers::{display_key, short_sha};
use super::rows::{HistorySummary, ReviewRow};

/// Schema version of the `review` JSON envelope emitted by
/// `review list|show|reset|reprocess|remove --json`. Bumped to
/// `review/1.1` when list folded status counts and mutation outcomes
/// joined the envelope family; to `review/1.2` when every mutation
/// payload gained the uniform `action` + `dry_run` wrapper
/// (additive fields only).
const REVIEW_CLI_SCHEMA_VERSION: &str = "review/1.2";

/// Human list renderer: aggregate phase counts (folded from the former
/// `review status` header) above the table. Tab-separated in plain
/// mode; aligned, coloured columns on an interactive terminal.
pub(super) fn render_list_human(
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
pub(super) fn render_show_human(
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
pub(super) fn mutation_envelope(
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
pub(super) fn print_review_json(
    state_dir: &Path,
    payload: serde_json::Value,
) -> CaduceusResult<()> {
    print_review_json_with_diagnostic(state_dir, payload, None)
}

/// Print a versioned JSON envelope with an optional
/// top-level `diagnostic` string, mirroring the `queue` / `status`
/// envelope convention.
pub(super) fn print_review_json_with_diagnostic(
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
