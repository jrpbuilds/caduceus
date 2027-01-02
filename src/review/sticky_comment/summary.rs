//! Render-time parser splitting daemon telemetry out of `review.summary`
//! and formatting the `Review details & coverage` drawer.

use crate::review::{Review, RunMeta, Verdict};

use super::text::{count_word, escape_table_cell, neutralise_model_text};

const SKIPPED_MANIFEST_MAX_BYTES: usize = 2_048;
const DRAWER_CELL_MAX_BYTES: usize = 512;

fn clamp_cell(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let mut end = max_bytes.saturating_sub(3);
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &text[..end])
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct ParsedSummary {
    pub executive_prose: String,
    pub changed_files: Option<usize>,
    pub coverage_text: Option<String>,
    pub prep_skipped: Option<String>,
    pub sampled: Option<String>,
    pub lane_stops: Option<String>,
    pub verdict_scope: Option<String>,
    pub skipped_files_lines: Vec<String>,
    pub dropped_candidates: Vec<(String, u64)>,
    pub truncated_clusters_note: Option<String>,
    pub ceiling_note: Option<String>,
}

fn is_ceiling_line(line: &str) -> bool {
    line == "Token ceiling reached." || line == "USD ceiling reached at standard rates."
}

fn peel_ceiling_line<'a>(block: &'a str, ceiling_note: &mut Option<String>) -> &'a str {
    for line in [
        "Token ceiling reached.",
        "USD ceiling reached at standard rates.",
    ] {
        if block == line {
            *ceiling_note = Some(line.to_string());
            return "";
        }
        if let Some(prefix) = block.strip_suffix(line).and_then(|s| s.strip_suffix('\n')) {
            *ceiling_note = Some(line.to_string());
            return prefix.trim_end();
        }
    }
    block
}

fn parse_counts_wall_changed_files(block: &str) -> Option<usize> {
    let rest = block.strip_prefix("**")?;
    let (_, after_bold) = rest.split_once("** across ")?;
    let (count_str, tail) = after_bold.split_once(" changed file")?;
    if !tail.starts_with("; ") && !tail.starts_with("s; ") {
        return None;
    }
    if !tail.ends_with(" skipped.") {
        return None;
    }
    count_str.parse::<usize>().ok()
}

fn parse_coverage_block(block: &str, out: &mut ParsedSummary) {
    for part in block.split(" · ") {
        let part = part.trim();
        if let Some(val) = part.strip_prefix("**Coverage:** ") {
            out.coverage_text = Some(clamp_cell(val, DRAWER_CELL_MAX_BYTES));
        } else if let Some(val) = part.strip_prefix("**Prep-skipped:** ") {
            out.prep_skipped = Some(clamp_cell(val, DRAWER_CELL_MAX_BYTES));
        } else if let Some(val) = part.strip_prefix("**Sampled (priority order):** ") {
            out.sampled = Some(clamp_cell(val, DRAWER_CELL_MAX_BYTES));
        } else if let Some(val) = part.strip_prefix("**Lane stops:** ") {
            out.lane_stops = Some(clamp_cell(val, DRAWER_CELL_MAX_BYTES));
        } else if let Some(val) = part.strip_prefix("**Verdict scope:** ") {
            out.verdict_scope = Some(clamp_cell(val, DRAWER_CELL_MAX_BYTES));
        }
    }
}

fn parse_skipped_files_block(rest: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut bytes = 0usize;
    for raw in rest.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let next_bytes = bytes + line.len() + usize::from(!lines.is_empty());
        if next_bytes > SKIPPED_MANIFEST_MAX_BYTES {
            break;
        }
        lines.push(line.to_string());
        bytes = next_bytes;
    }
    lines
}

fn parse_dropped_candidates(rest: &str) -> Vec<(String, u64)> {
    let trimmed = rest.trim();
    if trimmed.is_empty() || trimmed == "none" {
        return Vec::new();
    }
    let mut pairs = Vec::new();
    for entry in trimmed.split(" · ") {
        let entry = entry.trim();
        if let Some((reason, count_str)) = entry.rsplit_once(' ') {
            if let Ok(count) = count_str.parse::<u64>() {
                pairs.push((reason.trim().to_string(), count));
                continue;
            }
        }
        if !entry.is_empty() {
            pairs.push((entry.to_string(), 1));
        }
    }
    pairs
}

fn is_dedupe_cap_note(block: &str) -> bool {
    let Some((count_str, tail)) = block.split_once(" deduped cluster") else {
        return false;
    };
    count_str.parse::<u64>().is_ok()
        && (tail == " truncated at the dedupe cap." || tail == "s truncated at the dedupe cap.")
}

pub(super) fn parse_summary(raw_summary: &str, meta: Option<&RunMeta>) -> ParsedSummary {
    let mut summary = neutralise_model_text(
        &crate::review::engine::static_analysis::redact_all_credential_patterns(raw_summary),
    );
    // Drop wire-matched degraded paragraphs so the header alert never duplicates them.
    if let Some(bare) = meta
        .and_then(|m| m.degraded_reason.as_deref())
        .map(super::text::bare_degraded_note)
        .filter(|b| !b.is_empty())
    {
        let needle = neutralise_model_text(
            &crate::review::engine::static_analysis::redact_all_credential_patterns(
                &crate::review::engine::synth::degraded_paragraph(bare),
            ),
        );
        summary = summary.replace(&needle, "");
    }

    let mut out = ParsedSummary::default();
    let mut prose_blocks: Vec<String> = Vec::new();
    for raw_block in summary.split("\n\n") {
        let trimmed = raw_block.trim();
        if trimmed.is_empty() {
            continue;
        }
        let block = peel_ceiling_line(trimmed, &mut out.ceiling_note).trim();
        if block.is_empty() {
            continue;
        }
        if block.starts_with("**Provisional:** no verifier yet") {
            continue;
        }
        if let Some(changed) = parse_counts_wall_changed_files(block) {
            out.changed_files = Some(changed);
            continue;
        }
        if block.starts_with("**Coverage:** ") {
            parse_coverage_block(block, &mut out);
            continue;
        }
        if let Some(rest) = block.strip_prefix("**Skipped files:**") {
            out.skipped_files_lines
                .extend(parse_skipped_files_block(rest));
            continue;
        }
        if let Some(rest) = block.strip_prefix("**Dropped candidates:** ") {
            out.dropped_candidates = parse_dropped_candidates(rest);
            continue;
        }
        if is_dedupe_cap_note(block) {
            out.truncated_clusters_note = Some(block.to_string());
            continue;
        }
        if is_ceiling_line(block) {
            out.ceiling_note = Some(block.to_string());
            continue;
        }
        prose_blocks.push(block.to_string());
    }
    out.executive_prose = prose_blocks.join("\n\n");
    out
}

pub(super) fn human_lane_name(raw: &str) -> String {
    match raw {
        "core/correctness" => return "Correctness".to_string(),
        "core/security" => return "Security".to_string(),
        "core/performance" => return "Performance".to_string(),
        _ => {}
    }
    let after_pack = raw.split_once('/').map_or(raw, |(_, tail)| tail);
    let bare = if after_pack.trim().is_empty() {
        raw
    } else {
        after_pack
    };
    let spaced = bare.replace(['_', '-'], " ").replace('\u{2014}', "-");
    capitalize_first(spaced.trim())
}

pub(super) fn human_stop_reason(raw: &str) -> String {
    match raw {
        "context_window" => "context limit reached".to_string(),
        "tokens" => "token budget reached".to_string(),
        "pool" => "shared token budget reached".to_string(),
        "calls" => "tool call limit reached".to_string(),
        "rounds" => "step limit reached".to_string(),
        "tool_bytes" => "file read limit reached".to_string(),
        "deadline" => "time limit reached".to_string(),
        "decode" => "malformed model response".to_string(),
        "no_progress_strikes" | "no_progress_occurrence" | "no_progress_stagnation" => {
            "stopped repeating checks".to_string()
        }
        "failed" | "terminal" | "worker" => "check failed".to_string(),
        "skipped" | "skipped_token_ceiling" => "skipped due to budget".to_string(),
        "skipped_deadline" => "skipped due to time limit".to_string(),
        "infrastructure" => "check unavailable".to_string(),
        other => other.replace(['_', '-'], " ").replace('\u{2014}', "-"),
    }
}

fn human_partial_scope(reason: &str) -> String {
    match reason.trim() {
        "token ceiling" => "Partial - review token budget reached".to_string(),
        "no finder lane ran" => "Partial - no review checks ran".to_string(),
        "lane budget stop" => "Partial - a check hit its budget limit".to_string(),
        "lane did not converge" => "Partial - a check stopped before finishing".to_string(),
        "lane unavailable" => "Partial - a check was unavailable".to_string(),
        "sampled files unexamined" => {
            "Partial - prioritized files were not all reached".to_string()
        }
        "unexamined files remain" => "Partial - some changed files were not reached".to_string(),
        other => format!(
            "Partial - {}",
            escape_table_cell(other).replace('\u{2014}', "-")
        ),
    }
}

fn format_lane_stops(meta: Option<&RunMeta>, parsed: &ParsedSummary) -> Option<String> {
    let failures = meta.map(|m| m.lane_failures.as_slice()).unwrap_or(&[]);
    let raw = parsed.lane_stops.as_deref().map(str::trim);
    if let Some(text) = raw.filter(|t| !t.is_empty() && *t != "none") {
        // `lane unavailable` names no lane; the structured failures (when
        // present) carry the detail, otherwise say so plainly.
        if text == "lane unavailable" && failures.is_empty() {
            return Some("Check unavailable".to_string());
        }
        if text != "lane unavailable" {
            let mut parts: Vec<String> = Vec::new();
            for item in text.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                if let Some((lane, rest)) = item.split_once(" (") {
                    if let Some(reason) = rest.strip_suffix(')') {
                        parts.push(format!(
                            "{} ({})",
                            human_lane_name(lane.trim()),
                            human_stop_reason(reason.trim())
                        ));
                        continue;
                    }
                }
                if let Some((lane, reason)) = item.split_once(' ') {
                    parts.push(format!(
                        "{} ({})",
                        human_lane_name(lane.trim()),
                        human_stop_reason(reason.trim())
                    ));
                } else {
                    parts.push(human_stop_reason(item));
                }
            }
            if !parts.is_empty() {
                return Some(parts.join(", "));
            }
        }
    }
    if failures.is_empty() {
        return None;
    }
    Some(
        failures
            .iter()
            .map(|f| {
                format!(
                    "{} ({})",
                    escape_table_cell(&human_lane_name(&f.lane)),
                    escape_table_cell(&human_stop_reason(&f.class))
                )
            })
            .collect::<Vec<_>>()
            .join(", "),
    )
}

fn human_drop_reason_counted(raw: &str, count: u64) -> String {
    if count != 1 {
        match raw {
            "dedupe_absorbed" => return "duplicates merged".to_string(),
            "test_fixture_secret_allowlisted" => return "test fixtures ignored".to_string(),
            "invalid_candidate" => return "invalid candidates".to_string(),
            _ => {}
        }
    }
    human_drop_reason(raw)
}

pub(super) fn human_drop_reason(raw: &str) -> String {
    match raw {
        "refuted" => "dismissed on re-check".to_string(),
        "below_drop_band" => "low confidence".to_string(),
        "off_lane_category" => "out of scope".to_string(),
        "invalid_candidate" => "invalid candidate".to_string(),
        "unresolved_evidence" => "unresolved evidence".to_string(),
        "voice_rejected" => "filtered by policy".to_string(),
        "over_cap" => "over per-lane cap".to_string(),
        "dedupe_absorbed" => "duplicate merged".to_string(),
        "dedupe_cap_100" => "over finding cap".to_string(),
        "test_fixture_secret_allowlisted" => "test fixture ignored".to_string(),
        "legacy_excluded" => "legacy excluded".to_string(),
        "static_exempt" => "static exempt".to_string(),
        "static_path_guard" => "static path guard".to_string(),
        "gate_off" => "verifier gate off".to_string(),
        "verifier_error" => "verifier error".to_string(),
        "band_downgrade" => "downgraded by confidence band".to_string(),
        "band_hold" => "held by confidence band".to_string(),
        "suggestion_band_hold" => "suggestion held by confidence band".to_string(),
        "evidence_missing" => "missing evidence".to_string(),
        "category_mismatch" => "category mismatch".to_string(),
        other => other.replace(['_', '-'], " ").replace('\u{2014}', "-"),
    }
}

pub(super) fn human_skip_reason(raw: &str) -> String {
    match raw {
        "oversized_diff" | "secret_file" | "too_many_files" | "unknown_status" => {
            raw.replace('_', " ")
        }
        other => other.to_string(),
    }
}

fn plural_skip_reason(reason: &str, count: u64) -> String {
    let label = human_skip_reason(reason);
    if count == 1 {
        return label;
    }
    match label.as_str() {
        "lockfile" => "lockfiles".to_string(),
        "secret file" => "secret files".to_string(),
        "oversized diff" => "oversized diffs".to_string(),
        _ => label,
    }
}

fn format_prep_skipped(raw: &str) -> String {
    let rendered = raw.split_once(" (").and_then(|(total, rest)| {
        rest.strip_suffix(')').map(|inner| {
            let parts: Vec<String> = inner
                .split(", ")
                .map(|entry| {
                    let entry = entry.trim();
                    match entry.rsplit_once(' ') {
                        Some((reason, count)) => match count.parse::<u64>() {
                            Ok(n) => format!("{count} {}", plural_skip_reason(reason, n)),
                            Err(_) => format!("{count} {}", human_skip_reason(reason)),
                        },
                        None => human_skip_reason(entry),
                    }
                })
                .collect();
            format!("{total} ({})", parts.join(", "))
        })
    });
    sanitize_cell_punct(&escape_table_cell(rendered.as_deref().unwrap_or(raw)))
}

fn format_skipped_file_bullet(line: &str) -> String {
    if let Some(rest) = line.strip_prefix("- ") {
        if let Some((path, reason_tail)) = rest.rsplit_once(" (") {
            if let Some(reason) = reason_tail.strip_suffix(')') {
                let safe_path = path.replace('`', "'");
                return format!("- `{safe_path}` ({})", human_skip_reason(reason));
            }
        }
        return format!("- {}", rest.replace(['\n', '\r'], " "));
    }
    if line.starts_with("... ") || line.starts_with("… ") {
        return format!("- {line}");
    }
    line.to_string()
}

pub(super) fn subtitle_diffs_clause(
    meta: Option<&RunMeta>,
    parsed: &ParsedSummary,
) -> Option<String> {
    if let Some(cov) = meta.and_then(|m| m.coverage.as_ref()) {
        if cov.reviewable == 0 {
            return Some("0 reviewable files".to_string());
        }
        return Some(format!(
            "{} of {} {} reviewed",
            cov.diffs_seen,
            cov.reviewable,
            count_word(cov.reviewable, "diff", "diffs")
        ));
    }
    parsed.coverage_text.as_deref().map(|text| {
        text.split_once(" (")
            .map_or(text, |(lead, _)| lead)
            .to_string()
    })
}

pub(super) fn default_clean_pass_prose(
    review: &Review,
    meta: Option<&RunMeta>,
    parsed: &ParsedSummary,
) -> Option<String> {
    if !parsed.executive_prose.is_empty()
        || !review.findings.is_empty()
        || review.verdict != Verdict::Pass
    {
        return None;
    }
    let cov = meta.and_then(|m| m.coverage.as_ref());
    if cov.is_some_and(|c| c.reviewable == 0) || parsed.changed_files == Some(0) {
        return Some("No reviewable files changed in this revision.".to_string());
    }
    if let Some(cov) = cov.filter(|c| c.unseen > 0) {
        return Some(format!(
            "No blocking issues, warnings, or suggestions found in the {} reviewed {} \
             ({} changed {} {} not examined).",
            cov.diffs_seen,
            count_word(cov.diffs_seen, "diff", "diffs"),
            cov.unseen,
            count_word(cov.unseen, "file", "files"),
            count_word(cov.unseen, "was", "were"),
        ));
    }
    if meta.and_then(|m| m.degraded_reason.as_ref()).is_some() {
        return Some(
            "No blocking issues, warnings, or suggestions found before the review reached its limit."
                .to_string(),
        );
    }
    let is_partial = cov.and_then(|c| c.partial_reason.as_ref()).is_some()
        || parsed
            .verdict_scope
            .as_deref()
            .is_some_and(|s| s.to_ascii_lowercase().starts_with("partial"));
    if is_partial {
        return Some(
            "No blocking issues, warnings, or suggestions found in the reviewed diffs \
             (unexamined files remain)."
                .to_string(),
        );
    }
    let file_count = cov.map(|c| c.reviewable).or(parsed.changed_files);
    Some(match file_count {
        Some(n) => format!(
            "No blocking issues, warnings, or suggestions found across the {n} changed {}.",
            count_word(n, "file", "files")
        ),
        None => "No blocking issues, warnings, or suggestions found.".to_string(),
    })
}

fn capitalize_first(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => {
            let mut out = first.to_uppercase().collect::<String>();
            out.push_str(chars.as_str());
            out
        }
        None => String::new(),
    }
}

fn sanitize_cell_punct(text: &str) -> String {
    // Pipe parity: a `|` splits a GFM cell unless preceded by an odd
    // run of backslashes. Already-escaped pipes stay untouched; an
    // even run gains one backslash so the pipe becomes escaped.
    let mut out = String::with_capacity(text.len());
    let mut odd_backslashes = false;
    for ch in text.chars() {
        match ch {
            '\u{2014}' => out.push('-'),
            '`' => out.push('\''),
            '|' if !odd_backslashes => out.push_str("\\|"),
            '\n' | '\r' => out.push(' '),
            _ => out.push(ch),
        }
        odd_backslashes = if ch == '\\' { !odd_backslashes } else { false };
    }
    out
}

pub(super) fn render_details_drawer(
    meta: Option<&RunMeta>,
    parsed: &ParsedSummary,
    severity_verdict: bool,
) -> Option<String> {
    let mut rows: Vec<(&'static str, String)> = Vec::new();
    let cov = meta.and_then(|m| m.coverage.as_ref());

    if let Some(cov) = cov {
        let text = if cov.reviewable == 0 {
            "0 changed files".to_string()
        } else {
            let mut text = format!(
                "{} of {} changed {}",
                cov.diffs_seen,
                cov.reviewable,
                count_word(cov.reviewable, "file", "files"),
            );
            match (cov.examined_paths > 0, cov.unseen > 0) {
                (true, true) => text.push_str(&format!(
                    " ({} {} read in total, {} not reached)",
                    cov.examined_paths,
                    count_word(cov.examined_paths, "file", "files"),
                    cov.unseen
                )),
                (true, false) => text.push_str(&format!(
                    " ({} {} read in total)",
                    cov.examined_paths,
                    count_word(cov.examined_paths, "file", "files"),
                )),
                (false, true) => text.push_str(&format!(" ({} not reached)", cov.unseen)),
                (false, false) => {}
            }
            text
        };
        rows.push(("Files checked", text));
    } else if let Some(text) = &parsed.coverage_text {
        rows.push(("Files checked", sanitize_cell_punct(text)));
    }

    if let Some(sampled) = &parsed.sampled {
        rows.push(("Sampled", sanitize_cell_punct(sampled)));
    }
    if let Some(stopped) = format_lane_stops(meta, parsed) {
        rows.push((
            "Stopped early",
            clamp_cell(&sanitize_cell_punct(&stopped), DRAWER_CELL_MAX_BYTES),
        ));
    }

    if let Some(cov) = cov {
        let scope = if cov.reviewable == 0 {
            "Skipped - no reviewable files changed".to_string()
        } else if let Some(reason) = &cov.partial_reason {
            human_partial_scope(reason)
        } else {
            "Complete - all changed files reviewed".to_string()
        };
        rows.push(("Completion", scope));
    } else if let Some(scope) = &parsed.verdict_scope {
        let scope = match scope.trim() {
            "skipped (no reviewable files)" => "Skipped - no reviewable files changed".to_string(),
            "clean over the examined set" => "Complete - all changed files reviewed".to_string(),
            other => match other
                .strip_prefix("partial (")
                .and_then(|inner| inner.strip_suffix(')'))
            {
                Some(inner) => human_partial_scope(inner),
                None => capitalize_first(&sanitize_cell_punct(other)),
            },
        };
        rows.push(("Completion", scope));
    }

    if let Some(prep_skipped) = &parsed.prep_skipped {
        rows.push((
            "Skipped files",
            clamp_cell(&format_prep_skipped(prep_skipped), DRAWER_CELL_MAX_BYTES),
        ));
    }
    if !parsed.dropped_candidates.is_empty() {
        let text = parsed
            .dropped_candidates
            .iter()
            .map(|(reason, count)| format!("{count} {}", human_drop_reason_counted(reason, *count)))
            .collect::<Vec<_>>()
            .join(", ");
        rows.push((
            "Filtered out",
            clamp_cell(&sanitize_cell_punct(&text), DRAWER_CELL_MAX_BYTES),
        ));
    }
    if let Some(note) = &parsed.truncated_clusters_note {
        rows.push((
            "Dedupe cap",
            clamp_cell(&sanitize_cell_punct(note), DRAWER_CELL_MAX_BYTES),
        ));
    }
    if let Some(ceiling) = &parsed.ceiling_note {
        rows.push((
            "Budget ceiling",
            clamp_cell(&sanitize_cell_punct(ceiling), DRAWER_CELL_MAX_BYTES),
        ));
    }

    if rows.is_empty() && parsed.skipped_files_lines.is_empty() && !severity_verdict {
        return None;
    }

    let mut out = String::new();
    out.push_str("<details>\n<summary>Review details & coverage</summary>\n\n");
    if !rows.is_empty() {
        out.push_str("| Metric | Value |\n| --- | --- |\n");
        for (metric, value) in rows {
            out.push_str(&format!(
                "| {metric} | {} |\n",
                clamp_cell(&value, DRAWER_CELL_MAX_BYTES)
            ));
        }
        out.push('\n');
    }
    if !parsed.skipped_files_lines.is_empty() {
        out.push_str("**Skipped files**\n");
        for line in &parsed.skipped_files_lines {
            out.push_str(&format_skipped_file_bullet(line));
            out.push('\n');
        }
        out.push('\n');
    }
    if severity_verdict {
        out.push_str(
            "_Verdict is driven by severity (blocking findings fail the review); \
             confidence scores are informational._\n\n",
        );
    }
    out.push_str("</details>\n\n");
    Some(out)
}
