//! Text helpers for the canonical v3 sticky renderer: severity
//! labels, escaping/neutralisation, links, card rendering, and
//! token figures.

use std::sync::OnceLock;

use regex::Regex;

use crate::review::{Category, Evidence, Finding, Review, RunMeta, Severity};

use super::marker::REVIEW_MARKER_PREFIX;

pub(super) struct CardRenderContext<'a> {
    pub repo_full_name: Option<&'a str>,
    pub reviewed_head_sha: &'a str,
    pub is_fork: bool,
}

pub(super) fn count_word(n: usize, singular: &'static str, plural: &'static str) -> &'static str {
    if n == 1 {
        singular
    } else {
        plural
    }
}

fn severity_label(severity: Severity) -> &'static str {
    match severity {
        Severity::Blocking => "Blocking",
        Severity::Warning => "Warning",
        Severity::Suggestion => "Suggestion",
    }
}

fn severity_emoji(severity: Severity) -> &'static str {
    match severity {
        Severity::Blocking => "🔴",
        Severity::Warning => "🟠",
        Severity::Suggestion => "🟡",
    }
}

pub(super) fn category_display_name(category: Category) -> &'static str {
    match category {
        Category::Correctness => "Correctness",
        Category::Security => "Security",
        Category::Performance => "Performance",
        Category::ApiCompat => "API compatibility",
        Category::Tests => "Tests",
        Category::Docs => "Documentation",
        Category::Style => "Style",
        Category::Other => "Other",
    }
}

pub(super) fn confidence_display(confidence: u8) -> String {
    if confidence >= 70 {
        format!("High confidence ({confidence}%)")
    } else if confidence >= 40 {
        format!("Moderate confidence ({confidence}%) - worth a closer look")
    } else {
        format!("Low confidence ({confidence}%) - worth double-checking")
    }
}

pub(super) fn code_fence_lang(path: &str) -> &'static str {
    let base = path.rsplit('/').next().unwrap_or(path);
    match base {
        "Dockerfile" => return "dockerfile",
        "Makefile" | "GNUmakefile" => return "makefile",
        "CMakeLists.txt" => return "cmake",
        _ => {}
    }
    let Some((_, ext)) = base.rsplit_once('.') else {
        return "";
    };
    match ext.to_ascii_lowercase().as_str() {
        "rs" => "rust",
        "py" | "pyi" => "python",
        "js" | "mjs" | "cjs" => "javascript",
        "ts" | "mts" | "cts" => "typescript",
        "tsx" => "tsx",
        "jsx" => "jsx",
        "go" => "go",
        "java" => "java",
        "kt" | "kts" => "kotlin",
        "rb" => "ruby",
        "sh" | "bash" | "zsh" => "bash",
        "sql" => "sql",
        "json" => "json",
        "yaml" | "yml" => "yaml",
        "toml" => "toml",
        "xml" => "xml",
        "html" | "htm" => "html",
        "css" => "css",
        "scss" => "scss",
        "md" => "markdown",
        "c" | "h" => "c",
        "cc" | "cpp" | "cxx" | "hpp" | "hh" => "cpp",
        "cs" => "csharp",
        "swift" => "swift",
        "php" => "php",
        "lua" => "lua",
        "tf" | "tfvars" => "hcl",
        "ini" | "cfg" => "ini",
        "env" => "bash",
        "proto" => "protobuf",
        _ => "",
    }
}

pub(super) fn evidence_requires_redacted_fallback(finding: &Finding, evidence: &Evidence) -> bool {
    let redact = crate::review::engine::static_analysis::redact_all_credential_patterns;
    evidence.snippet.contains("\u{00ab}redacted\u{00bb}")
        || redact(&evidence.snippet) != evidence.snippet
        || redact(&evidence.path) != evidence.path
        || crate::review::engine::prep::is_secret_path(&evidence.path)
        || crate::review::engine::static_analysis::is_secret_rule(&finding.source_finder)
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

/// Escape text placed directly inside HTML elements so model output cannot
/// break tags or lose Rust generics like `Vec<String>`.
pub(super) fn escape_html_text(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Escape a table cell: pipes would break the grid, newlines would
/// break the row. Model-supplied text never reaches the grid raw.
pub(super) fn escape_table_cell(text: &str) -> String {
    let redacted = crate::review::engine::static_analysis::redact_all_credential_patterns(text);
    neutralise_model_text(&redacted)
        .replace('`', "'")
        .replace('|', "\\|")
        .replace(['\n', '\r'], " ")
}

/// Neutralise model-supplied text for embedding in sticky comments and
/// check-run summaries: breaks caduceus markers, structural/formatting HTML
/// tags (excluding single-letter generics like `<T>`), mentions, and links.
pub(super) fn neutralise_model_text(text: &str) -> String {
    static HTML_TAG_RE: OnceLock<Regex> = OnceLock::new();
    static MENTION_RE: OnceLock<Regex> = OnceLock::new();
    static SCHEME_RE: OnceLock<Regex> = OnceLock::new();
    static WWW_RE: OnceLock<Regex> = OnceLock::new();
    static MAILTO_RE: OnceLock<Regex> = OnceLock::new();

    let html_tag = HTML_TAG_RE.get_or_init(|| {
        Regex::new(
            r"(?i)<(/?(?:details|summary|img|picture|source|h[1-6]|sub|sup|strong|em|code|pre|br|hr|div|blockquote|table|thead|tbody|tr|td|th)(?:\s|/|>|$)|/?a(?:\s|/|>|$))",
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

/// Redact credential patterns, neutralise markers/HTML/links, and sanitise
/// code fences for untrusted model text.
pub(crate) fn neutralised(text: &str) -> String {
    let redacted = crate::review::engine::static_analysis::redact_all_credential_patterns(text);
    crate::worker::prompt::sanitise_fences(&neutralise_model_text(&redacted))
}

/// Strip a leading case-insensitive `incomplete review:` prefix so the alert
/// lead never doubles up.
pub(crate) fn bare_degraded_note(note: &str) -> &str {
    const PREFIX: &str = "incomplete review:";
    let trimmed = note.trim_start();
    match trimmed.get(..PREFIX.len()) {
        Some(head) if head.eq_ignore_ascii_case(PREFIX) => trimmed[PREFIX.len()..].trim_start(),
        _ => trimmed,
    }
}

// Wire notes stay raw for dedup; only the alert renders this wording.
pub(super) fn human_degraded_note(bare: &str) -> String {
    let trimmed = bare.trim();
    let without_tail = trimmed
        .strip_suffix("; findings emitted in a final pass")
        .unwrap_or(trimmed)
        .trim();
    let (core, checks) = match without_tail.rfind(" (") {
        Some(idx) if without_tail.ends_with(')') => {
            let inner = without_tail[idx + 2..without_tail.len() - 1].trim();
            match inner.strip_suffix(" lanes") {
                Some(n) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => {
                    let word = if n == "1" { "check" } else { "checks" };
                    (without_tail[..idx].trim(), format!(" ({n} {word})"))
                }
                _ => (without_tail, String::new()),
            }
        }
        _ => (without_tail, String::new()),
    };
    let done = format!("before finishing{checks}; results only cover the files checked so far.");
    match core {
        "context window prompt limit reached" => {
            format!("hit the model's context limit {done}")
        }
        "wall-clock deadline reached" => format!("hit the time limit {done}"),
        "token budget exhausted" | "shared review token pool drained" => {
            format!("hit the token budget {done}")
        }
        "USD budget exhausted" | "shared review USD ceiling reached" => {
            format!("hit the spend limit {done}")
        }
        "round budget exhausted" => format!("hit the step limit {done}"),
        "tool-call budget exhausted" => format!("hit the tool-call limit {done}"),
        "tool-byte budget exhausted" => format!("hit the file-reading limit {done}"),
        "repeated tool calls with no progress" | "no new evidence across consecutive rounds" => {
            format!("stopped early after no new findings emerged{checks}; results only cover the files checked so far.")
        }
        _ => trimmed.replace('\u{2014}', "-"),
    }
}

/// Prefix every line of multi-line neutralised callout text with `> ` so
/// model newlines cannot break out of the blockquote.
fn render_blockquote_callout(label: &str, detail: &str) -> String {
    let mut out = String::new();
    let mut lines = detail.lines();
    if let Some(first) = lines.next() {
        out.push_str(&format!("> **{label}** {first}\n"));
        for line in lines {
            if line.is_empty() {
                out.push_str(">\n");
            } else {
                out.push_str(&format!("> {line}\n"));
            }
        }
    } else {
        out.push_str(&format!("> **{label}**\n"));
    }
    out.push('\n');
    out
}

fn encode_path_segment(segment: &str) -> String {
    // Defuse dot segments so a literal "." or ".." cannot resolve outside the tree.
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

fn location_line_suffix(finding: &Finding) -> String {
    match (finding.line, finding.line_end) {
        (Some(line), Some(end)) if end > line => format!(":{line}-{end}"),
        (Some(line), _) => format!(":{line}"),
        (None, _) => String::new(),
    }
}

fn evidence_line_anchor(evidence: &Evidence) -> String {
    if evidence.line_end > evidence.line_start {
        format!("#L{}-L{}", evidence.line_start, evidence.line_end)
    } else {
        format!("#L{}", evidence.line_start)
    }
}

fn repro_kind_label(kind: crate::review::ReproKind) -> &'static str {
    match kind {
        crate::review::ReproKind::Test => "test",
        crate::review::ReproKind::Command => "command",
        crate::review::ReproKind::Scenario => "scenario",
        crate::review::ReproKind::None => "none",
    }
}

fn finding_safe_location(finding: &Finding) -> Option<String> {
    let path = finding.path.as_deref()?;
    let redacted = crate::review::engine::static_analysis::redact_all_credential_patterns(path);
    let loc_text = format!("{redacted}{}", location_line_suffix(finding));
    Some(escape_html_text(
        &neutralise_model_text(&loc_text)
            .replace('`', "'")
            .replace(['\n', '\r'], " ")
            .replace('\u{2014}', "-"),
    ))
}

fn safe_html_title(title: &str) -> String {
    let redacted = crate::review::engine::static_analysis::redact_all_credential_patterns(title);
    escape_html_text(
        &neutralise_model_text(&redacted)
            .replace(['\n', '\r'], " ")
            .replace('\u{2014}', "-"),
    )
}

fn render_evidence_card(
    finding: &Finding,
    evidence: &Evidence,
    ctx: &CardRenderContext<'_>,
) -> String {
    let redacted_path =
        crate::review::engine::static_analysis::redact_all_credential_patterns(&evidence.path);
    let safe_path = escape_html_text(
        &neutralise_model_text(&redacted_path)
            .replace('`', "'")
            .replace(['\n', '\r'], " "),
    );
    let anchor = evidence_line_anchor(evidence);
    let valid_bounds = evidence.line_start > 0 && evidence.line_end >= evidence.line_start;
    let must_redact = evidence_requires_redacted_fallback(finding, evidence);

    let mut out =
        format!("<details open>\n<summary><code>{safe_path}{anchor}</code></summary>\n\n");
    if !must_redact && !ctx.is_fork && valid_bounds {
        if let Some(repo) = ctx.repo_full_name {
            let url = blob_url(
                repo,
                ctx.reviewed_head_sha,
                &redacted_path,
                Some(evidence.line_start),
                Some(evidence.line_end),
            );
            out.push_str(&format!("{url}\n\n</details>\n\n"));
            return out;
        }
    }
    let lang = code_fence_lang(&redacted_path);
    out.push_str(&format!(
        "```{lang}\n{}\n```\n\n",
        neutralised(&evidence.snippet)
    ));
    if must_redact {
        out.push_str("<sub><em>Snippet redacted for safety</em></sub>\n\n");
    }
    out.push_str("</details>\n\n");
    out
}

fn render_finding_meta_line(finding: &Finding, ctx: &CardRenderContext<'_>) -> String {
    let mut parts = vec![
        category_display_name(finding.category).to_string(),
        confidence_display(finding.confidence),
    ];
    if let Some(safe_loc) = finding_safe_location(finding) {
        let rendered_loc = if !ctx.is_fork {
            match ctx
                .repo_full_name
                .and_then(|repo| finding_blob_url(finding, repo, ctx.reviewed_head_sha))
            {
                Some(url) => format!("<a href=\"{url}\"><code>{safe_loc}</code></a>"),
                None => format!("<code>{safe_loc}</code>"),
            }
        } else {
            format!("<code>{safe_loc}</code>")
        };
        parts.push(rendered_loc);
    }
    format!("<sub>{}</sub>\n\n", parts.join(" · "))
}

fn render_finding_body_sections(out: &mut String, finding: &Finding, ctx: &CardRenderContext<'_>) {
    out.push_str(&neutralised(&finding.body));
    out.push_str("\n\n");
    for evidence in &finding.evidence {
        out.push_str(&render_evidence_card(finding, evidence, ctx));
    }
    if let Some(remediation) = &finding.remediation {
        out.push_str(&render_blockquote_callout(
            "Remediation:",
            &neutralised(remediation),
        ));
    }
    if let Some(repro) = &finding.repro {
        let label = format!("Repro ({}):", repro_kind_label(repro.kind));
        out.push_str(&render_blockquote_callout(
            &label,
            &neutralised(&repro.detail),
        ));
    }
    out.push_str(&render_finding_meta_line(finding, ctx));
}

pub(super) fn render_primary_card(
    finding: &Finding,
    ctx: &CardRenderContext<'_>,
    open: bool,
) -> String {
    let open_tag = if open { "<details open>" } else { "<details>" };
    let emoji = severity_emoji(finding.severity);
    let label = severity_label(finding.severity);
    let title = safe_html_title(&finding.title);
    let summary = match finding_safe_location(finding) {
        Some(safe_loc) => {
            format!("{emoji} <strong>{label} · {title}</strong> · <code>{safe_loc}</code>")
        }
        None => format!("{emoji} <strong>{label} · {title}</strong>"),
    };
    let mut out = format!("{open_tag}\n<summary>{summary}</summary>\n\n");
    render_finding_body_sections(&mut out, finding, ctx);
    out.push_str("</details>\n\n");
    out
}

pub(super) fn render_drawer_finding_item(
    finding: &Finding,
    ctx: &CardRenderContext<'_>,
    show_severity_badge: bool,
) -> String {
    let mut out = if show_severity_badge {
        format!(
            "<h4>{} {} · {}</h4>\n\n",
            severity_emoji(finding.severity),
            severity_label(finding.severity),
            safe_html_title(&finding.title),
        )
    } else {
        format!("<h4>{}</h4>\n\n", safe_html_title(&finding.title))
    };
    render_finding_body_sections(&mut out, finding, ctx);
    out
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

/// Per-stage token figure for spend rows: reported total, else `≥` partial
/// prompt/completion sum, else `-` when absent.
pub(super) fn stage_token_cell(usage: Option<&crate::review::TokenUsage>) -> String {
    let Some(usage) = usage else {
        return "-".to_string();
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
        "-".to_string()
    } else {
        format!("≥ {}", parts.join(", "))
    }
}

/// Pooled token figure for spend totals; marks partial sums when reporting
/// call counts fall below `usage_calls_total`.
pub(super) fn token_summary(meta: &RunMeta) -> String {
    let Some(usage) = &meta.usage else {
        return "-".to_string();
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
        "-".to_string()
    } else if partial && total_calls > 0 {
        format!("{} (partial sum over reporting calls)", parts.join(", "))
    } else if total_calls > 0 {
        format!("{} (reporting calls only)", parts.join(", "))
    } else {
        parts.join(", ")
    }
}
