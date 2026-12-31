//! `caduceus review` rendering: human list/show/captures output, the mutation
//! envelope, and the versioned JSON envelope printer.

use std::collections::BTreeMap;
use std::path::Path;

use caduceus::config::Config;
use caduceus::daemon::display;
use caduceus::error::{CaduceusError, CaduceusResult};
use caduceus::review::engine::capture::{CandidateView, CaptureQueryResult};
use caduceus::review::{Severity, Verification};
use caduceus::state::review::ReviewQueueEntry;
use caduceus::ui::format::{format_hyperlink, github_pr_url};
use caduceus::ui::layout::{
    phase_chip_strip, rail_block, section_header, wrap_hanging_ansi, Align, ColumnSpec, KvBlock,
    RichCell, RichTable,
};
use caduceus::ui::measure::visible_width;
use caduceus::ui::sanitize::neutralize_controls;
use caduceus::ui::{Glyphs, LayoutMode, StreamCaps, Theme};

use super::matchers::{display_key, short_sha};
use super::rows::{HistorySummary, ReviewRow};

/// Schema version of the `review` JSON envelope emitted by
/// `review list|show|reset|reprocess|remove --json`.
const REVIEW_CLI_SCHEMA_VERSION: &str = "review/1.0";

/// Human list renderer: tab-separated legacy text in Plain mode, Rule & Rail
/// with phase chips and clickable OSC 8 PR links in Rich mode.
pub(super) fn render_list_human(
    config: &Config,
    counts: &BTreeMap<String, u64>,
    entries: &[&ReviewQueueEntry],
    rows: &[ReviewRow],
    caps: StreamCaps,
) -> String {
    if caps.layout == LayoutMode::Plain {
        return render_list_plain(config, counts, entries, rows);
    }
    let theme = Theme::for_stream(caps);
    let glyphs = Glyphs::for_stream(caps);
    let subtitle = format!(
        "{} {} {}",
        neutralize_controls(&config.state_dir.display().to_string()),
        glyphs.dot,
        neutralize_controls(&config.state_backend)
    );
    let mut out = section_header("caduceus review list", Some(&subtitle), caps, &theme);
    let total: u64 = counts.values().sum();
    out.push_str(&format!(
        "  {} {}\n",
        theme.paint(theme.key, "entries"),
        total
    ));
    out.push_str(&format!("  {}\n", phase_chip_strip(counts, caps, &theme)));
    if rows.is_empty() {
        out.push('\n');
        out.push_str(&theme.paint(theme.neutral, "review queue: no entries"));
        return out;
    }
    out.push('\n');
    let mut table = RichTable::new(vec![
        ColumnSpec::new("key", Align::Left, 0),
        ColumnSpec::new("phase", Align::Left, 0),
        ColumnSpec::new("attempts", Align::Right, 1),
        ColumnSpec::new("gen", Align::Right, 1),
        ColumnSpec::new("verdict", Align::Left, 0),
        ColumnSpec::new("publication", Align::Left, 2),
        ColumnSpec::new("run_id", Align::Left, 3),
    ]);
    for (entry, row) in entries.iter().zip(rows) {
        let key_plain = neutralize_controls(&display_key(entry));
        let key_rendered = match github_pr_url(&config.api_base, &row.repo, row.pr) {
            Some(url) => format_hyperlink(caps, &url, &key_plain, theme.link),
            None => key_plain,
        };
        let phase_plain = neutralize_controls(&row.review_state);
        let phase_glyph = glyphs.phase_glyph(&row.review_state);
        let phase_label = if phase_glyph.is_empty() {
            phase_plain
        } else {
            format!("{phase_glyph} {phase_plain}")
        };
        let verdict_raw = row.verdict.as_deref().unwrap_or("-");
        let verdict_plain = neutralize_controls(verdict_raw);
        let verdict_glyph = glyphs.verdict_glyph(verdict_raw);
        let verdict_label = if verdict_glyph.is_empty() {
            verdict_plain.clone()
        } else {
            format!("{verdict_glyph} {verdict_plain}")
        };
        table.push_row(vec![
            RichCell::new(key_rendered),
            RichCell::new(theme.paint(theme.phase_style(&row.review_state), &phase_label)),
            RichCell::with_label(row.execution_attempts.to_string(), "attempts"),
            RichCell::with_label(row.review_generation.to_string(), "gen"),
            RichCell::new(theme.paint(theme.verdict_style(verdict_raw), &verdict_label)),
            RichCell::with_label(neutralize_controls(&row.publication_state), "publication"),
            RichCell::with_label(
                neutralize_controls(row.run_id.as_deref().unwrap_or("-")),
                "run_id",
            ),
        ]);
    }
    out.push_str(&table.render(caps, &theme));
    out
}

fn render_list_plain(
    config: &Config,
    counts: &BTreeMap<String, u64>,
    entries: &[&ReviewQueueEntry],
    rows: &[ReviewRow],
) -> String {
    let mut out = String::new();
    let total: u64 = counts.values().sum();
    out.push_str(&format!(
        "caduceus review list  (state_dir={} backend={})\n",
        neutralize_controls(&config.state_dir.display().to_string()),
        neutralize_controls(&config.state_backend)
    ));
    out.push_str(&format!("  review queue: {total} entries\n"));
    out.push_str("  phases:");
    for (label, count) in counts {
        out.push_str(&format!("  {}={count}", neutralize_controls(label)));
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
        let verdict = neutralize_controls(row.verdict.as_deref().unwrap_or("-"));
        table.push(vec![
            display::TableCell::plain(neutralize_controls(&display_key(entry))),
            display::TableCell::plain(neutralize_controls(&row.review_state)),
            display::TableCell::plain(row.execution_attempts.to_string()),
            display::TableCell::plain(row.review_generation.to_string()),
            display::TableCell::plain(verdict),
            display::TableCell::plain(neutralize_controls(&row.publication_state)),
            display::TableCell::plain(neutralize_controls(row.run_id.as_deref().unwrap_or("-"))),
        ]);
    }
    out.push_str(&display::render_table(
        display::DisplayStyle::PLAIN,
        display::FALLBACK_WIDTH,
        &headers,
        &table,
    ));
    out
}

/// Human show renderer: preserves all 17 fields plus run history.
pub(super) fn render_show_human(
    config: &Config,
    entry: &ReviewQueueEntry,
    row: &ReviewRow,
    history: &[HistorySummary],
    caps: StreamCaps,
) -> String {
    if caps.layout == LayoutMode::Plain {
        return render_show_plain(entry, row, history);
    }
    let theme = Theme::for_stream(caps);
    let glyphs = Glyphs::for_stream(caps);
    let key_plain = neutralize_controls(&display_key(entry));
    let key_rendered = match github_pr_url(&config.api_base, &row.repo, row.pr) {
        Some(url) => format_hyperlink(caps, &url, &key_plain, theme.link),
        None => theme.paint(theme.title, &key_plain),
    };
    let mut out = section_header("caduceus review show", Some(&key_plain), caps, &theme);

    let phase_style = theme.phase_style(&row.review_state);
    let phase_glyph = glyphs.phase_glyph(&row.review_state);
    let phase_text = if phase_glyph.is_empty() {
        neutralize_controls(&row.review_state)
    } else {
        format!("{phase_glyph} {}", neutralize_controls(&row.review_state))
    };
    let mut headline_lines = vec![format!(
        "{key_rendered}  {}  {} {}  {} {}",
        theme.paint(phase_style, &phase_text),
        theme.paint(theme.key, "attempts"),
        row.execution_attempts,
        theme.paint(theme.key, "gen"),
        row.review_generation,
    )];
    if let Some(ref err) = row.last_error {
        headline_lines.push(format!(
            "{} {}",
            theme.paint(theme.error, "last_error"),
            theme.paint(theme.error, &neutralize_controls(err))
        ));
    }
    if let Some(ref err) = row.last_publish_error {
        headline_lines.push(format!(
            "{} {}",
            theme.paint(theme.error, "last_publish_error"),
            theme.paint(theme.error, &neutralize_controls(err))
        ));
    }
    out.push_str(&rail_block(phase_style, &headline_lines, caps, &theme));
    out.push('\n');

    out.push_str(&theme.paint(theme.title, "Identity"));
    out.push('\n');
    let mut id_kv = KvBlock::new(2);
    id_kv.push("repo", neutralize_controls(&row.repo), None);
    id_kv.push("pr", row.pr.to_string(), None);
    id_kv.push("base_sha", neutralize_controls(&row.base_sha), None);
    id_kv.push("head_sha", neutralize_controls(&row.head_sha), None);
    id_kv.push("merge_base", neutralize_controls(&row.merge_base), None);
    out.push_str(&id_kv.render(caps, &theme));
    out.push('\n');

    out.push_str(&theme.paint(theme.title, "Run"));
    out.push('\n');
    let mut run_kv = KvBlock::new(2);
    run_kv.push(
        "phase",
        neutralize_controls(&row.review_state),
        Some(phase_style),
    );
    run_kv.push(
        "run_id",
        neutralize_controls(row.run_id.as_deref().unwrap_or("-")),
        None,
    );
    run_kv.push("generation", row.review_generation.to_string(), None);
    run_kv.push("attempts", row.execution_attempts.to_string(), None);
    let exec_status = neutralize_controls(row.execution_status.as_deref().unwrap_or("-"));
    run_kv.push(
        "execution_status",
        &exec_status,
        exec_status_style(&theme, &exec_status),
    );
    let verdict_raw = row.verdict.as_deref().unwrap_or("-");
    let verdict_plain = neutralize_controls(verdict_raw);
    let verdict_glyph = glyphs.verdict_glyph(verdict_raw);
    let verdict_text = if verdict_glyph.is_empty() {
        verdict_plain
    } else {
        format!("{verdict_glyph} {verdict_plain}")
    };
    run_kv.push(
        "verdict",
        verdict_text,
        Some(theme.verdict_style(verdict_raw)),
    );
    run_kv.push(
        "last_error",
        neutralize_controls(row.last_error.as_deref().unwrap_or("-")),
        row.last_error.as_ref().map(|_| theme.error),
    );
    run_kv.push(
        "reviewed_at",
        neutralize_controls(row.reviewed_at.as_deref().unwrap_or("-")),
        None,
    );
    out.push_str(&run_kv.render(caps, &theme));
    out.push('\n');

    out.push_str(&theme.paint(theme.title, "Publication"));
    out.push('\n');
    let mut pub_kv = KvBlock::new(2);
    pub_kv.push(
        "publication_state",
        neutralize_controls(&row.publication_state),
        None,
    );
    pub_kv.push(
        "publication_attempt_count",
        row.publication_attempt_count.to_string(),
        None,
    );
    pub_kv.push(
        "next_publication_attempt",
        neutralize_controls(row.next_publication_attempt.as_deref().unwrap_or("-")),
        None,
    );
    pub_kv.push(
        "last_publish_error",
        neutralize_controls(row.last_publish_error.as_deref().unwrap_or("-")),
        row.last_publish_error.as_ref().map(|_| theme.error),
    );
    out.push_str(&pub_kv.render(caps, &theme));
    out.push('\n');

    out.push_str(&theme.paint(
        theme.title,
        &format!("History {} {}", glyphs.dot, history.len()),
    ));
    out.push('\n');
    if history.is_empty() {
        out.push_str(&format!("  {}\n", theme.paint(theme.neutral, "(none)")));
    }
    for h in history {
        let status_raw = h.status.as_deref().unwrap_or("-");
        let status_plain = neutralize_controls(status_raw);
        let verdict_raw = h.verdict.as_deref().unwrap_or("-");
        let verdict_plain = neutralize_controls(verdict_raw);
        let verdict_glyph = glyphs.verdict_glyph(verdict_raw);
        let verdict_text = if verdict_glyph.is_empty() {
            verdict_plain
        } else {
            format!("{verdict_glyph} {verdict_plain}")
        };
        out.push_str(&format!(
            "  {} {}  {} {}  {} {}  {} / {}\n",
            theme.paint(theme.neutral, &neutralize_controls(&h.completed_at)),
            neutralize_controls(&h.run_id),
            theme.paint(theme.key, "head"),
            neutralize_controls(short_sha(&h.head_sha)),
            theme.paint(theme.key, "gen"),
            h.review_generation,
            theme.paint(
                exec_status_style(&theme, &status_plain).unwrap_or(theme.neutral),
                &status_plain
            ),
            theme.paint(theme.verdict_style(verdict_raw), &verdict_text),
        ));
        let (label, value, style) = match (&h.summary, &h.parse_error) {
            (Some(summary), _) => ("summary", neutralize_controls(summary), theme.value),
            (None, Some(err)) => ("parse_error", neutralize_controls(err), theme.error),
            (None, None) => ("summary", "-".to_string(), theme.neutral),
        };
        let detail = format!(
            "    {} {} {}",
            theme.paint(theme.neutral, glyphs.branch),
            theme.paint(theme.key, label),
            theme.paint(style, &value)
        );
        if visible_width(&detail) <= caps.width {
            out.push_str(&detail);
        } else {
            out.push_str(&wrap_hanging_ansi(&detail, caps.width, 8));
        }
        out.push('\n');
    }
    out
}

fn render_show_plain(
    entry: &ReviewQueueEntry,
    row: &ReviewRow,
    history: &[HistorySummary],
) -> String {
    let style = display::DisplayStyle::PLAIN;
    let width = display::FALLBACK_WIDTH;
    let mut out = String::new();
    out.push_str(&format!(
        "entry {}\n",
        neutralize_controls(&display_key(entry))
    ));
    display::push_labelled(
        &mut out,
        style,
        width,
        2,
        "repo",
        &neutralize_controls(&row.repo),
        None,
    );
    display::push_labelled(&mut out, style, width, 2, "pr", &row.pr.to_string(), None);
    display::push_labelled(
        &mut out,
        style,
        width,
        2,
        "base_sha",
        &neutralize_controls(&row.base_sha),
        None,
    );
    display::push_labelled(
        &mut out,
        style,
        width,
        2,
        "head_sha",
        &neutralize_controls(&row.head_sha),
        None,
    );
    display::push_labelled(
        &mut out,
        style,
        width,
        2,
        "merge_base",
        &neutralize_controls(&row.merge_base),
        None,
    );
    display::push_labelled(
        &mut out,
        style,
        width,
        2,
        "phase",
        &neutralize_controls(&row.review_state),
        None,
    );
    display::push_labelled(
        &mut out,
        style,
        width,
        2,
        "run_id",
        &neutralize_controls(row.run_id.as_deref().unwrap_or("-")),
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
        &neutralize_controls(row.execution_status.as_deref().unwrap_or("-")),
        None,
    );
    display::push_labelled(
        &mut out,
        style,
        width,
        2,
        "verdict",
        &neutralize_controls(row.verdict.as_deref().unwrap_or("-")),
        None,
    );
    display::push_labelled(
        &mut out,
        style,
        width,
        2,
        "last_error",
        &neutralize_controls(row.last_error.as_deref().unwrap_or("-")),
        None,
    );
    display::push_labelled(
        &mut out,
        style,
        width,
        2,
        "reviewed_at",
        &neutralize_controls(row.reviewed_at.as_deref().unwrap_or("-")),
        None,
    );
    display::push_labelled(
        &mut out,
        style,
        width,
        2,
        "publication_state",
        &neutralize_controls(&row.publication_state),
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
        &neutralize_controls(row.next_publication_attempt.as_deref().unwrap_or("-")),
        None,
    );
    display::push_labelled(
        &mut out,
        style,
        width,
        2,
        "last_publish_error",
        &neutralize_controls(row.last_publish_error.as_deref().unwrap_or("-")),
        None,
    );
    out.push_str("  history:\n");
    if history.is_empty() {
        out.push_str("    (none)\n");
    }
    for entry in history {
        out.push_str(&format!(
            "    {} head={} gen={} completed={}\n",
            neutralize_controls(&entry.run_id),
            neutralize_controls(short_sha(&entry.head_sha)),
            entry.review_generation,
            neutralize_controls(&entry.completed_at)
        ));
        let status = neutralize_controls(entry.status.as_deref().unwrap_or("-"));
        let history_verdict = neutralize_controls(entry.verdict.as_deref().unwrap_or("-"));
        out.push_str(&format!(
            "      status: {status}  verdict: {history_verdict}\n"
        ));
        match (&entry.summary, &entry.parse_error) {
            (Some(summary), _) => display::push_labelled(
                &mut out,
                style,
                width,
                6,
                "summary",
                &neutralize_controls(summary),
                None,
            ),
            (None, Some(err)) => display::push_labelled(
                &mut out,
                style,
                width,
                6,
                "parse_error",
                &neutralize_controls(err),
                None,
            ),
            (None, None) => display::push_labelled(&mut out, style, width, 6, "summary", "-", None),
        }
    }
    out
}

/// Human captures renderer: run/disposition summary header above an adaptive
/// candidate table.
pub(super) fn render_captures_human(
    config: &Config,
    result: &CaptureQueryResult,
    caps: StreamCaps,
) -> String {
    if caps.layout == LayoutMode::Plain {
        return render_captures_plain(config, result);
    }
    let theme = Theme::for_stream(caps);
    let safe_dir = neutralize_controls(&config.state_dir.display().to_string());
    let mut out = section_header("caduceus review captures", Some(&safe_dir), caps, &theme);
    out.push_str(&format!(
        "  {} {}/{} matched  {} {}\n",
        theme.paint(theme.key, "runs"),
        result.runs_matched,
        result.runs_scanned,
        theme.paint(theme.key, "unreadable"),
        result.unreadable_files
    ));
    let mut chips = vec![
        format!("{} matched", result.total_matched),
        theme.paint(
            if result.counts.persisted > 0 {
                theme.ok
            } else {
                theme.neutral
            },
            &format!("persisted {}", result.counts.persisted),
        ),
        theme.paint(
            if result.counts.dropped > 0 {
                theme.warn
            } else {
                theme.neutral
            },
            &format!("dropped {}", result.counts.dropped),
        ),
        theme.paint(
            if result.counts.finder_drop > 0 {
                theme.error
            } else {
                theme.neutral
            },
            &format!("finder_drop {}", result.counts.finder_drop),
        ),
        theme.paint(
            theme.neutral,
            &format!("absorbed {}", result.counts.absorbed_members),
        ),
    ];
    if result.truncated {
        chips.push(theme.paint(
            theme.warn,
            &format!(
                "(showing {} of {})",
                result.candidates.len(),
                result.total_matched
            ),
        ));
    }
    out.push_str(&format!("  {}\n", chips.join("  ")));
    if result.candidates.is_empty() {
        out.push('\n');
        out.push_str(&theme.paint(theme.neutral, "captures: no matching candidates"));
        return out;
    }
    out.push('\n');
    let mut table = RichTable::new(vec![
        ColumnSpec::new("target", Align::Left, 0),
        ColumnSpec::new("disposition", Align::Left, 0),
        ColumnSpec::new("conf", Align::Right, 0),
        ColumnSpec::new("severity", Align::Left, 1),
        ColumnSpec::new("verifier", Align::Left, 1),
        ColumnSpec::new("band", Align::Left, 2),
        ColumnSpec::new("category", Align::Left, 2),
        ColumnSpec::new("reason", Align::Left, 3),
        ColumnSpec::new("run_id", Align::Left, 4),
        ColumnSpec::new("title", Align::Left, 4),
    ]);
    for candidate in &result.candidates {
        let disp_plain = neutralize_controls(&candidate.disposition);
        let disp_rendered =
            theme.paint(theme.disposition_style(&candidate.disposition), &disp_plain);
        let conf = candidate
            .confidence
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".to_string());
        let (sev_label, sev_style) = match candidate.severity {
            Some(Severity::Blocking) => ("blocking", theme.error),
            Some(Severity::Warning) => ("warning", theme.warn),
            Some(Severity::Suggestion) => ("suggestion", theme.neutral),
            None => ("-", theme.neutral),
        };
        let (ver_label, ver_style) = match (&candidate.verifier_verdict, &candidate.verifier_error)
        {
            (Some(Verification::Confirmed), _) => ("confirmed".to_string(), theme.ok),
            (Some(Verification::Refuted), _) => ("refuted".to_string(), theme.error),
            (Some(Verification::Uncertain), _) => ("uncertain".to_string(), theme.warn),
            (None, Some(err)) => (neutralize_controls(err), theme.error),
            (None, None) => ("-".to_string(), theme.neutral),
        };
        table.push_row(vec![
            RichCell::new(neutralize_controls(&capture_target_label(candidate))),
            RichCell::new(disp_rendered),
            RichCell::new(conf),
            RichCell::with_label(theme.paint(sev_style, sev_label), "severity"),
            RichCell::with_label(theme.paint(ver_style, &ver_label), "verifier"),
            RichCell::with_label(
                neutralize_controls(candidate.band.as_deref().unwrap_or("-")),
                "band",
            ),
            RichCell::with_label(
                neutralize_controls(candidate.category.as_deref().unwrap_or("-")),
                "category",
            ),
            RichCell::with_label(neutralize_controls(&candidate.reason), "reason"),
            RichCell::with_label(neutralize_controls(&candidate.run_id), "run_id"),
            RichCell::with_label(
                neutralize_controls(&compact_title(&candidate.title)),
                "title",
            ),
        ]);
    }
    out.push_str(&table.render(caps, &theme));
    out
}

fn render_captures_plain(config: &Config, result: &CaptureQueryResult) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "caduceus review captures  (state_dir={})\n",
        neutralize_controls(&config.state_dir.display().to_string())
    ));
    out.push_str(&format!(
        "  runs: {}/{} matched  unreadable={}\n",
        result.runs_matched, result.runs_scanned, result.unreadable_files
    ));
    out.push_str(&format!(
        "  candidates: {} matched  persisted={}  dropped={}  finder_drop={}  absorbed={}",
        result.total_matched,
        result.counts.persisted,
        result.counts.dropped,
        result.counts.finder_drop,
        result.counts.absorbed_members,
    ));
    if result.truncated {
        out.push_str(&format!(
            "  (showing {} of {})",
            result.candidates.len(),
            result.total_matched
        ));
    }
    out.push('\n');
    if result.candidates.is_empty() {
        out.push_str("captures: no matching candidates");
        return out;
    }
    let headers = [
        "run_id",
        "target",
        "disposition",
        "band",
        "conf",
        "severity",
        "category",
        "verifier",
        "reason",
        "title",
    ];
    let mut table: Vec<Vec<display::TableCell>> = Vec::with_capacity(result.candidates.len());
    for candidate in &result.candidates {
        let conf = candidate
            .confidence
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".to_string());
        let severity = match candidate.severity {
            Some(Severity::Blocking) => "blocking",
            Some(Severity::Warning) => "warning",
            Some(Severity::Suggestion) => "suggestion",
            None => "-",
        };
        let verifier = match (&candidate.verifier_verdict, &candidate.verifier_error) {
            (Some(Verification::Confirmed), _) => "confirmed",
            (Some(Verification::Refuted), _) => "refuted",
            (Some(Verification::Uncertain), _) => "uncertain",
            (None, Some(err)) => err.as_str(),
            (None, None) => "-",
        };
        table.push(vec![
            display::TableCell::plain(neutralize_controls(&candidate.run_id)),
            display::TableCell::plain(neutralize_controls(&capture_target_label(candidate))),
            display::TableCell::plain(neutralize_controls(&candidate.disposition)),
            display::TableCell::plain(neutralize_controls(
                candidate.band.as_deref().unwrap_or("-"),
            )),
            display::TableCell::plain(conf),
            display::TableCell::plain(severity),
            display::TableCell::plain(neutralize_controls(
                candidate.category.as_deref().unwrap_or("-"),
            )),
            display::TableCell::plain(neutralize_controls(verifier)),
            display::TableCell::plain(neutralize_controls(&candidate.reason)),
            display::TableCell::plain(neutralize_controls(&compact_title(&candidate.title))),
        ]);
    }
    out.push_str(&display::render_table(
        display::DisplayStyle::PLAIN,
        display::FALLBACK_WIDTH,
        &headers,
        &table,
    ));
    out
}

fn capture_target_label(candidate: &CandidateView) -> String {
    let sha = short_sha(&candidate.head_sha);
    match (
        !candidate.repository.is_empty(),
        candidate.pull_request > 0,
        !sha.is_empty(),
    ) {
        (true, true, true) => format!("{}#{}@{sha}", candidate.repository, candidate.pull_request),
        (true, true, false) => format!("{}#{}", candidate.repository, candidate.pull_request),
        (true, false, _) => candidate.repository.clone(),
        (false, true, true) => format!("#{}@{sha}", candidate.pull_request),
        (false, true, false) => format!("#{}", candidate.pull_request),
        (false, false, true) => format!("@{sha}"),
        (false, false, false) => "-".to_string(),
    }
}

fn compact_title(title: &str) -> String {
    let mut chars = title.chars();
    let head: String = chars.by_ref().take(60).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

fn exec_status_style(theme: &Theme, status: &str) -> Option<anstyle::Style> {
    match status.to_ascii_lowercase().as_str() {
        "success" => Some(theme.ok),
        "failed" | "failure" | "error" => Some(theme.error),
        _ => None,
    }
}

/// Uniform mutation envelope (`review/1.0`): merge `action` + `dry_run` into
/// the outcome object so every mutation `--json` payload shares one shape.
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

/// Print a versioned JSON envelope with an optional top-level `diagnostic`.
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
