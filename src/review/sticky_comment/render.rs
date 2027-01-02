//! Canonical v3 sticky-comment renderer.

use crate::infra::config::PublicationMode;
use crate::review::engine::capture::GATE_SIGNAL_SEVERITY_VERDICT;
use crate::review::{Finding, Review, RunMeta, Severity, Verdict};

use super::marker::marker_for_generation;
use super::summary::{
    default_clean_pass_prose, human_lane_name, human_stop_reason, parse_summary,
    render_details_drawer, subtitle_diffs_clause,
};
use super::text::{
    bare_degraded_note, count_word, escape_table_cell, findings_in_severity_order, format_duration,
    human_degraded_note, neutralise_model_text, render_drawer_finding_item, render_primary_card,
    stage_token_cell, token_summary, CardRenderContext,
};

/// Hard cap matching GitHub's 65,536-byte comment limit.
pub const STICKY_COMMENT_MAX_BYTES: usize = 65_536;

const CARD_SEP: &str = "---\n\n";
const TRUNCATION_NOTICE: &str =
    "_Additional findings truncated to fit the comment size limit._\n\n";
const COLLAPSED_CLOSE: &str = "</details>\n\n";
// Worst case at the 100-finding cap is 82 bytes.
const COLLAPSED_NOTE_RESERVE: usize = 96;

fn is_severity_verdict(meta: Option<&RunMeta>) -> bool {
    meta.and_then(|meta| meta.gate_mode.as_deref()) == Some(GATE_SIGNAL_SEVERITY_VERDICT)
}

fn sticky_verdict_heading(review: &Review, meta: Option<&RunMeta>) -> String {
    if review.verdict == Verdict::Fail
        || review
            .findings
            .iter()
            .any(|finding| finding.severity == Severity::Blocking)
    {
        return "## ❌ Auto review: FAIL".to_string();
    }
    let Some(meta) = meta else {
        return "## ✅ Auto review: PASS".to_string();
    };
    if meta.degraded_reason.is_some() {
        return "## ⚠️ Auto review: Incomplete".to_string();
    }
    if crate::review::check_outcome::scope_zero(review, meta) {
        return "## ⏭️ Auto review: SKIPPED".to_string();
    }
    if crate::review::check_outcome::genuine_partial_scope(review, meta) {
        return "## ⚠️ Auto review: PASS (partial coverage)".to_string();
    }
    "## ✅ Auto review: PASS".to_string()
}

fn renders_update_banner(mode: PublicationMode) -> bool {
    matches!(
        mode,
        PublicationMode::Update | PublicationMode::UpdateNotifyOnChange
    )
}

fn push_char_bounded(out: &mut String, text: &str, max_bytes: usize) {
    if text.len() <= max_bytes {
        out.push_str(text);
        return;
    }
    let mut keep = max_bytes;
    while keep > 0 && !text.is_char_boundary(keep) {
        keep -= 1;
    }
    out.push_str(&text[..keep]);
}

fn normalise_prose_em_dashes(text: &str) -> String {
    if !text.contains('\u{2014}') {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut fence: Option<(u8, usize)> = None;
    for line in text.split_inclusive('\n') {
        let content = line.strip_suffix('\n').unwrap_or(line);
        let content = content.strip_suffix('\r').unwrap_or(content);
        let trimmed = content.trim_start();
        if let Some((marker, min_len)) = fence {
            out.push_str(line);
            let run = trimmed.bytes().take_while(|&b| b == marker).count();
            if run >= min_len && trimmed[run..].trim().is_empty() {
                fence = None;
            }
            continue;
        }
        if let Some(marker @ (b'`' | b'~')) = trimmed.as_bytes().first().copied() {
            let run = trimmed.bytes().take_while(|&b| b == marker).count();
            if run >= 3 && !(marker == b'`' && trimmed[run..].contains('`')) {
                fence = Some((marker, run));
                out.push_str(line);
                continue;
            }
        }
        out.push_str(&line.replace('\u{2014}', "-"));
    }
    out
}

fn short_sha(sha: &str) -> &str {
    if sha.len() > 12 && sha.is_char_boundary(12) {
        &sha[..12]
    } else {
        sha
    }
}

/// Inputs to [`render_sticky_comment`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderInput<'a> {
    pub review: &'a Review,
    pub meta: Option<&'a RunMeta>,
    pub reviewed_head_sha: &'a str,
    pub current_head_sha: Option<&'a str>,
    pub review_generation: u64,
    pub publication_mode: PublicationMode,
    pub repo_full_name: Option<&'a str>,
    /// True when the PR head does not live on the base repo (fork, deleted
    /// fork, or unknown): forces language-tagged fenced code blocks instead of
    /// bare GitHub blob permalinks.
    pub is_fork: bool,
    pub show_spend: bool,
    pub min_display_confidence: Option<u8>,
    /// Configured rerun command (e.g. `"/caduceus review"`) for the footer
    /// hint; omitted when `None` or empty.
    pub rerun_command: Option<&'a str>,
}

fn spend_cost_summary(meta: &RunMeta) -> Option<String> {
    let fmt_cents = crate::review::engine::usd::format_micro_usd_cents;
    let show_usd = meta.usd_ceiling_micro > 0 || meta.usd_pooled_micro > 0;
    if !show_usd {
        return None;
    }
    let any_spend = meta.usd_pooled_micro > 0
        || meta.usd_upstream_micro > 0
        || meta.usd_computed_micro > 0
        || meta.usd_estimated_micro > 0;
    if meta.usd_ceiling_micro > 0 {
        Some(format!(
            "${} / ${}",
            fmt_cents(meta.usd_pooled_micro),
            fmt_cents(meta.usd_ceiling_micro)
        ))
    } else if any_spend {
        Some(format!("${}", fmt_cents(meta.usd_pooled_micro)))
    } else {
        None
    }
}

fn render_spend_table_and_summary(meta: &RunMeta) -> String {
    let fmt_cents = crate::review::engine::usd::format_micro_usd_cents;
    let show_usd = meta.usd_ceiling_micro > 0 || meta.usd_pooled_micro > 0;
    let model_cell = |model: &Option<String>| match model {
        Some(model) => format!("`{}`", escape_table_cell(model)),
        None => "-".to_string(),
    };
    let mut out = String::new();
    if show_usd {
        out.push_str("| Stage | Model | Tokens | Cached | Tools | Cost USD |\n");
        out.push_str("| --- | --- | ---: | ---: | ---: | ---: |\n");
    } else {
        out.push_str("| Stage | Model | Tokens | Cached | Tools |\n");
        out.push_str("| --- | --- | ---: | ---: | ---: |\n");
    }
    let cached_partial = meta.cached_read_incomplete_n > 0;
    let stage_row = |stage: &str,
                     model: &Option<String>,
                     usage: &Option<crate::review::TokenUsage>,
                     tool_calls: Option<u64>,
                     usd_micro: Option<u64>| {
        let tokens = stage_token_cell(usage.as_ref());
        let cached = match usage.as_ref().and_then(|u| u.cache_read) {
            Some(v) => format!(
                "{}{}",
                if cached_partial { "~" } else { "" },
                crate::review::engine::usd::group_thousands(v)
            ),
            None => "-".to_string(),
        };
        let tools = match tool_calls {
            Some(v) => crate::review::engine::usd::group_thousands(v),
            None => "-".to_string(),
        };
        if show_usd {
            let usd = match usd_micro {
                Some(micro) => format!("${}", fmt_cents(micro)),
                None => "-".to_string(),
            };
            format!(
                "| {stage} | {} | {tokens} | {cached} | {tools} | {usd} |\n",
                model_cell(model)
            )
        } else {
            format!(
                "| {stage} | {} | {tokens} | {cached} | {tools} |\n",
                model_cell(model)
            )
        }
    };
    out.push_str(&stage_row(
        "Finder",
        &meta.finder_model,
        &meta.finder_usage,
        meta.finder_tool_calls,
        meta.finder_usd_micro,
    ));
    out.push_str(&stage_row(
        "Verifier",
        &meta.verifier_model,
        &meta.verifier_usage,
        meta.verifier_tool_calls,
        meta.verifier_usd_micro,
    ));
    out.push_str(&stage_row(
        "Synth",
        &meta.synth_model,
        &meta.synth_usage,
        meta.synth_tool_calls,
        meta.synth_usd_micro,
    ));
    let stamped_cached = || -> Option<String> {
        meta.counted_face_tokens.as_ref().map(|_| {
            let marker = if meta.cached_read_incomplete_n > 0 {
                "~"
            } else {
                ""
            };
            format!(
                "{}{}",
                marker,
                crate::review::engine::usd::group_thousands(meta.cached_read_tokens)
            )
        })
    };
    let total_cached = stamped_cached().unwrap_or_else(|| "-".to_string());
    let total_tools = crate::review::engine::usd::group_thousands(u64::from(meta.tool_calls));
    if show_usd {
        out.push_str(&format!(
            "| **Total** | | **{}** | **{}** | **{}** | **${}** |\n",
            token_summary(meta),
            total_cached,
            total_tools,
            fmt_cents(meta.usd_pooled_micro)
        ));
    } else {
        out.push_str(&format!(
            "| **Total** | | **{}** | **{}** | **{}** |\n",
            token_summary(meta),
            total_cached,
            total_tools
        ));
    }

    let mut segments: Vec<String> = Vec::new();
    if let Some(cost) = spend_cost_summary(meta) {
        segments.push(format!("**Cost {cost}**"));
    }
    if let Some(usage) = &meta.usage {
        let cell = |v: Option<u64>| match v {
            Some(v) => crate::review::engine::usd::group_thousands(v),
            None => "-".to_string(),
        };
        segments.push(format!("Input {}", cell(usage.prompt_tokens)));
        segments.push(format!("Output {}", cell(usage.completion_tokens)));
    }
    if let Some(cached) = stamped_cached() {
        segments.push(format!("Cached {cached}"));
    }
    if !segments.is_empty() {
        out.push('\n');
        out.push_str(&segments.join(" · "));
        out.push('\n');
    }
    out
}

/// Spend & tokens block shared with the check-run summary.
pub fn render_spend_block(meta: &RunMeta) -> String {
    format!(
        "### 💰 Spend & tokens\n\n{}",
        render_spend_table_and_summary(meta)
    )
}

fn render_spend_drawer(meta: &RunMeta) -> String {
    let summary = match spend_cost_summary(meta) {
        Some(cost) => format!("Spend & tokens · {cost}"),
        None => "Spend & tokens".to_string(),
    };
    format!(
        "<details>\n<summary>{summary}</summary>\n\n{}\n</details>\n\n",
        render_spend_table_and_summary(meta)
    )
}

fn render_provenance_footer(meta: &RunMeta, rerun_command: Option<&str>) -> String {
    let tool_calls = u64::from(meta.tool_calls);
    let mut parts = vec![
        format!("`{}`", escape_table_cell(&meta.engine_version)),
        format!(
            "{} {}",
            crate::review::engine::usd::group_thousands(tool_calls),
            count_word(meta.tool_calls as usize, "tool call", "tool calls")
        ),
    ];
    if let Some(duration) = format_duration(meta) {
        parts.push(duration);
    }
    if let Some(cmd) = rerun_command.map(str::trim).filter(|s| !s.is_empty()) {
        let safe_cmd = neutralise_model_text(
            &crate::review::engine::static_analysis::redact_all_credential_patterns(cmd),
        )
        .replace('`', "'")
        .replace(['\n', '\r'], " ");
        parts.push(format!("*Comment `{safe_cmd}` to re-run*"));
    }
    format!("<sub>{}</sub>\n\n", parts.join(" · "))
}

/// Render the canonical v3 sticky PR comment within [`STICKY_COMMENT_MAX_BYTES`].
pub fn render_sticky_comment(input: &RenderInput<'_>) -> String {
    let review = input.review;
    let provisional = input
        .meta
        .map(|meta| crate::review::is_provisional(meta, &review.findings))
        .unwrap_or(true);
    let severity_verdict = is_severity_verdict(input.meta);
    let parsed = parse_summary(&review.summary, input.meta);
    let marker = marker_for_generation(input.review_generation);

    let mut heading = sticky_verdict_heading(review, input.meta);
    if provisional {
        heading.push_str(" · provisional: no verifier yet");
    }

    let mut blocking = 0usize;
    let mut warnings = 0usize;
    let mut suggestions_count = 0usize;
    for finding in &review.findings {
        match finding.severity {
            Severity::Blocking => blocking += 1,
            Severity::Warning => warnings += 1,
            Severity::Suggestion => suggestions_count += 1,
        }
    }

    let short = short_sha(input.reviewed_head_sha);
    let mut subtitle_parts = vec![match input.repo_full_name {
        Some(repo) => format!(
            "Reviewed [`{short}`](https://github.com/{repo}/commit/{})",
            input.reviewed_head_sha
        ),
        None => format!("Reviewed `{short}`"),
    }];
    if review.findings.is_empty() {
        subtitle_parts.push("0 findings".to_string());
    } else {
        if blocking > 0 {
            subtitle_parts.push(format!("**{blocking} blocking**"));
        }
        if warnings > 0 {
            subtitle_parts.push(format!(
                "**{warnings} {}**",
                count_word(warnings, "warning", "warnings")
            ));
        }
        if suggestions_count > 0 {
            subtitle_parts.push(format!(
                "{suggestions_count} {}",
                count_word(suggestions_count, "suggestion", "suggestions")
            ));
        }
    }
    if let Some(diffs_clause) = subtitle_diffs_clause(input.meta, &parsed) {
        subtitle_parts.push(diffs_clause);
    }
    if let Some(meta) = input.meta {
        if !meta.lane_failures.is_empty() {
            if meta.lane_failures.len() == 1 {
                let failure = &meta.lane_failures[0];
                subtitle_parts.push(format!(
                    "{} stopped early ({})",
                    escape_table_cell(&human_lane_name(&failure.lane)),
                    escape_table_cell(&human_stop_reason(&failure.class))
                ));
            } else {
                let stopped: Vec<String> = meta
                    .lane_failures
                    .iter()
                    .map(|failure| {
                        format!(
                            "{} ({})",
                            escape_table_cell(&human_lane_name(&failure.lane)),
                            escape_table_cell(&human_stop_reason(&failure.class))
                        )
                    })
                    .collect();
                subtitle_parts.push(format!(
                    "{} checks stopped early ({})",
                    meta.lane_failures.len(),
                    stopped.join(", ")
                ));
            }
        }
    }

    let mut head = String::new();
    head.push_str(&marker);
    head.push_str("\n\n");
    if input.review_generation > 1 && renders_update_banner(input.publication_mode) {
        head.push_str(&format!(
            "> [!IMPORTANT]\n> Updated for commit `{short}` (review generation {})\n\n",
            input.review_generation
        ));
    }
    head.push_str(&heading);
    head.push('\n');
    head.push_str(&format!("<sub>{}</sub>\n", subtitle_parts.join(" · ")));
    if let Some(current) = input.current_head_sha {
        if current != input.reviewed_head_sha {
            head.push_str(&format!(
                "> Stale revision: this review covers {} but the pull request head is now {}.\n",
                input.reviewed_head_sha, current
            ));
        }
    }
    if let Some(meta) = input.meta {
        if let Some(degraded) = &meta.degraded_reason {
            head.push_str(&format!(
                "\n> [!WARNING]\n> **Incomplete review:** {}\n",
                escape_table_cell(&human_degraded_note(bare_degraded_note(degraded)))
            ));
        }
    }
    head.push('\n');

    let mut bottom = String::new();
    let details_drawer = render_details_drawer(input.meta, &parsed, severity_verdict);
    let spend_drawer = input
        .meta
        .filter(|_| input.show_spend)
        .map(render_spend_drawer);
    if details_drawer.is_some() || spend_drawer.is_some() {
        bottom.push_str(CARD_SEP);
        if let Some(details) = details_drawer {
            bottom.push_str(&details);
        }
        if let Some(spend) = spend_drawer {
            bottom.push_str(&spend);
        }
    }
    if let Some(meta) = input.meta {
        bottom.push_str(CARD_SEP);
        bottom.push_str(&render_provenance_footer(meta, input.rerun_command));
    }
    bottom.push_str(&marker);
    bottom.push('\n');

    let card_ctx = CardRenderContext {
        repo_full_name: input.repo_full_name,
        reviewed_head_sha: input.reviewed_head_sha,
        is_fork: input.is_fork,
    };
    let ordered = findings_in_severity_order(review);
    let (above, below, below_open): (Vec<&Finding>, Vec<&Finding>, Option<String>) = match input
        .min_display_confidence
    {
        None => (ordered, Vec::new(), None),
        Some(threshold) => {
            let (above, below): (Vec<_>, Vec<_>) =
                ordered.into_iter().partition(|f| f.confidence >= threshold);
            let open = if below.is_empty() {
                None
            } else {
                let band = match threshold {
                    40 => " (Medium and above)",
                    70 => " (High only)",
                    _ => "",
                };
                Some(format!(
                        "<details>\n<summary><strong>{} {} below {threshold}% confidence{band} - hidden by display threshold</strong></summary>\n\n",
                        below.len(),
                        count_word(below.len(), "finding", "findings"),
                    ))
            };
            (above, below, open)
        }
    };

    let (primary, suggestions): (Vec<&Finding>, Vec<&Finding>) = above
        .into_iter()
        .partition(|f| f.severity != Severity::Suggestion);

    let below_reserve = below_open.as_ref().map_or(0, |open| {
        CARD_SEP.len() + open.len() + COLLAPSED_NOTE_RESERVE + COLLAPSED_CLOSE.len()
    });
    let reserved = head.len() + TRUNCATION_NOTICE.len() + below_reserve + bottom.len();
    let mut remaining = STICKY_COMMENT_MAX_BYTES.saturating_sub(reserved);

    let prose = if parsed.executive_prose.is_empty() {
        default_clean_pass_prose(review, input.meta, &parsed).unwrap_or_default()
    } else {
        normalise_prose_em_dashes(&parsed.executive_prose)
    };

    let mut out = String::with_capacity(head.len() + prose.len());
    out.push_str(&head);

    let mut summary_clipped = false;
    if !prose.is_empty() {
        let prose_cost = prose.len() + 2;
        if prose_cost > remaining {
            summary_clipped = true;
            let sep = remaining.min(2);
            push_char_bounded(&mut out, &prose, remaining - sep);
            for _ in 0..sep {
                out.push('\n');
            }
            remaining = 0;
        } else {
            out.push_str(&prose);
            out.push_str("\n\n");
            remaining -= prose_cost;
        }
    }

    let mut findings_started = false;
    let mut dropped = false;
    let collapse_warnings = primary.len() >= 3;
    for finding in primary {
        let open = finding.severity == Severity::Blocking || !collapse_warnings;
        let card = render_primary_card(finding, &card_ctx, open);
        let sep = if findings_started { "" } else { CARD_SEP };
        let cost = sep.len() + card.len();
        if cost > remaining {
            dropped = true;
            break;
        }
        out.push_str(sep);
        out.push_str(&card);
        remaining -= cost;
        findings_started = true;
    }

    if !dropped && !suggestions.is_empty() {
        let suggestions_open = format!(
            "<details>\n<summary><strong>🟡 Suggestions ({})</strong></summary>\n\n",
            suggestions.len()
        );
        let sep = if findings_started { "" } else { CARD_SEP };
        let wrapper_cost = sep.len() + suggestions_open.len() + COLLAPSED_CLOSE.len();
        let mut admitted_items: Vec<String> = Vec::new();
        for finding in suggestions {
            let item = render_drawer_finding_item(finding, &card_ctx, false);
            let need = if admitted_items.is_empty() {
                wrapper_cost + item.len()
            } else {
                CARD_SEP.len() + item.len()
            };
            if need > remaining {
                dropped = true;
                break;
            }
            admitted_items.push(item);
            remaining -= need;
        }
        if !admitted_items.is_empty() {
            out.push_str(sep);
            out.push_str(&suggestions_open);
            for (idx, item) in admitted_items.iter().enumerate() {
                if idx > 0 {
                    out.push_str(CARD_SEP);
                }
                out.push_str(item);
            }
            out.push_str(COLLAPSED_CLOSE);
            findings_started = true;
        }
    }

    if let Some(open) = &below_open {
        if !findings_started {
            out.push_str(CARD_SEP);
        }
        out.push_str(open);
        let mut admitted = 0usize;
        for finding in &below {
            let item = render_drawer_finding_item(finding, &card_ctx, true);
            let need = if admitted == 0 {
                item.len()
            } else {
                CARD_SEP.len() + item.len()
            };
            if need > remaining {
                break;
            }
            if admitted > 0 {
                out.push_str(CARD_SEP);
            }
            out.push_str(&item);
            remaining -= need;
            admitted += 1;
        }
        if admitted < below.len() {
            let omitted = below.len() - admitted;
            out.push_str(&format!(
                "_{omitted} additional below-threshold {} omitted to fit the comment size limit._\n\n",
                count_word(omitted, "finding", "findings")
            ));
        }
        out.push_str(COLLAPSED_CLOSE);
    }

    if dropped || summary_clipped {
        out.push_str(TRUNCATION_NOTICE);
    }
    out.push_str(&bottom);
    debug_assert!(
        out.len() <= STICKY_COMMENT_MAX_BYTES,
        "sticky comment exceeded cap: {}",
        out.len()
    );
    out
}
