//! Text helpers for the canonical v3 sticky renderer: severity
//! labels, escaping/neutralisation, links, locations, row/details
//! rendering, and token figures.

use std::sync::OnceLock;

use regex::Regex;

use crate::review::{category_wire_name, Finding, Review, RunMeta, Severity};

use super::marker::REVIEW_MARKER_PREFIX;

fn severity_label(severity: Severity) -> &'static str {
    match severity {
        Severity::Blocking => "Blocking",
        Severity::Warning => "Warning",
        Severity::Suggestion => "Suggestion",
    }
}

/// Severity emoji (Mockup A): decoration only — the word from
/// [`severity_label`] always rides beside it, so an
/// emoji-stripped render (email/plain-text) still names every
/// severity unambiguously.
fn severity_emoji(severity: Severity) -> &'static str {
    match severity {
        Severity::Blocking => "🔴",
        Severity::Warning => "🟠",
        Severity::Suggestion => "🟡",
    }
}

/// Title truncation budgets (chars): the table cell crushes
/// first, the expander summary wraps first. Truncation is at a
/// word boundary with `…` appended; the full title always
/// survives in the expander body, so nothing is lost.
const TABLE_TITLE_MAX_CHARS: usize = 80;
const SUMMARY_TITLE_MAX_CHARS: usize = 90;

/// Truncate `title` to at most `max_chars` chars at a word
/// boundary, appending `…` when cut. Operates on the raw title
/// (callers escape/neutralise after) and is char-boundary safe;
/// a single word longer than the budget is hard-cut.
fn truncate_title(title: &str, max_chars: usize) -> String {
    if title.chars().count() <= max_chars {
        return title.to_string();
    }
    let limit = max_chars.saturating_sub(1);
    let kept: String = title.chars().take(limit).collect();
    let cut = match kept.rfind(|c: char| c.is_whitespace()) {
        Some(idx) if idx > 0 => kept[..idx].trim_end(),
        _ => kept.trim_end(),
    };
    format!("{cut}…")
}

/// Wall-clock span for the footer provenance line (`4m 12s`);
/// `None` when either stamp is absent or the span is negative.
pub(super) fn format_duration(meta: &RunMeta) -> Option<String> {
    let started = meta.started_at?;
    let finished = meta.finished_at?;
    let secs = u64::try_from((finished - started).num_seconds()).ok()?;
    Some(if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else {
        format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
    })
}

/// Escape a table cell: pipes would break the grid, newlines would
/// break the row. Model-supplied text never reaches the grid raw.
pub(super) fn escape_table_cell(text: &str) -> String {
    // Display-boundary credential redaction: paths and
    // titles render through here; a credential-shaped filename
    // component must not publish even though the same name is
    // visible in the PR file list.
    let redacted = crate::review::engine::static_analysis::redact_all_credential_patterns(text);
    neutralise_model_text(&redacted)
        .replace('`', "'")
        .replace('|', "\\|")
        .replace(['\n', '\r'], " ")
}

/// Neutralise model-supplied text for embedding in the sticky comment
/// and check-run summaries:
/// - breaks the caduceus marker prefix so finding text cannot fake a marker;
/// - breaks `<details>`, `<summary>`, `<a>`, `<img>`, `<picture>`, and
///   `<source>` HTML tags;
/// - defuses raw `@` mentions (`@user`, `@org/team`) with U+200B so prompt
///   injection cannot ping users or teams;
/// - defuses markdown inline links/images (`[text](url)`, `![alt](url)`),
///   reference definitions (`[ref]: url`), and bare URL/mailto autolinks so
///   model text cannot render clickable links or remote images under the bot
///   identity. Daemon-generated code links are constructed after this pass.
pub(super) fn neutralise_model_text(text: &str) -> String {
    static HTML_TAG_RE: OnceLock<Regex> = OnceLock::new();
    static MENTION_RE: OnceLock<Regex> = OnceLock::new();
    static SCHEME_RE: OnceLock<Regex> = OnceLock::new();
    static WWW_RE: OnceLock<Regex> = OnceLock::new();
    static MAILTO_RE: OnceLock<Regex> = OnceLock::new();

    let html_tag = HTML_TAG_RE.get_or_init(|| {
        Regex::new(
            r"(?i)<(/?(?:details|summary|img|picture|source)(?:\s|/|>|$)|/a(?:\s|/|>|$)|a(?:\s|/))",
        )
        .expect("html tag regex must compile")
    });
    let mention = MENTION_RE.get_or_init(|| {
        Regex::new(r"(^|[^A-Za-z0-9_])@([A-Za-z0-9])").expect("mention regex must compile")
    });
    let scheme = SCHEME_RE
        .get_or_init(|| Regex::new(r"(?i)\b(https?|ftp)://").expect("scheme regex must compile"));
    let www = WWW_RE.get_or_init(|| {
        Regex::new(r"(?i)(^|[^A-Za-z0-9_])(www)\.").expect("www regex must compile")
    });
    let mailto = MAILTO_RE
        .get_or_init(|| Regex::new(r"(?i)\b(mailto):").expect("mailto regex must compile"));

    let mut out = text.replace(REVIEW_MARKER_PREFIX, "<!--\u{200b}caduceus-auto-review");
    if html_tag.is_match(&out) {
        out = html_tag.replace_all(&out, "<\u{200b}$1").into_owned();
    }
    if out.contains("![") {
        out = out.replace("![", "!\u{200b}[");
    }
    if out.contains("](") {
        out = out.replace("](", "]\u{200b}(");
    }
    if out.contains("]:") {
        out = out.replace("]:", "]\u{200b}:");
    }
    if mention.is_match(&out) {
        out = mention.replace_all(&out, "${1}@\u{200b}${2}").into_owned();
    }
    if scheme.is_match(&out) {
        out = scheme.replace_all(&out, "${1}:\u{200b}//").into_owned();
    }
    if www.is_match(&out) {
        out = www.replace_all(&out, "${1}${2}\u{200b}.").into_owned();
    }
    if mailto.is_match(&out) {
        out = mailto.replace_all(&out, "${1}\u{200b}:").into_owned();
    }
    out
}

/// Details-block text preparation: extended credential-pattern
/// redaction first (mirroring [`escape_table_cell`]'s order),
/// then marker/HTML neutralisation and fence sanitisation.
/// The redaction is load-bearing for migrated v1 rows, whose
/// text was minted under the pre-extension narrow set and
/// reaches this renderer verbatim via migration.
pub(crate) fn neutralised(text: &str) -> String {
    let redacted = crate::review::engine::static_analysis::redact_all_credential_patterns(text);
    crate::worker::prompt::sanitise_fences(&neutralise_model_text(&redacted))
}

/// Bare degraded note for the alert body: strip a leading
/// `incomplete review:` prefix (case-insensitive) the engine
/// embeds in loop-exhaustion notes today, so the renderer's
/// bold `Incomplete review:` lead never doubles up — correct
/// with legacy-prefixed notes and with bare notes alike (the
/// engine follow-up drops the prefix at source).
pub(crate) fn bare_degraded_note(note: &str) -> &str {
    const PREFIX: &str = "incomplete review:";
    let trimmed = note.trim_start();
    match trimmed.get(..PREFIX.len()) {
        Some(head) if head.eq_ignore_ascii_case(PREFIX) => trimmed[PREFIX.len()..].trim_start(),
        _ => trimmed,
    }
}

/// Percent-encode one path segment for a blob URL: unreserved
/// bytes pass through, everything else (space, `#`, `?`, `%`,
/// backtick, `|`, parens, non-ASCII) is %XX-encoded so model
/// text can never corrupt the URL or the `#L` anchor.
fn encode_path_segment(segment: &str) -> String {
    // Defuse dot segments: a literal "." or ".." would resolve
    // outside the tree on github.com. Minting validation
    // already rejects them; the renderer does not rely on it.
    if segment == "." || segment == ".." {
        return segment.replace('.', "%2E");
    }
    let mut out = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char);
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// GitHub code-browser URL for a location at the reviewed SHA:
/// per-segment encoded path plus a `#L<start>[-L<end>]` anchor
/// when a line is present (range form only when `end > start`).
fn blob_url(repo: &str, sha: &str, path: &str, start: Option<u32>, end: Option<u32>) -> String {
    let encoded = path
        .split('/')
        .map(encode_path_segment)
        .collect::<Vec<_>>()
        .join("/");
    let mut url = format!("https://github.com/{repo}/blob/{sha}/{encoded}");
    match (start, end) {
        (Some(s), Some(e)) if e > s => url.push_str(&format!("#L{s}-L{e}")),
        (Some(s), _) => url.push_str(&format!("#L{s}")),
        _ => {}
    }
    url
}

/// Blob URL for a finding's own location, built from the
/// redacted path; `None` when the finding cites no path.
fn finding_blob_url(finding: &Finding, repo: &str, sha: &str) -> Option<String> {
    let path = finding.path.as_deref()?;
    let redacted = crate::review::engine::static_analysis::redact_all_credential_patterns(path);
    Some(blob_url(
        repo,
        sha,
        &redacted,
        finding.line,
        finding.line_end,
    ))
}

/// Line-range suffix shared by the location displays
/// (`:12`, `:12-15`, or empty).
fn location_line_suffix(finding: &Finding) -> String {
    match (finding.line, finding.line_end) {
        (Some(line), Some(end)) if end > line => format!(":{line}-{end}"),
        (Some(line), _) => format!(":{line}"),
        (None, _) => String::new(),
    }
}

fn finding_location(finding: &Finding) -> String {
    // Display shares the redacted path with the blob URL
    // (`finding_blob_url`), so link text and target cannot diverge
    // and credential-shaped path text never renders raw.
    let path = finding
        .path
        .as_deref()
        .map(crate::review::engine::static_analysis::redact_all_credential_patterns);
    match &path {
        Some(path) => format!("{path}{}", location_line_suffix(finding)),
        None => "—".to_string(),
    }
}

/// Table-cell location display: basename + line range only. The
/// full path sets the cell's min-content width and crushes the
/// Issue column under email fixed layout; it stays in the
/// expander (and the href) where width is plentiful.
fn finding_location_table(finding: &Finding) -> String {
    let path = finding
        .path
        .as_deref()
        .map(crate::review::engine::static_analysis::redact_all_credential_patterns);
    match &path {
        Some(path) => {
            let base = path
                .rsplit('/')
                .next()
                .filter(|b| !b.is_empty())
                .unwrap_or(path.as_str());
            format!("{base}{}", location_line_suffix(finding))
        }
        None => "—".to_string(),
    }
}

/// Soft-break opportunities for over-long tokens in table cells:
/// insert U+200B after `_`/`/` inside whitespace-delimited
/// tokens longer than 20 chars, so squeezed columns can break
/// snake_case identifiers and paths instead of overflowing.
/// ZWSP is invisible plain text (sanitizer-safe, unlike `<wbr>`);
/// short tokens render byte-identical.
fn break_long_tokens(cell: &str) -> String {
    fn push_token(out: &mut String, token: &str) {
        if token.chars().count() > 20 {
            for ch in token.chars() {
                out.push(ch);
                if ch == '_' || ch == '/' {
                    out.push('\u{200b}');
                }
            }
        } else {
            out.push_str(token);
        }
    }
    let mut out = String::with_capacity(cell.len());
    let mut token = String::new();
    for ch in cell.chars() {
        if ch.is_whitespace() {
            push_token(&mut out, &token);
            token.clear();
            out.push(ch);
        } else {
            token.push(ch);
        }
    }
    push_token(&mut out, &token);
    out
}

fn repro_kind_label(kind: crate::review::ReproKind) -> &'static str {
    match kind {
        crate::review::ReproKind::Test => "test",
        crate::review::ReproKind::Command => "command",
        crate::review::ReproKind::Scenario => "scenario",
        crate::review::ReproKind::None => "none",
    }
}

/// One finding's table row (rendered contiguously with all
/// other rows — an interleaved `<details>` block would
/// terminate the GFM table after row 1).
pub(super) fn render_finding_row(finding: &Finding, link: Option<(&str, &str)>) -> String {
    let location = break_long_tokens(&escape_table_cell(&finding_location_table(finding)));
    let location_cell = match link.and_then(|(repo, sha)| finding_blob_url(finding, repo, sha)) {
        Some(url) => format!(
            "[{}]({url})",
            // Backslashes first: escaping brackets alone lets a
            // model-cited `\]` terminate the link text early and
            // inject an arbitrary destination.
            location
                .replace('\\', "\\\\")
                .replace('[', "\\[")
                .replace(']', "\\]")
        ),
        None => location,
    };
    format!(
        "| {} **{}** | {} | {} |\n",
        severity_emoji(finding.severity),
        severity_label(finding.severity),
        location_cell,
        break_long_tokens(&escape_table_cell(&truncate_title(
            &finding.title,
            TABLE_TITLE_MAX_CHARS,
        ))),
    )
}

/// One finding's details block, emitted after the full table.
/// Row+block are budgeted as one unit (see renderer): a
/// finding appears in both or neither. `display_only_confidence`
/// marks the confidence figure as display-only (severity-verdict
/// gate); off keeps the pre-mode summary byte-identical.
pub(super) fn render_finding_details(
    finding: &Finding,
    link: Option<(&str, &str)>,
    display_only_confidence: bool,
) -> String {
    let location = escape_table_cell(&finding_location(finding));
    let location_html = match link.and_then(|(repo, sha)| finding_blob_url(finding, repo, sha)) {
        Some(url) => format!("<a href=\"{url}\">{location}</a>"),
        None => location,
    };
    // Title-first summary (emoji lives in the table only): the
    // truncated title leads bold, meta demotes to a `<br>` second
    // line that fits one visual line even at worst-case paths.
    // The full title repeats at the body top, so truncation in
    // the header (and the table cell) loses nothing.
    let confidence_note = if display_only_confidence {
        " (display-only)"
    } else {
        ""
    };
    let mut block = format!(
        "<details><summary><strong>{}</strong><br><strong>{}</strong> · {} · {} · \
         confidence {}%{}</summary>\n\n",
        escape_table_cell(&neutralise_model_text(&truncate_title(
            &finding.title,
            SUMMARY_TITLE_MAX_CHARS
        ))),
        severity_label(finding.severity),
        location_html,
        category_wire_name(finding.category),
        finding.confidence,
        confidence_note,
    );
    block.push_str(&format!(
        "**Finding — {}**\n\n",
        escape_table_cell(&neutralise_model_text(&finding.title))
    ));
    block.push_str(&neutralised(&finding.body));
    block.push_str("\n\n");
    if !finding.evidence.is_empty() {
        block.push_str("**Evidence**\n\n");
        for evidence in &finding.evidence {
            // Evidence paths are model-cited: neutralise, and
            // swap backticks so the code span cannot break out.
            let redacted_path =
                crate::review::engine::static_analysis::redact_all_credential_patterns(
                    &evidence.path,
                );
            let safe_path = neutralise_model_text(&redacted_path).replace('`', "'");
            match link {
                Some((repo, sha)) => {
                    let url = blob_url(
                        repo,
                        sha,
                        &redacted_path,
                        Some(evidence.line_start),
                        Some(evidence.line_end),
                    );
                    block.push_str(&format!(
                        "**[`{}:{}-{}`]({url})**\n\n```\n{}\n```\n\n",
                        safe_path,
                        evidence.line_start,
                        evidence.line_end,
                        neutralised(&evidence.snippet),
                    ));
                }
                None => {
                    block.push_str(&format!(
                        "`{}:{}-{}`\n\n```\n{}\n```\n\n",
                        safe_path,
                        evidence.line_start,
                        evidence.line_end,
                        neutralised(&evidence.snippet),
                    ));
                }
            }
        }
    }
    if let Some(repro) = &finding.repro {
        block.push_str(&format!(
            "**Repro ({}):**\n\n{}\n\n",
            repro_kind_label(repro.kind),
            neutralised(&repro.detail),
        ));
    }
    if let Some(remediation) = &finding.remediation {
        block.push_str(&format!(
            "**Remediation:**\n\n{}\n\n",
            neutralised(remediation)
        ));
    }
    block.push_str("</details>\n\n");
    block
}

pub(super) fn findings_in_severity_order(review: &Review) -> Vec<&Finding> {
    let mut ordered: Vec<&Finding> = review.findings.iter().collect();
    ordered.sort_by_key(|finding| match finding.severity {
        Severity::Blocking => 0u8,
        Severity::Warning => 1,
        Severity::Suggestion => 2,
    });
    ordered
}

/// Per-stage token figure for a spend-footer stage row:
/// the stage aggregate's reported total, else its
/// prompt/completion parts prefixed with a partial
/// qualifier (`≥`); `—` when the stage leg is absent or
/// reported nothing (never a fabricated zero). Totals are
/// normalized at meta build (`synth::stage_legs` drops a
/// subset/disjoint-sum total), so a rendered total is
/// complete. A leg with no total is known-incomplete —
/// some reporting response lacked a total, so the parts
/// may undercount the stage (a blind total-only call
/// contributes nothing to the parts) — hence the qualifier
/// rather than a bare figure.
pub(super) fn stage_token_cell(usage: Option<&crate::review::TokenUsage>) -> String {
    let Some(usage) = usage else {
        return "—".to_string();
    };
    if let Some(total) = usage.total_tokens {
        return crate::review::engine::usd::group_thousands(total);
    }
    let mut parts: Vec<String> = Vec::new();
    if let Some(prompt) = usage.prompt_tokens {
        parts.push(format!(
            "prompt {}",
            crate::review::engine::usd::group_thousands(prompt)
        ));
    }
    if let Some(completion) = usage.completion_tokens {
        parts.push(format!(
            "completion {}",
            crate::review::engine::usd::group_thousands(completion)
        ));
    }
    if parts.is_empty() {
        "—".to_string()
    } else {
        format!("≥ {}", parts.join(", "))
    }
}

/// Token figure for the footer: partial
/// iff any per-field count is below `usage_calls_total`.
/// Migrated rows carry `0/0` counts (denominator unknown) and
/// keep the legacy bare rendering — native v3 writers always
/// stamp real counts, so `total == 0` with usage present only
/// arises from migration.
pub(super) fn token_summary(meta: &RunMeta) -> String {
    let Some(usage) = &meta.usage else {
        return "—".to_string();
    };
    let total_calls = meta.usage_calls_total;
    let partial = total_calls > 0
        && (meta.usage_prompt_n < total_calls
            || meta.usage_completion_n < total_calls
            || meta.usage_total_n < total_calls);
    if let Some(total) = usage.total_tokens {
        return if partial {
            format!(
                "{} (partial sum over reporting calls)",
                crate::review::engine::usd::group_thousands(total)
            )
        } else {
            crate::review::engine::usd::group_thousands(total)
        };
    }
    let mut parts: Vec<String> = Vec::new();
    if let Some(prompt) = usage.prompt_tokens {
        if partial && total_calls > 0 {
            parts.push(format!(
                "prompt {} ({} of {})",
                crate::review::engine::usd::group_thousands(prompt),
                crate::review::engine::usd::group_thousands(u64::from(meta.usage_prompt_n)),
                crate::review::engine::usd::group_thousands(u64::from(total_calls))
            ));
        } else {
            parts.push(format!(
                "prompt {}",
                crate::review::engine::usd::group_thousands(prompt)
            ));
        }
    }
    if let Some(completion) = usage.completion_tokens {
        if partial && total_calls > 0 {
            parts.push(format!(
                "completion {} ({} of {})",
                crate::review::engine::usd::group_thousands(completion),
                crate::review::engine::usd::group_thousands(u64::from(meta.usage_completion_n)),
                crate::review::engine::usd::group_thousands(u64::from(total_calls))
            ));
        } else {
            parts.push(format!(
                "completion {}",
                crate::review::engine::usd::group_thousands(completion)
            ));
        }
    }
    if parts.is_empty() {
        "—".to_string()
    } else if partial && total_calls > 0 {
        format!("{} (partial sum over reporting calls)", parts.join(", "))
    } else if total_calls > 0 {
        format!("{} (reporting calls only)", parts.join(", "))
    } else {
        parts.join(", ")
    }
}
