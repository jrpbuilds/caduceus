//! Canonical v3 sticky-comment renderer.

use crate::infra::config::PublicationMode;
use crate::review::engine::capture::GATE_SIGNAL_SEVERITY_VERDICT;
use crate::review::{Finding, Review, RunMeta, Severity, Verdict};

use super::marker::marker_for_generation;
use super::text::{
    bare_degraded_note, escape_table_cell, findings_in_severity_order, format_duration,
    neutralise_model_text, render_finding_details, render_finding_row, stage_token_cell,
    token_summary,
};

/// Hard cap on the rendered sticky body. Matches the validator's
/// `DEFAULT_COMMENT_MAX_BYTES` (`src/github/client/voice.rs`) and GitHub's
/// documented 65,536-byte comment limit.
pub const STICKY_COMMENT_MAX_BYTES: usize = 65_536;

/// Truncation notice appended when at least one finding was dropped.
/// Reserved in every render's budget so it can always be appended.
const TRUNCATION_NOTICE: &str = "_Additional findings truncated to fit the comment size limit._\n";

/// Byte reserve for the collapsed-section omission note
/// (`[N more below-threshold finding(s) omitted: sticky size
/// cap]`): the note's worst-case length at the 100-finding
/// merge cap, reserved alongside the collapsed heading so
/// the note always fits when some collapsed findings are
/// omitted.
const COLLAPSED_NOTE_RESERVE: usize = 96;

/// Header line under the severity-verdict gate on a FAIL: the
/// verdict follows persisted severity, and the confidence figure
/// never gated the row. Rendered only when `meta.gate_mode`
/// names that mode, so banded and unstamped rows stay byte-identical.
const SEVERITY_VERDICT_BLOCKING_RATIONALE: &str = concat!(
    "Blocking verdict by severity: persisted blocking findings fail the review; ",
    "confidence is display-only.\n"
);

/// Whether `meta` was decided under the severity-verdict gate.
/// An absent or unknown stamp reads as legacy (banded) rendering.
fn is_severity_verdict(meta: Option<&RunMeta>) -> bool {
    meta.and_then(|meta| meta.gate_mode.as_deref()) == Some(GATE_SIGNAL_SEVERITY_VERDICT)
}

// Heading word follows the Check Run outcome for Pass rows:
// skipped and genuine partial coverage must not render a plain
// green PASS. Degraded Pass keeps PASS plus the warning alert.
// Fail still wins whenever a blocking finding is present.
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
        return "## ✅ Auto review: PASS".to_string();
    }
    if crate::review::check_outcome::scope_zero(review, meta) {
        return "## ⏭️ Auto review: SKIPPED".to_string();
    }
    if crate::review::check_outcome::genuine_partial_scope(review, meta) {
        return "## ⚠️ Auto review: PASS (partial coverage)".to_string();
    }
    "## ✅ Auto review: PASS".to_string()
}

/// Whether the mode renders the update banner on re-publication:
/// the in-place-edit modes (`update`, and the hybrid's sticky
/// lane). `new_comment` never renders it — the fresh comment is
/// the visibility there.
fn renders_update_banner(mode: PublicationMode) -> bool {
    matches!(
        mode,
        PublicationMode::Update | PublicationMode::UpdateNotifyOnChange
    )
}

/// Push at most `max_bytes` of *text* onto *out*, cutting at a UTF-8
/// char boundary (deterministic for a given input).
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

/// First 12 characters of a SHA, or the whole string when shorter.
/// Char-boundary safe: head SHAs are bounded, non-empty strings at
/// the store layer, but a multi-byte value must never panic the
/// renderer. Mirrors the CLI's display convention
/// (`src/cli/review/matchers.rs::short_sha`); kept private so the renderer
/// stays self-contained.
fn short_sha(sha: &str) -> &str {
    if sha.len() > 12 && sha.is_char_boundary(12) {
        &sha[..12]
    } else {
        sha
    }
}

/// Inputs to the canonical v3 sticky renderer. Mirrors the former
/// v1 render input field for field; `meta` is the native engine
/// provenance (`None` in unit tests that only pin layout).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderInput<'a> {
    pub review: &'a Review,
    pub meta: Option<&'a RunMeta>,
    pub reviewed_head_sha: &'a str,
    pub current_head_sha: Option<&'a str>,
    pub review_generation: u64,
    pub publication_mode: PublicationMode,
    /// `"owner/repo"` slug enabling code-browser links at the
    /// reviewed SHA; `None` keeps plain-text locations.
    pub repo_full_name: Option<&'a str>,
    /// Whether the Spend & tokens footer renders (config
    /// `review.show_spend`, default off). The
    /// engine/tool-call provenance line renders either way
    /// when `meta` is present.
    pub show_spend: bool,
    /// Display-only confidence collapse threshold (config
    /// `review.min_display_confidence`): persisted
    /// findings below it render inside one collapsed section
    /// after the table/details; `None` = show all.
    pub min_display_confidence: Option<u8>,
}

/// Spend & tokens block shared by the sticky footer and the
/// check-run summary: heading, stage table, cost line,
/// pooled tokens line. No provenance line, no leading separator —
/// callers own their separators. Rendered whenever called; the
/// `show_spend` gate stays with callers (sticky parity).
pub fn render_spend_block(meta: &RunMeta) -> String {
    let fmt_cents = crate::review::engine::usd::format_micro_usd_cents;
    let show_usd = meta.usd_ceiling_micro > 0 || meta.usd_pooled_micro > 0;
    let model_cell = |model: &Option<String>| match model {
        Some(model) => format!("`{}`", escape_table_cell(model)),
        None => "—".to_string(),
    };
    let mut footer = String::new();
    footer.push_str("### 💰 Spend & tokens\n\n");
    if show_usd {
        footer.push_str("| Stage | Model | Tokens | Cached | Tools | Cost USD |\n");
        footer.push_str("| --- | --- | --- | --- | --- | --- |\n");
    } else {
        footer.push_str("| Stage | Model | Tokens | Cached | Tools |\n");
        footer.push_str("| --- | --- | --- | --- | --- |\n");
    }
    // Stage cached cells share the pooled coverage
    // signal: legs carry no per-stage coverage bit, so
    // every stage sum is `~`-marked whenever any response
    // lacked a cache-read leg — the same condition that
    // marks the Total cell, keeping the table consistent.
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
            None => "—".to_string(),
        };
        let tools = match tool_calls {
            Some(v) => crate::review::engine::usd::group_thousands(v),
            None => "—".to_string(),
        };
        if show_usd {
            let usd = match usd_micro {
                Some(micro) => format!("${}", fmt_cents(micro)),
                None => "—".to_string(),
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
    footer.push_str(&stage_row(
        "Finder",
        &meta.finder_model,
        &meta.finder_usage,
        meta.finder_tool_calls,
        meta.finder_usd_micro,
    ));
    footer.push_str(&stage_row(
        "Verifier",
        &meta.verifier_model,
        &meta.verifier_usage,
        meta.verifier_tool_calls,
        meta.verifier_usd_micro,
    ));
    footer.push_str(&stage_row(
        "Synth",
        &meta.synth_model,
        &meta.synth_usage,
        meta.synth_tool_calls,
        meta.synth_usd_micro,
    ));
    // Stamped pooled cached reads: gated on the stamp's
    // presence and `~`-marked when read coverage was
    // incomplete. Shared by the Total row and the tokens
    // line below so the two renderings cannot drift.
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
    let total_cached = stamped_cached().unwrap_or_else(|| "—".to_string());
    let total_tools = crate::review::engine::usd::group_thousands(u64::from(meta.tool_calls));
    if show_usd {
        footer.push_str(&format!(
            "| **Total** | | **{}** | **{}** | **{}** | **${}** |\n",
            token_summary(meta),
            total_cached,
            total_tools,
            fmt_cents(meta.usd_pooled_micro)
        ));
    } else {
        footer.push_str(&format!(
            "| **Total** | | **{}** | **{}** | **{}** |\n",
            token_summary(meta),
            total_cached,
            total_tools
        ));
    }
    footer.push('\n');
    // Compact cost budget line: pooled
    // judged spend at cents level against the
    // ceiling when configured. The per-rung source
    // split stays in capture/logs; the table above
    // carries the stage USD legs.
    if show_usd {
        let any_spend = meta.usd_pooled_micro > 0
            || meta.usd_upstream_micro > 0
            || meta.usd_computed_micro > 0
            || meta.usd_estimated_micro > 0;
        if meta.usd_ceiling_micro > 0 {
            footer.push_str(&format!(
                "Cost ${} / ${}\n",
                fmt_cents(meta.usd_pooled_micro),
                fmt_cents(meta.usd_ceiling_micro)
            ));
        } else if any_spend {
            footer.push_str(&format!("Cost ${}\n", fmt_cents(meta.usd_pooled_micro)));
        }
    }
    // Compact pooled tokens line: face
    // input/output per-field sums from the pooled
    // usage, plus the stamped cached reads (`~` when
    // read coverage was incomplete). Untracked
    // fields render `—`; the Cached segment appears
    // only when the presentation stamp exists (migrated
    // rows omit it rather than fabricate a zero).
    let mut segments: Vec<String> = Vec::new();
    if let Some(usage) = &meta.usage {
        let cell = |v: Option<u64>| match v {
            Some(v) => crate::review::engine::usd::group_thousands(v),
            None => "—".to_string(),
        };
        segments.push(format!("Input {}", cell(usage.prompt_tokens)));
        segments.push(format!("Output {}", cell(usage.completion_tokens)));
    }
    if let Some(cached) = stamped_cached() {
        segments.push(format!("Cached {cached}"));
    }
    if !segments.is_empty() {
        footer.push_str(&segments.join(" · "));
        footer.push('\n');
    }
    footer
}

/// Render the canonical sticky body (v1 blobs migrate to
/// canonical v3 before rendering, so this is the only renderer).
/// Verdict-first
/// shape: an emoji verdict heading carrying finding
/// counts, one muted meta line (short linked SHA, plus stopped
/// lanes only when a lane actually stopped), the unchanged
/// update banner and stale-revision notice, a degraded
/// `[!WARNING]` alert under the header when the run degraded,
/// then the summary, a three-column findings table with one
/// collapsible details block each (category + confidence ride
/// in the details summary), and a Spend & tokens footer table
/// whose Total row carries the pooled figures and whose
/// stage rows carry the per-stage legs. Same byte
/// budget as the sticky renderer ([`STICKY_COMMENT_MAX_BYTES`]).
/// Provisional labelling follows the single derivation
/// ([`crate::review::is_provisional`]);
/// a meta-less render stays provisional.
pub fn render_sticky_comment(input: &RenderInput<'_>) -> String {
    let review = input.review;
    let provisional = input
        .meta
        .map(|meta| crate::review::is_provisional(meta, &review.findings))
        .unwrap_or(true);
    // Verdict-first heading: emoji decoration with the
    // verdict word always present, finding counts riding the same
    // line, provisional suffix last. Counts describe the whole
    // review; budget-dropped findings still surface via the
    // truncation notice.
    let mut heading = sticky_verdict_heading(review, input.meta);
    let mut blocking = 0u32;
    let mut warnings = 0u32;
    let mut suggestions = 0u32;
    for finding in &review.findings {
        match finding.severity {
            Severity::Blocking => blocking += 1,
            Severity::Warning => warnings += 1,
            Severity::Suggestion => suggestions += 1,
        }
    }
    let mut count_parts: Vec<String> = Vec::new();
    if blocking > 0 {
        count_parts.push(format!("{blocking} blocking"));
    }
    if warnings > 0 {
        count_parts.push(if warnings == 1 {
            "1 warning".to_string()
        } else {
            format!("{warnings} warnings")
        });
    }
    if suggestions > 0 {
        count_parts.push(if suggestions == 1 {
            "1 suggestion".to_string()
        } else {
            format!("{suggestions} suggestions")
        });
    }
    if !count_parts.is_empty() {
        heading.push_str(" — **");
        heading.push_str(&count_parts.join(", "));
        heading.push_str("**");
    }
    if provisional {
        heading.push_str(" · provisional: no verifier yet");
    }
    let marker = marker_for_generation(input.review_generation);

    let mut head = String::new();
    head.push_str(&marker);
    head.push_str("\n\n");
    if input.review_generation > 1 && renders_update_banner(input.publication_mode) {
        // Marker alone on its line: GitHub only renders the
        // alert panel when the marker stands alone (text after
        // `]` degrades to a plain blockquote).
        head.push_str(&format!(
            "> [!IMPORTANT]\n> Updated for commit `{}` (review generation {})\n\n",
            short_sha(input.reviewed_head_sha),
            input.review_generation
        ));
    }
    head.push_str(&heading);
    head.push('\n');
    // Muted meta line: short linked SHA replaces the
    // 40-char wall; stopped lanes appear only when a lane
    // actually stopped (a routine all-clean run says nothing).
    let short = short_sha(input.reviewed_head_sha);
    let mut meta_line = match input.repo_full_name {
        Some(repo) => format!(
            "Reviewed [`{short}`](https://github.com/{repo}/commit/{})",
            input.reviewed_head_sha
        ),
        None => format!("Reviewed `{short}`"),
    };
    if let Some(meta) = input.meta {
        if !meta.lane_failures.is_empty() {
            let stopped: Vec<String> = meta
                .lane_failures
                .iter()
                .map(|failure| {
                    format!(
                        "{} ({})",
                        escape_table_cell(&failure.lane),
                        escape_table_cell(&failure.class)
                    )
                })
                .collect();
            meta_line.push_str(&format!(
                " · {} lane{} stopped: {}",
                meta.lane_failures.len(),
                if meta.lane_failures.len() == 1 {
                    ""
                } else {
                    "s"
                },
                stopped.join(", ")
            ));
        }
    }
    head.push_str(&meta_line);
    head.push('\n');
    let severity_verdict = is_severity_verdict(input.meta);
    if severity_verdict && review.verdict == Verdict::Fail {
        head.push_str(SEVERITY_VERDICT_BLOCKING_RATIONALE);
    }
    if let Some(current) = input.current_head_sha {
        if current != input.reviewed_head_sha {
            head.push_str("> Stale revision: this review covers ");
            head.push_str(input.reviewed_head_sha);
            head.push_str(" but the pull request head is now ");
            head.push_str(current);
            head.push_str(".\n");
        }
    }
    // Degraded state: one alert under the header —
    // its own blockquote block so GitHub renders the alert —
    // instead of a footer suffix nobody scans to. Marker alone
    // on its line, then a bold event lead over the bare note:
    // the native "Warning" title names the class, the lead
    // names what happened. No budget figures ride here — the
    // engine note is concise by construction (follow-up) and
    // any legacy prefix is stripped above.
    if let Some(meta) = input.meta {
        if let Some(degraded) = &meta.degraded_reason {
            head.push_str(&format!(
                "\n> [!WARNING]\n> **Incomplete review:** {}\n\n",
                escape_table_cell(bare_degraded_note(degraded))
            ));
        }
    }

    // Spend & tokens footer: stage rows carry
    // the models plus their per-stage token/cached/USD legs;
    // absent legs render `—` (never zero), with
    // the pooled figures in the Total row. The Cost USD
    // column appears only when judged spend or a ceiling was
    // recorded. Below the table sit two compact lines:
    // the cost budget at cents level and one pooled
    // Input/Output/Cached tokens line.
    // Rendered only when `input.show_spend` (config, default
    // off — figures stay in logs/capture). The provenance line
    // below needs only `input.meta`; its duration tail is
    // appended only when `format_duration` returns `Some`.
    let footer = input.meta.map(|meta| {
        let mut footer = String::new();
        if input.show_spend {
            footer.push('\n');
            footer.push_str(&render_spend_block(meta));
        }
        if !input.show_spend {
            footer.push('\n');
        }
        footer.push_str(&format!(
            "Engine `{}` · {} tool calls",
            escape_table_cell(&meta.engine_version),
            crate::review::engine::usd::group_thousands(u64::from(meta.tool_calls))
        ));
        if let Some(duration) = format_duration(meta) {
            footer.push_str(&format!(" · ⏱ {duration}"));
        }
        footer.push('\n');
        footer
    });
    let footer_len = footer.as_ref().map_or(0, String::len);

    // Confidence collapse: below-threshold findings
    // render inside one collapsed section after the
    // above-threshold details. Only the heading (+ omission-
    // note reserve) is reserved up front, so heading/count
    // always survives the byte cap (never a false "clean");
    // below-threshold details are admitted against the same
    // remaining budget at emit time (a pre-rendered
    // full block could overflow the cap outright).
    // Code-browser link context (repo slug + reviewed SHA);
    // absent slug keeps plain-text locations.
    let link = input
        .repo_full_name
        .map(|repo| (repo, input.reviewed_head_sha));
    let ordered = findings_in_severity_order(review);
    let (above, below, collapsed_heading): (Vec<&Finding>, Vec<&Finding>, Option<String>) =
        match input.min_display_confidence {
            None => (ordered, Vec::new(), None),
            Some(threshold) => {
                let (above, below): (Vec<_>, Vec<_>) =
                    ordered.into_iter().partition(|f| f.confidence >= threshold);
                let heading = if below.is_empty() {
                    None
                } else {
                    let band = match threshold {
                        40 => " (Medium and above)",
                        70 => " (High only)",
                        _ => "",
                    };
                    Some(format!(
                        "<details><summary><strong>{} finding(s) below confidence {}%{} — collapsed by min_display_confidence</strong></summary>\n\n",
                        below.len(),
                        threshold,
                        band,
                    ))
                };
                (above, below, heading)
            }
        };
    let collapsed_reserve = collapsed_heading
        .as_ref()
        .map_or(0, |h| h.len() + COLLAPSED_NOTE_RESERVE);

    let reserved =
        head.len() + TRUNCATION_NOTICE.len() + marker.len() + 2 + footer_len + collapsed_reserve;
    let mut remaining = STICKY_COMMENT_MAX_BYTES.saturating_sub(reserved);

    let mut out = String::with_capacity(head.len() + review.summary.len());
    out.push_str(&head);

    // Extended-redact before neutralising: migrated
    // summaries were minted under the pre-extension narrow set.
    let mut summary = neutralise_model_text(
        &crate::review::engine::static_analysis::redact_all_credential_patterns(&review.summary),
    );
    // The header alert above already renders the wire
    // degraded note; the persisted summary carries the same
    // paragraph (the synth prefix) — drop every exact copy
    // so the sentence never renders twice on this surface.
    // Without a wire note there is no alert, and the summary
    // keeps its paragraph untouched.
    if let Some(bare) = input
        .meta
        .and_then(|meta| meta.degraded_reason.as_deref())
        .map(bare_degraded_note)
        .filter(|bare| !bare.is_empty())
    {
        let needle = neutralise_model_text(
            &crate::review::engine::static_analysis::redact_all_credential_patterns(
                &crate::review::engine::synth::degraded_paragraph(bare),
            ),
        );
        summary = summary.replace(&needle, "");
    }
    let summary_len = summary.len() + 2;
    let mut summary_clipped = false;
    if summary_len > remaining {
        summary_clipped = true;
        let separator = remaining.min(2);
        push_char_bounded(&mut out, &summary, remaining - separator);
        for _ in 0..separator {
            out.push('\n');
        }
        remaining = 0;
    } else {
        out.push_str(&summary);
        out.push_str("\n\n");
        remaining -= summary_len;
    }

    const TABLE_HEADER: &str = "| Severity | Location | Issue |\n\
        | --- | --- | --- |\n";
    // Budget whole units (row + details), but render every
    // row first and every details block after the table: in
    // GFM an intervening HTML block terminates the table.
    // Order within each section is severity order.
    let mut units: Vec<(String, String)> = Vec::new();
    // +1 charges the blank newline emitted between the table
    // and the details blocks when any unit is admitted
    // (exact-boundary renders must not overflow
    // the 64KiB voice cap by one byte). No thematic-break
    // separators between details blocks: the
    // bordered collapsed blocks separate themselves.
    let mut units_cost = TABLE_HEADER.len() + 1;
    let mut dropped = false;
    for finding in above {
        let row = render_finding_row(finding, link);
        let details = render_finding_details(finding, link, severity_verdict);
        let cost = row.len() + details.len();
        if cost + units_cost > remaining {
            dropped = true;
            break;
        }
        units_cost += cost;
        units.push((row, details));
    }
    if !units.is_empty() {
        out.push_str(TABLE_HEADER);
        for (row, _) in &units {
            out.push_str(row);
        }
        out.push('\n');
        for (_, details) in &units {
            out.push_str(details);
        }
    }
    if let Some(heading) = &collapsed_heading {
        out.push_str(heading);
        // Charge the emitted above-threshold units first: the
        // units loop stops admission on units_cost but never
        // decrements `remaining`, so admitting below details
        // against uncharged remaining double-spends the same
        // bytes. The header row is charged
        // only when units were actually emitted.
        let mut budget = remaining.saturating_sub(if units.is_empty() { 0 } else { units_cost });
        let mut admitted = 0usize;
        // The omission note is already reserved once, in
        // collapsed_reserve outside this budget; charging it
        // again here would drop findings that fit.
        for finding in below.iter() {
            let details = render_finding_details(finding, link, severity_verdict);
            if details.len() > budget {
                break;
            }
            out.push_str(&details);
            budget -= details.len();
            admitted += 1;
        }
        if admitted < below.len() {
            out.push_str(&format!(
                "[{} more below-threshold finding(s) omitted: sticky size cap]\n\n",
                below.len() - admitted
            ));
        }
        out.push_str("</details>\n\n");
    }
    if dropped || summary_clipped {
        out.push_str(TRUNCATION_NOTICE);
    }
    if let Some(footer) = &footer {
        out.push_str(footer);
    }
    out.push('\n');
    out.push_str(&marker);
    out.push('\n');
    out
}
