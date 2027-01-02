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

pub(super) fn human_drop_reason(raw: &str) -> String {
    match raw {
        "refuted" => "refuted by verifier".to_string(),
        "below_drop_band" => "below confidence threshold".to_string(),
        "off_lane_category" => "outside lane scope".to_string(),
        "invalid_candidate" => "invalid candidate".to_string(),
        "unresolved_evidence" => "unresolved evidence".to_string(),
        "voice_rejected" => "rejected by voice filter".to_string(),
        "over_cap" => "over per-lane cap".to_string(),
        "dedupe_absorbed" => "merged as duplicate".to_string(),
        "dedupe_cap_100" => "over dedupe cap".to_string(),
        "test_fixture_secret_allowlisted" => "allowlisted test/fixture secret".to_string(),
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
        other => other.replace('_', " "),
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

fn format_prep_skipped(raw: &str) -> String {
    let Some((total, rest)) = raw.split_once(" (") else {
        return escape_table_cell(raw);
    };
    let Some(inner) = rest.strip_suffix(')') else {
        return escape_table_cell(raw);
    };
    let parts: Vec<String> = inner
        .split(", ")
        .map(|entry| {
            let entry = entry.trim();
            if let Some((reason, count)) = entry.rsplit_once(' ') {
                format!("{} {count}", human_skip_reason(reason))
            } else {
                human_skip_reason(entry)
            }
        })
        .collect();
    format!("{total} ({})", parts.join(", "))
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
    text.replace('`', "'")
        .replace('|', "\\|")
        .replace(['\n', '\r'], " ")
}

pub(super) fn render_details_drawer(
    meta: Option<&RunMeta>,
    parsed: &ParsedSummary,
    severity_verdict: bool,
) -> Option<String> {
    let mut rows: Vec<(&'static str, String)> = Vec::new();
    let cov = meta.and_then(|m| m.coverage.as_ref());

    if let Some(cov) = cov {
        let mut text = format!(
            "{} of {} {} reviewed ({} changed {} read via tools, {} {} read)",
            cov.diffs_seen,
            cov.reviewable,
            count_word(cov.reviewable, "diff", "diffs"),
            cov.deep_read_reviewable,
            count_word(cov.deep_read_reviewable, "file", "files"),
            cov.examined_paths,
            count_word(cov.examined_paths, "path", "paths"),
        );
        if cov.unseen > 0 {
            text.push_str(&format!(", {} unseen", cov.unseen));
        }
        rows.push(("Coverage", text));
    } else if let Some(text) = &parsed.coverage_text {
        rows.push(("Coverage", sanitize_cell_punct(text)));
    }

    if let Some(sampled) = &parsed.sampled {
        rows.push(("Sampled", sanitize_cell_punct(sampled)));
    }
    if let Some(lane_stops) = &parsed.lane_stops {
        rows.push(("Lane stops", sanitize_cell_punct(lane_stops)));
    }

    if let Some(cov) = cov {
        let scope = if cov.reviewable == 0 {
            "Skipped (no reviewable files)".to_string()
        } else if let Some(reason) = &cov.partial_reason {
            format!("Partial ({})", escape_table_cell(reason))
        } else {
            "Clean over the examined set".to_string()
        };
        rows.push(("Review scope", scope));
    } else if let Some(scope) = &parsed.verdict_scope {
        rows.push((
            "Review scope",
            capitalize_first(&sanitize_cell_punct(scope)),
        ));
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
            .map(|(reason, count)| format!("{count} {}", human_drop_reason(reason)))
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
