//! Sticky PR comment publication for Auto Review (
//! — `docs/architecture/auto-review.md`;).
//!
//! One comment per PR carries the current review verdict. Ownership:
//! `ReviewState.sticky_comment_id` is authoritative; a marker search
//! over the PR's comment list is the recovery fallback (crash-heal and
//! gone-state A).
//!
//! The renderer ([`render_sticky_comment`]) is pure and deterministic:
//! the same [`RenderInput`] always produces byte-identical output. It
//! reserves the header (generation-tagged marker, verdict heading,
//! reviewed SHA, stale-revision notice, update banner (re-publications
//! in `update` mode only)) first and NEVER front-truncates — only
//! findings are dropped from the tail, inside a hard byte budget.
//!
//! [`publish`] owns the four gone-states: a deleted comment
//! (A) is recovered via marker search; a vanished PR (B), a
//! closed-unmerged PR (C), and a merged PR (D, when
//! `cancel_on_merge`) are quiet skips. With `cancel_if_merged:
//! false`, merged PRs still publish. The stale-generation
//! suppression decision itself belongs to the Finalizer — this
//! module takes the current [`ReviewState`] in and returns a
//! [`StickyOutcome`] out; it never touches the store, so the
//! `review_generation` CAS guard stays with the finalizer.

use serde::Deserialize;
use url::Url;

use crate::github::issue::COMMENTS_PER_PAGE;
use crate::github::link_header::{last_url_from_link_header, next_url_from_link_header};
use crate::github::merge_detect::MergeStatus;
use crate::github::pr::{create_pr_comment, update_pr_comment};
use crate::github::{check_voice_or_error, Client, Response, VoiceChannel, ACCEPT_VALUE};
use crate::infra::config::{Config, PublicationMode};
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::review::{
    category_wire_name, Finding, FindingV3, Review, ReviewState, ReviewV3, RunMetaV3, Severity,
    Verdict,
};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// The one-per-PR auto-review marker. Hidden HTML comment,
/// no run id — exactly one sticky comment per PR, not per run, so
/// marker adoption works across runs. Pre- publications carry this
/// UNTAGGED form; new publications carry the generation tag
/// ([`marker_for_generation`]) and parse as generation N (untagged
/// legacy comments parse as generation 0).
pub const REVIEW_MARKER: &str = "<!-- caduceus-auto-review -->";

/// Generation-tagged marker: `<!-- caduceus-auto-review
/// gen=N -->`. New publications always carry the tag; update-mode
/// PATCHes rewrite the body whole, so the tag advances for free.
/// Pre- comments carry the untagged marker and parse as gen 0.
pub fn marker_for_generation(generation: u64) -> String {
    format!("<!-- caduceus-auto-review gen={generation} -->")
}

/// Generation-tagged marker for the hybrid mode's notify lane
/// (`update_notify_on_change`): `<!-- caduceus-auto-review-notify
/// gen=N -->`. Distinct from the sticky marker so the notify
/// lane's gen-exact adoption can tell its own comments apart
/// from the sticky carrying the same generation's body — with
/// one shared marker, the sticky (older comment) would always
/// win the gen-exact search and a crashed notify create would
/// look done. The sticky `Latest` scan skips bodies carrying
/// this marker (see [`REVIEW_MARKER_PREFIX`] note below).
pub fn notify_marker_for_generation(generation: u64) -> String {
    format!("<!-- caduceus-auto-review-notify gen={generation} -->")
}

/// Hard cap on the rendered sticky body. Matches the validator's
/// `DEFAULT_COMMENT_MAX_BYTES` (`src/finalize/voice.rs`) and GitHub's
/// documented 65,536-byte comment limit.
pub const STICKY_COMMENT_MAX_BYTES: usize = 65_536;

/// Pagination cap for the rerun listener's comment scan (its
/// own budget guard). The sticky marker search no longer caps:
/// exact-generation targets search last-page-first and `Latest`
/// scans the full Link chain, so a long-lived PR's comment
/// count can no longer wedge publication (previously a hard
/// error past 20 pages).
pub const STICKY_MARKER_SEARCH_MAX_PAGES: usize = 20;

/// The marker prefix shared by the untagged legacy marker
/// ([`REVIEW_MARKER`]) and every generation-tagged marker
/// ([`marker_for_generation`]). The scan matches on this prefix so a
/// tagged comment remains discoverable.
const REVIEW_MARKER_PREFIX: &str = "<!-- caduceus-auto-review";

/// Prefix of the hybrid notify-lane marker
/// ([`notify_marker_for_generation`]). The sticky `Latest` scan
/// skips bodies carrying it: a notify comment is history, never
/// the adoptable sticky, even though the text contains
/// [`REVIEW_MARKER_PREFIX`] as a substring.
const NOTIFY_MARKER_PREFIX: &str = "<!-- caduceus-auto-review-notify";

/// Truncation notice appended when at least one finding was dropped.
/// Reserved in every render's budget so it can always be appended.
const TRUNCATION_NOTICE: &str = "_Additional findings truncated to fit the comment size limit._\n";

/// Byte reserve for the collapsed-section omission note
/// (`[N more below-threshold finding(s) omitted: sticky size
/// cap]`): the note's worst-case length at the 100-finding
/// merge cap, reserved alongside the collapsed heading so
/// the note always fits when some collapsed findings are
/// omitted (#829 F1).
const COLLAPSED_NOTE_RESERVE: usize = 96;

// ---------------------------------------------------------------------------
// Renderer (pure)
// ---------------------------------------------------------------------------

/// Inputs to the sticky-comment renderer. All fields the renderer needs
/// to reserve header space and detect staleness; none of the gone-state
/// or HTTP machinery (those live on [`publish`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderInput<'a> {
    /// The validated review to publish. Failure results never reach the
    /// renderer — the caller finalizes `ExecutionStatus::Success`
    /// reviews only.
    pub review: &'a Review,
    /// Head SHA the review was run against (identity, frozen at
    /// discovery).
    pub reviewed_head_sha: &'a str,
    /// The PR's current head SHA at publication time. When this differs
    /// from `reviewed_head_sha`, the renderer emits the stale-revision
    /// notice (stale results still publish with the reviewed
    /// SHA noted).
    pub current_head_sha: Option<&'a str>,
    /// The completing run's `review_generation` — 1 on first
    /// publication. Any generation > 1 renders the update banner in
    /// `update` mode: the sticky comment is edited in
    /// place, so the banner is the at-a-glance signal that the review
    /// was re-run for a new commit. In `new_comment` mode the banner
    /// is suppressed at every generation — the fresh
    /// comment IS the visibility.
    pub review_generation: u64,
    /// How this review generation reaches the PR:
    /// `Update` PATCHes the single sticky comment in place (and
    /// renders the banner on re-publication); `NewComment`
    /// publishes a fresh comment per generation and suppresses the
    /// banner; `UpdateNotifyOnChange` PATCHes like `Update`
    /// (banner included) plus a notify comment on verdict change.
    /// Set once by the finalizer from `cfg.auto_review()`;
    /// `publish` never re-derives the mode from config — the rendered
    /// body's banner presence and the publish branch must agree
    /// byte-for-byte.
    pub publication_mode: PublicationMode,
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

/// Render the sticky comment body. Pure and deterministic: the same
/// [`RenderInput`] always produces byte-identical output (
/// "re-publishing the same result is byte-identical").
///
/// Layout (fixed order — header reserved first, never front-truncated):
///
/// 1. Generation-tagged head marker ([`marker_for_generation`] —
///    `<!-- caduceus-auto-review gen=N -->`).
/// 2. Blank line.
/// 3. Update banner (only when `review_generation > 1` AND the
///    mode renders it ([`renders_update_banner`]: `update` and
///    the hybrid's sticky lane), /#394): a
///    `> [!IMPORTANT]` alert panel naming the reviewed short SHA and
///    the generation, so an in-place edit is visible at a glance. In
///    `new_comment` mode the banner never renders — the fresh comment
///    per generation is the visibility.
/// 4. PASS/FAIL heading line (derived from `review.verdict`).
/// 5. Reviewed SHA line.
/// 6. Stale-revision notice line (only when `current_head_sha` is
///    `Some` and differs from `reviewed_head_sha`).
/// 7. Summary.
/// 8. Findings in severity order (Blocking → Warning → Suggestion,
///    stable within severity = persisted `findings` order). Consumption
///    stops when the next finding would overflow the remaining budget.
/// 9. Truncation notice (only when at least one finding was dropped).
/// 10. Blank line, then the generation-tagged marker again (tail
///     marker).
///
/// The total is bounded by [`STICKY_COMMENT_MAX_BYTES`]. Only findings
/// (and, in the pathological over-cap-summary case, the summary tail)
/// are dropped — never the header.
pub fn render_sticky_comment(input: &RenderInput<'_>) -> String {
    let review = input.review;
    let heading = match review.verdict {
        Verdict::Pass => "## Auto review: PASS",
        Verdict::Fail => "## Auto review: FAIL",
    };
    let marker = marker_for_generation(input.review_generation);

    let mut head = String::new();
    head.push_str(&marker);
    head.push_str("\n\n");
    // Update banner: re-publications edit the comment in
    // place, so the banner is the at-a-glance signal. Pushed onto
    // `head` BEFORE the reserve computation below, which makes it
    // part of the never-front-truncated header with zero budget-math
    // changes. In `new_comment` mode the banner NEVER
    // renders — the fresh comment per generation is the visibility.
    if input.review_generation > 1 && renders_update_banner(input.publication_mode) {
        head.push_str(&format!(
            "> [!IMPORTANT] Updated for commit `{}` (review generation {})\n\n",
            short_sha(input.reviewed_head_sha),
            input.review_generation
        ));
    }
    head.push_str(heading);
    head.push('\n');
    head.push_str("Reviewed SHA: ");
    head.push_str(input.reviewed_head_sha);
    head.push('\n');
    if let Some(current) = input.current_head_sha {
        if current != input.reviewed_head_sha {
            head.push_str("> Stale revision: this review covers ");
            head.push_str(input.reviewed_head_sha);
            head.push_str(" but the pull request head is now ");
            head.push_str(current);
            head.push_str(".\n");
        }
    }

    // Reserve: head + truncation notice (even when unused, so the
    // notice can always be appended) + tail marker + surrounding
    // newlines.
    let reserved = head.len() + TRUNCATION_NOTICE.len() + marker.len() + 2;
    let mut remaining = STICKY_COMMENT_MAX_BYTES.saturating_sub(reserved);

    let mut out = String::with_capacity(head.len() + review.summary.len());
    out.push_str(&head);

    // Summary + separating blank line. Tail-truncated at a char
    // boundary if it alone would overflow; the header is never touched.
    let summary_len = review.summary.len() + 2;
    let mut summary_clipped = false;
    if summary_len > remaining {
        summary_clipped = true;
        let separator = remaining.min(2);
        push_char_bounded(&mut out, &review.summary, remaining - separator);
        for _ in 0..separator {
            out.push('\n');
        }
        remaining = 0;
    } else {
        out.push_str(&review.summary);
        out.push_str("\n\n");
        remaining -= summary_len;
    }

    let mut dropped = false;
    for finding in findings_in_severity_order(review) {
        let block = render_finding(finding);
        if block.len() > remaining {
            dropped = true;
            break;
        }
        out.push_str(&block);
        remaining -= block.len();
    }
    // The truncation notice fires when ANY content was dropped — a
    // clipped summary or an unconsumed finding (AC2's "truncation note
    // present" is a property of the render, not only of findings).
    if dropped || summary_clipped {
        out.push_str(TRUNCATION_NOTICE);
    }
    out.push('\n');
    out.push_str(&marker);
    out.push('\n');
    out
}

/// Findings in renderer consumption order: Blocking → Warning →
/// Suggestion, stable within severity (stable sort preserves the
/// persisted `findings` order, which is load-bearing for byte-identical
/// re-publication —).
pub(crate) fn findings_in_severity_order(review: &Review) -> Vec<&Finding> {
    let mut ordered: Vec<&Finding> = review.findings.iter().collect();
    ordered.sort_by_key(|finding| match finding.severity {
        Severity::Blocking => 0u8,
        Severity::Warning => 1,
        Severity::Suggestion => 2,
    });
    ordered
}

/// One finding rendered to the fixed block template. The trailing
/// blank line keeps blocks self-contained and the render deterministic.
fn render_finding(finding: &Finding) -> String {
    let mut block = String::new();
    block.push_str("### ");
    block.push_str(&finding.title);
    block.push_str("\n\n");
    block.push_str(&finding.body);
    block.push_str("\n\n");
    if let Some(path) = &finding.path {
        match finding.line {
            Some(line) => {
                block.push_str(&format!("`{path}:{line}`\n\n"));
            }
            None => {
                block.push_str(&format!("`{path}`\n\n"));
            }
        }
    }
    if let Some(remediation) = &finding.remediation {
        block.push_str(&format!("**Remediation:** {remediation}\n\n"));
    }
    block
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
/// (`src/cli/review.rs::short_sha`); kept private so the renderer
/// stays self-contained.
fn short_sha(sha: &str) -> &str {
    if sha.len() > 12 && sha.is_char_boundary(12) {
        &sha[..12]
    } else {
        sha
    }
}

// ---------------------------------------------------------------------------
// Canonical v3 renderer (pure) — Phase 1 §1.7 shape, Phase 2 canonical
// ---------------------------------------------------------------------------

/// Inputs to the canonical v3 sticky renderer. Mirrors [`RenderInput`] field
/// for field; `meta` is the native engine provenance (`None` in
/// unit tests that only pin layout).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderInputV3<'a> {
    pub review: &'a ReviewV3,
    pub meta: Option<&'a RunMetaV3>,
    pub reviewed_head_sha: &'a str,
    pub current_head_sha: Option<&'a str>,
    pub review_generation: u64,
    pub publication_mode: PublicationMode,
    /// `"owner/repo"` slug enabling code-browser links at the
    /// reviewed SHA; `None` keeps plain-text locations.
    pub repo_full_name: Option<&'a str>,
    /// Whether the Spend & tokens footer renders (config
    /// `auto_review.show_spend`, default off). The
    /// engine/tool-call provenance line renders either way
    /// when `meta` is present.
    pub show_spend: bool,
    /// Display-only confidence collapse threshold (config
    /// `auto_review.min_display_confidence`): persisted
    /// findings below it render inside one collapsed section
    /// after the table/details; `None` = show all (#829).
    pub min_display_confidence: Option<u8>,
}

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
fn format_duration(meta: &RunMetaV3) -> Option<String> {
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
fn escape_table_cell(text: &str) -> String {
    // Display-boundary credential redaction (N3): paths and
    // titles render through here; a credential-shaped filename
    // component must not publish even though the same name is
    // visible in the PR file list.
    let redacted = crate::review::engine::static_analysis::redact_all_credential_patterns(text);
    neutralise_model_text(&redacted)
        .replace('`', "'")
        .replace('|', "\\|")
        .replace(['\n', '\r'], " ")
}

/// Neutralise model-supplied text for embedding in the sticky:
/// the caduceus marker prefix and any `</details>` closer are
/// broken with a zero-width space so finding text can neither
/// fake a sticky marker nor close a details block early.
/// ASCII-case-insensitive search returning a byte offset into
/// `haystack` itself. Needles here are pure ASCII, and ASCII
/// bytes never occur inside a multibyte UTF-8 sequence, so the
/// returned offset (and offset + needle len) always land on
/// char boundaries. Searching a `to_lowercase()` copy instead
/// would be unsound: lowercasing can change byte lengths
/// (e.g. U+212A → 'k'), shifting offsets into mid-char
/// positions of the original (security round 3 audit).
fn find_ascii_case_insensitive(haystack: &str, needle: &str) -> Option<usize> {
    let (h, n) = (haystack.as_bytes(), needle.as_bytes());
    if n.is_empty() || h.len() < n.len() {
        return None;
    }
    h.windows(n.len())
        .position(|window| window.eq_ignore_ascii_case(n))
}

fn neutralise_model_text(text: &str) -> String {
    let marked = text.replace(REVIEW_MARKER_PREFIX, "<!--\u{200b}caduceus-auto-review");
    // Break every HTML-tag shape that could reshape the
    // comment structure: early `</details>`/`</summary>`
    // closers and nested `<details>` openers alike (S-M2).
    let mut out = marked;
    for needle in [
        "</details>",
        "</details >",
        "</details/>",
        "<details>",
        "<details/>",
        "<details ",
        "</summary>",
        "</summary >",
        "</summary/>",
        "<summary>",
        "<summary ",
        "<summary/>",
    ] {
        let mut rebuilt = String::with_capacity(out.len());
        let mut rest = out.as_str();
        while let Some(pos) = find_ascii_case_insensitive(rest, needle) {
            rebuilt.push_str(&rest[..pos]);
            rebuilt.push_str(&format!("<\u{200b}{}", &needle[1..]));
            rest = &rest[pos + needle.len()..];
        }
        rebuilt.push_str(rest);
        out = rebuilt;
    }
    out
}

/// Details-block text preparation (v3 renderer only — the v1
/// renderer never calls this): extended credential-pattern
/// redaction first (mirroring [`escape_table_cell`]'s order),
/// then marker/HTML neutralisation and fence sanitisation.
/// The redaction is load-bearing for migrated v1/v2 rows,
/// whose text was minted under the pre-extension narrow set
/// and reaches this renderer verbatim via migration (B1).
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
fn finding_blob_url(finding: &FindingV3, repo: &str, sha: &str) -> Option<String> {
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
fn location_line_suffix(finding: &FindingV3) -> String {
    match (finding.line, finding.line_end) {
        (Some(line), Some(end)) if end > line => format!(":{line}-{end}"),
        (Some(line), _) => format!(":{line}"),
        (None, _) => String::new(),
    }
}

fn finding_location(finding: &FindingV3) -> String {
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
fn finding_location_table(finding: &FindingV3) -> String {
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
/// terminate the GFM table after row 1, spec M11).
fn render_finding_row_v3(finding: &FindingV3, link: Option<(&str, &str)>) -> String {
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
/// finding appears in both or neither.
fn render_finding_details_v3(finding: &FindingV3, link: Option<(&str, &str)>) -> String {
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
    let mut block = format!(
        "<details><summary><strong>{}</strong><br><strong>{}</strong> · {} · {} · confidence {}%</summary>\n\n",
        escape_table_cell(&neutralise_model_text(&truncate_title(
            &finding.title,
            SUMMARY_TITLE_MAX_CHARS
        ))),
        severity_label(finding.severity),
        location_html,
        category_wire_name(finding.category),
        finding.confidence,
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
            // swap backticks so the code span cannot break out
            // (security M2).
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

fn findings_in_severity_order_v3(review: &ReviewV3) -> Vec<&FindingV3> {
    let mut ordered: Vec<&FindingV3> = review.findings.iter().collect();
    ordered.sort_by_key(|finding| match finding.severity {
        Severity::Blocking => 0u8,
        Severity::Warning => 1,
        Severity::Suggestion => 2,
    });
    ordered
}

/// Per-stage token figure for a spend-footer stage row
/// (#682): the stage aggregate's reported total, else its
/// prompt/completion parts prefixed with a partial
/// qualifier (`≥`); `—` when the stage leg is absent or
/// reported nothing (never a fabricated zero). Totals are
/// normalized at meta build (`synth::stage_legs` drops a
/// subset/disjoint-sum total), so a rendered total is
/// complete. A leg with no total is known-incomplete —
/// some reporting response lacked a total, so the parts
/// may undercount the stage (a blind total-only call
/// contributes nothing to the parts) — hence the qualifier
/// rather than a bare figure (gen-3 #802, option C).
fn stage_token_cell(usage: Option<&crate::review::TokenUsage>) -> String {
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

/// Token figure for the footer (WA-1 display rule): partial
/// iff any per-field count is below `usage_calls_total`.
/// Migrated rows carry `0/0` counts (denominator unknown) and
/// keep the legacy bare rendering — native v3 writers always
/// stamp real counts, so `total == 0` with usage present only
/// arises from migration.
fn token_summary(meta: &RunMetaV3) -> String {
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

/// Render the canonical v3 sticky body beside the retained v1
/// renderer (the v2 renderer retired here: v1/v2 blobs migrate
/// to canonical v3 before rendering). Mockup A (verdict-first,
/// #723) shape: an emoji verdict heading carrying finding
/// counts, one muted meta line (short linked SHA, plus stopped
/// lanes only when a lane actually stopped), the unchanged
/// update banner and stale-revision notice, a degraded
/// `[!WARNING]` alert under the header when the run degraded,
/// then the summary, a three-column findings table with one
/// collapsible details block each (category + confidence ride
/// in the details summary), and a Spend & tokens footer table
/// whose Total row carries the pooled figures and whose
/// stage rows carry the per-stage legs (#682). Same byte
/// budget as
/// [`render_sticky_comment`]. Provisional labelling follows the
/// single WA-2 derivation ([`crate::review::is_provisional`]);
/// a meta-less render stays provisional.
pub fn render_sticky_comment_v3(input: &RenderInputV3<'_>) -> String {
    let review = input.review;
    let provisional = input
        .meta
        .map(|meta| crate::review::is_provisional(meta, &review.findings))
        .unwrap_or(true);
    // Verdict-first heading (Mockup A): emoji decoration with the
    // verdict word always present, finding counts riding the same
    // line, provisional suffix last. Counts describe the whole
    // review; budget-dropped findings still surface via the
    // truncation notice.
    let mut heading = match review.verdict {
        Verdict::Pass => "## ✅ Auto review: PASS".to_string(),
        Verdict::Fail => "## ❌ Auto review: FAIL".to_string(),
    };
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
    // Muted meta line (Mockup A): short linked SHA replaces the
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
    if let Some(current) = input.current_head_sha {
        if current != input.reviewed_head_sha {
            head.push_str("> Stale revision: this review covers ");
            head.push_str(input.reviewed_head_sha);
            head.push_str(" but the pull request head is now ");
            head.push_str(current);
            head.push_str(".\n");
        }
    }
    // Degraded state (Mockup A): one alert under the header —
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

    // Spend & tokens footer (Mockup A, #723): stage rows carry
    // the models plus their per-stage token/cached/USD legs
    // (#682, #811); absent legs render `—` (never zero), with
    // the pooled figures in the Total row. The Cost USD
    // column appears only when judged spend or a ceiling was
    // recorded. Below the table sit two compact lines (#811):
    // the cost budget at cents level and one pooled
    // Input/Output/Cached tokens line.
    // Rendered only when `input.show_spend` (config, default
    // off — figures stay in logs/capture); the
    // Engine/tool-calls/duration provenance line below renders
    // either way.
    let footer = input.meta.map(|meta| {
        let fmt_cents = crate::review::engine::usd::format_micro_usd_cents;
        let show_usd = meta.usd_ceiling_micro > 0 || meta.usd_pooled_micro > 0;
        let model_cell = |model: &Option<String>| match model {
            Some(model) => format!("`{}`", escape_table_cell(model)),
            None => "—".to_string(),
        };
        let mut footer = String::new();
        if input.show_spend {
            footer.push_str("\n### 💰 Spend & tokens\n\n");
            if show_usd {
                footer.push_str("| Stage | Model | Tokens | Cached | Cost USD |\n");
                footer.push_str("| --- | --- | --- | --- | --- |\n");
            } else {
                footer.push_str("| Stage | Model | Tokens | Cached |\n");
                footer.push_str("| --- | --- | --- | --- |\n");
            }
            // Stage cached cells share the pooled coverage
            // signal (gen-1 #815 warning): legs carry no
            // per-stage coverage bit, so every stage sum is
            // `~`-marked whenever any response lacked a
            // cache-read leg — the same condition that marks
            // the Total cell, keeping the table consistent.
            let cached_partial = meta.cached_read_incomplete_n > 0;
            let stage_row = |stage: &str,
                             model: &Option<String>,
                             usage: &Option<crate::review::TokenUsage>,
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
                if show_usd {
                    let usd = match usd_micro {
                        Some(micro) => format!("${}", fmt_cents(micro)),
                        None => "—".to_string(),
                    };
                    format!(
                        "| {stage} | {} | {tokens} | {cached} | {usd} |\n",
                        model_cell(model)
                    )
                } else {
                    format!(
                        "| {stage} | {} | {tokens} | {cached} |\n",
                        model_cell(model)
                    )
                }
            };
            footer.push_str(&stage_row(
                "Finder",
                &meta.finder_model,
                &meta.finder_usage,
                meta.finder_usd_micro,
            ));
            footer.push_str(&stage_row(
                "Verifier",
                &meta.verifier_model,
                &meta.verifier_usage,
                meta.verifier_usd_micro,
            ));
            footer.push_str(&stage_row(
                "Synth",
                &meta.synth_model,
                &meta.synth_usage,
                meta.synth_usd_micro,
            ));
            // Stamped pooled cached reads (#811): gated on
            // the Slice B stamp's presence, `~`-marked when
            // read coverage was incomplete. Shared by the
            // Total row and the tokens line below so the two
            // renderings cannot drift (gen-1 #815 suggestion).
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
            if show_usd {
                footer.push_str(&format!(
                    "| **Total** | | **{}** | **{}** | **${}** |\n",
                    token_summary(meta),
                    total_cached,
                    fmt_cents(meta.usd_pooled_micro)
                ));
            } else {
                footer.push_str(&format!(
                    "| **Total** | | **{}** | **{}** |\n",
                    token_summary(meta),
                    total_cached
                ));
            }
            footer.push('\n');
            // Compact cost budget line (#811): pooled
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
            // Compact pooled tokens line (#811): face
            // input/output per-field sums from the pooled
            // usage, plus the stamped cached reads (`~` when
            // read coverage was incomplete). Untracked
            // fields render `—`; the Cached segment appears
            // only when the Slice B stamp exists (migrated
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

    // Confidence collapse (#829): below-threshold findings
    // render inside one collapsed section after the
    // above-threshold details. Only the heading (+ omission-
    // note reserve) is reserved up front, so heading/count
    // always survives the byte cap (never a false "clean");
    // below-threshold details are admitted against the same
    // remaining budget at emit time (#829 F1 — a pre-rendered
    // full block could overflow the cap outright).
    // Code-browser link context (repo slug + reviewed SHA);
    // absent slug keeps plain-text locations.
    let link = input
        .repo_full_name
        .map(|repo| (repo, input.reviewed_head_sha));
    let ordered = findings_in_severity_order_v3(review);
    let (above, below, collapsed_heading): (Vec<&FindingV3>, Vec<&FindingV3>, Option<String>) =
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

    // Extended-redact before neutralising (B1): migrated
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
    // GFM an intervening HTML block terminates the table
    // (spec M11). Order within each section is severity order.
    let mut units: Vec<(String, String)> = Vec::new();
    // +1 charges the blank newline emitted between the table
    // and the details blocks when any unit is admitted (spec
    // M11 residual: exact-boundary renders must not overflow
    // the 64KiB voice cap by one byte). No thematic-break
    // separators between details blocks (Mockup A): the
    // bordered collapsed blocks separate themselves.
    let mut units_cost = TABLE_HEADER.len() + 1;
    let mut dropped = false;
    for finding in above {
        let row = render_finding_row_v3(finding, link);
        let details = render_finding_details_v3(finding, link);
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
        // bytes (#829 F1 residual). The header row is charged
        // only when units were actually emitted.
        let mut budget = remaining.saturating_sub(if units.is_empty() { 0 } else { units_cost });
        let mut admitted = 0usize;
        // The omission note is already reserved once, in
        // collapsed_reserve outside this budget; charging it
        // again here would drop findings that fit.
        for finding in below.iter() {
            let details = render_finding_details_v3(finding, link);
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

// ---------------------------------------------------------------------------
// Marker search (capped pagination)
// ---------------------------------------------------------------------------

/// One comment row from `/issues/{n}/comments` — only the fields the
/// marker scan needs.
#[derive(Debug, Deserialize)]
struct MarkerCommentWire {
    id: u64,
    body: Option<String>,
    #[serde(default)]
    user: Option<MarkerUserWire>,
}

#[derive(Debug, Deserialize)]
struct MarkerUserWire {
    #[serde(default)]
    login: String,
}

/// Publishing-identity filter for sticky adoption (S3.4a, bot
/// hygiene): under App identity only the bot's own comments are
/// adoptable — operator PAT stickies are orphaned by design
/// (never adopted, edited, or deleted) and the first bot
/// publication supersedes via create-new. Under static/PAT
/// identity the filter is `AnyAuthor` (pre-switch behaviour
/// unchanged).
///
/// Post-flip slice: the derivation is correct only when the
/// actual publisher is the App bot, which the §2.5 engine flip
/// establishes. Landing pre-flip would compare App-derived
/// identity against PAT-authored stickies and orphan every
/// sticky — land only after the flip per the Phase 3 freeze
/// rule (publish paths untouched during the cutover window).
///
/// S3.4b note: rerun-trust exclusion needs no derivation — it
/// excludes by payload account type (`sender.type == Bot`, a
/// superset of this bot), so this derivation stays S3.4a-local
/// (adoption filtering only).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdoptionIdentity {
    /// Static/PAT/no-auth publisher: adopt by marker only.
    AnyAuthor,
    /// App publisher: adopt only this login's comments.
    BotOnly(String),
}

impl AdoptionIdentity {
    /// Whether a comment authored by `login` may be adopted.
    /// A missing author (wire shapes without `user`) is
    /// adoptable only under `AnyAuthor` — under `BotOnly`,
    /// unprovable authorship fails closed to create-new.
    pub fn allows_author(&self, login: Option<&str>) -> bool {
        match self {
            AdoptionIdentity::AnyAuthor => true,
            AdoptionIdentity::BotOnly(bot) => login == Some(bot.as_str()),
        }
    }
}

/// Resolve the adoption identity for `client` (S3.4a identity
/// source: the active App credentials via
/// [`Client::bot_login`], never comment text).
pub async fn resolve_adoption_identity(client: &Client) -> CaduceusResult<AdoptionIdentity> {
    Ok(match client.bot_login().await? {
        Some(login) => AdoptionIdentity::BotOnly(login),
        None => AdoptionIdentity::AnyAuthor,
    })
}

/// What the marker scan is looking for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MarkerTarget {
    /// Adopt the marker-bearing comment with the HIGHEST generation
    /// tag (untagged = 0). First-seen wins on ties. Used by update
    /// mode (crash-heal / gone-state A): with N marker comments on a
    /// PR, "the sticky comment" is the latest generation.
    /// Notify-lane comments ([`notify_marker_for_generation`]) are
    /// never adopted here.
    Latest,
    /// The comment carrying exactly `gen=N`. Searched
    /// last-page-first (the newest generation sits at the end of
    /// the chronological list). Used by new_comment mode:
    /// exactly-once per generation.
    Generation(u64),
    /// The hybrid notify-lane comment carrying exactly
    /// `gen=N` under the notify marker. Same search shape as
    /// [`MarkerTarget::Generation`].
    NotifyGeneration(u64),
}

/// Parse the generation tag out of a marker-bearing body: the digits
/// after the first ` gen=` following the marker prefix. The untagged
/// legacy marker ([`REVIEW_MARKER`]) and any malformed tag parse as
/// generation 0.
fn marker_generation(body: &str) -> u64 {
    let Some(start) = body.find(REVIEW_MARKER_PREFIX) else {
        return 0;
    };
    let rest = &body[start + REVIEW_MARKER_PREFIX.len()..];
    let Some(after_tag) = rest.strip_prefix(" gen=") else {
        return 0;
    };
    let digits: String = after_tag
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().unwrap_or(0)
}

/// Find the existing sticky comment's id by scanning the PR's comment
/// list for the caduceus marker. No page cap: the scan always
/// terminates at the end of the Link chain, so a long-lived PR
/// (tens of thousands of comments) cannot wedge publication the
/// way the former 20-page hard error did.
///
/// * [`MarkerTarget::Generation`]`(n)` /
///   [`MarkerTarget::NotifyGeneration`]`(n)`: returns the comment
///   carrying exactly `gen=n` under the target's marker (`None` if
///   absent). Searched last-page-first when the first response
///   advertises `rel="last"` — the newest generation is
///   chronologically last, so the common case costs two requests
///   at any thread length; an absent target still scans every
///   page before returning `None` (the create path's proof).
/// * [`MarkerTarget::Latest`]: returns the sticky-marker comment
///   with the HIGHEST generation tag (untagged = 0; first-seen
///   wins ties) — update mode's "the sticky comment is the latest
///   generation" rule. Scans every page (the max may be on any
///   page; a PATCHed-in-place sticky keeps its creation-time
///   position). Notify-lane comments are skipped.
///
/// This is the ownership fallback: `sticky_comment_id` is
/// authoritative; this is the recovery path when the id is stale
/// (gone-state A) or when a crash happened between create and
/// id-persist (crash-heal, AC3).
pub async fn find_sticky_comment_by_marker(
    client: &Client,
    owner: &str,
    repo: &str,
    pr_number: u64,
    target: MarkerTarget,
) -> CaduceusResult<Option<u64>> {
    find_sticky_comment_by_marker_for_identity(
        client,
        owner,
        repo,
        pr_number,
        target,
        &AdoptionIdentity::AnyAuthor,
    )
    .await
}

/// Identity-filtered twin of [`find_sticky_comment_by_marker`]
/// (S3.4a): comments whose author does not satisfy `identity`
/// are invisible to adoption (under `BotOnly`, a PAT-authored
/// marker comment reads as absent — the create path's proof
/// then supersedes with a fresh bot sticky). The unfiltered
/// wrapper above preserves the pre-switch contract for
/// existing callers/tests.
pub async fn find_sticky_comment_by_marker_for_identity(
    client: &Client,
    owner: &str,
    repo: &str,
    pr_number: u64,
    target: MarkerTarget,
    identity: &AdoptionIdentity,
) -> CaduceusResult<Option<u64>> {
    // Fallback identity for pagination (CAD-152): numeric
    // `/repositories/{id}/…` Link URLs name no owner/repo.
    let hint = crate::review::RepositoryId::pagination_hint(owner, repo);
    let path =
        format!("/repos/{owner}/{repo}/issues/{pr_number}/comments?per_page={COMMENTS_PER_PAGE}");
    let first_url = join_api_path(client, &path);
    let first = fetch_marker_page(client, &first_url, hint.as_ref(), 1).await?;
    match target {
        MarkerTarget::Latest => {
            let mut best: Option<(u64, u64)> = None; // (generation, id)
            let mut page = 0u32;
            let mut current = Some((first_url, first));
            while let Some((_, (wire, response))) = current.take() {
                page += 1;
                for comment in &wire {
                    let body = comment.body.as_deref().unwrap_or_default();
                    if !body.contains(REVIEW_MARKER_PREFIX) || body.contains(NOTIFY_MARKER_PREFIX) {
                        continue;
                    }
                    if !identity.allows_author(comment.user.as_ref().map(|u| u.login.as_str())) {
                        continue;
                    }
                    let generation = marker_generation(body);
                    if best
                        .map(|(best_gen, _)| generation > best_gen)
                        .unwrap_or(true)
                    {
                        best = Some((generation, comment.id));
                    }
                }
                let next = next_page_url(&response, page + 1);
                current = match next {
                    Some(url) => {
                        let fetched =
                            fetch_marker_page(client, &url, hint.as_ref(), page + 1).await?;
                        Some((url, fetched))
                    }
                    None => None,
                };
            }
            Ok(best.map(|(_, id)| id))
        }
        MarkerTarget::Generation(n) => {
            find_exact_marker_from_last_page(
                client,
                owner,
                repo,
                pr_number,
                hint.as_ref(),
                &marker_for_generation(n),
                first,
                identity,
            )
            .await
        }
        MarkerTarget::NotifyGeneration(n) => {
            find_exact_marker_from_last_page(
                client,
                owner,
                repo,
                pr_number,
                hint.as_ref(),
                &notify_marker_for_generation(n),
                first,
                identity,
            )
            .await
        }
    }
}

/// Fetch and decode one comments page for the marker scan.
async fn fetch_marker_page(
    client: &Client,
    url: &Url,
    hint: Option<&crate::review::RepositoryId>,
    page: u32,
) -> CaduceusResult<(Vec<MarkerCommentWire>, Response)> {
    let response = client
        .get_url_with_identity(url, ACCEPT_VALUE, hint)
        .await?;
    let wire: Vec<MarkerCommentWire> = serde_json::from_slice(&response.body).map_err(|err| {
        CaduceusError::Other(format!(
            "sticky marker search page {page} JSON parse: {err}"
        ))
    })?;
    Ok((wire, response))
}

/// Exact-marker search, last-page-first. `first` is the already
/// fetched page 1 (its `rel="last"` Link, when present, names the
/// final page). Walks pages last→2, then falls back to following
/// `rel="next"` from page 1 when no `rel="last"` was advertised.
/// Returns the first matching comment id in scan order, or `None`
/// after every page was scanned (the create path's absence proof).
#[allow(clippy::too_many_arguments)] // fixed scan surface
async fn find_exact_marker_from_last_page(
    client: &Client,
    owner: &str,
    repo: &str,
    pr_number: u64,
    hint: Option<&crate::review::RepositoryId>,
    exact_marker: &str,
    first: (Vec<MarkerCommentWire>, Response),
    identity: &AdoptionIdentity,
) -> CaduceusResult<Option<u64>> {
    let (wire, response) = &first;
    if let Some(id) = find_exact_in_page(wire, exact_marker, identity) {
        return Ok(Some(id));
    }
    if let Some(last) = last_page_number(response) {
        for page in (2..=last).rev() {
            let url = join_api_path(
                client,
                &format!(
                    "/repos/{owner}/{repo}/issues/{pr_number}/comments\
                     ?per_page={COMMENTS_PER_PAGE}&page={page}"
                ),
            );
            let (page_wire, _) = fetch_marker_page(client, &url, hint, page).await?;
            if let Some(id) = find_exact_in_page(&page_wire, exact_marker, identity) {
                return Ok(Some(id));
            }
        }
        return Ok(None);
    }
    // No rel="last" (single-page thread, or a fixture that omits
    // it): follow the next chain from page 1 to its end.
    let mut page = 1u32;
    let mut url = next_page_url(response, page + 1);
    while let Some(current) = url.take() {
        page += 1;
        let (page_wire, page_response) = fetch_marker_page(client, &current, hint, page).await?;
        if let Some(id) = find_exact_in_page(&page_wire, exact_marker, identity) {
            return Ok(Some(id));
        }
        url = next_page_url(&page_response, page + 1);
    }
    Ok(None)
}

fn find_exact_in_page(
    wire: &[MarkerCommentWire],
    exact_marker: &str,
    identity: &AdoptionIdentity,
) -> Option<u64> {
    wire.iter()
        .find(|comment| {
            comment
                .body
                .as_deref()
                .is_some_and(|body| body.contains(exact_marker))
                && identity.allows_author(comment.user.as_ref().map(|u| u.login.as_str()))
        })
        .map(|comment| comment.id)
}

/// The final page number from a response's `rel="last"` Link (or
/// `None` when absent/unparseable).
fn last_page_number(response: &Response) -> Option<u32> {
    use reqwest::header::LINK;
    let header = response.headers.get(LINK)?.to_str().ok()?;
    let last_url = last_url_from_link_header(header)?;
    let parsed = Url::parse(&last_url).ok()?;
    parsed
        .query_pairs()
        .find(|(key, _)| key == "page")
        .and_then(|(_, value)| value.parse::<u32>().ok())
}

/// Join an API path (with optional query) onto the client's base URL.
fn join_api_path(client: &Client, path: &str) -> Url {
    let (path_only, query) = path.split_once('?').unwrap_or((path, ""));
    let mut url = client.base_url().clone();
    url.set_path(path_only);
    if !query.is_empty() {
        url.set_query(Some(query));
    }
    url
}

/// Parse the `Link: rel="next"` header and build the next page URL,
/// synthesizing `page=N&per_page=…` when the header omits a query
/// (mirrors `fetch_comments` so test fixtures stay simple).
fn next_page_url(response: &Response, next_page_number: u32) -> Option<Url> {
    use reqwest::header::LINK;
    let header = response.headers.get(LINK)?.to_str().ok()?;
    let next_url = next_url_from_link_header(header)?;
    if next_url.contains("page=") {
        return Url::parse(&next_url).ok();
    }
    let (path, query) = next_url.split_once('?').unwrap_or((&next_url, ""));
    let extra = format!("page={next_page_number}&per_page={COMMENTS_PER_PAGE}");
    let combined = if query.is_empty() {
        format!("{path}?{extra}")
    } else {
        format!("{path}?{query}&{extra}")
    };
    Url::parse(&combined).ok()
}

// Publish (four gone-states)

/// Why [`publish`] did or did not touch GitHub. Drives the
/// finalizer's FSM transitions and event emission.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StickyOutcome {
    /// First-time create OR update by id. Carries the comment id the
    /// finalizer must persist into `ReviewState.sticky_comment_id`.
    Published { comment_id: u64 },
    /// The rendered body was byte-identical to the existing comment;
    /// no PATCH was sent (idempotent re-finalization, AC1). The finalizer
    /// still persists `comment_id` — the crash-heal adoption path can
    /// return `Unchanged` for an id that was never persisted.
    Unchanged { comment_id: u64 },
    /// Gone-state A: comment PATCH 404 (deleted by a human) → marker
    /// search (capped) → adopt-or-create-new. Carries the NEW comment
    /// id; the finalizer persists it, replacing the stale id. A crash
    /// between create and id-persist self-heals because the next
    /// `publish` run finds the marker via
    /// [`find_sticky_comment_by_marker`] (AC3).
    CommentGoneRecreated { new_comment_id: u64 },
    /// Gone-state B: PR lookup 404. Quiet skip; NEVER recreate (AC4).
    PrNotFound,
    /// Gone-state C: PR closed without merge. Quiet skip + event
    /// (emitted by); the historical result remains persisted (AC4).
    PrClosedUnmerged,
    /// Gone-state D: PR merged and `cancel_on_merge` is on. Quiet
    /// skip + event; history and any prior sticky comment remain.
    PrMerged,
    /// Reserved for the finalizer: the merge was detected after
    /// the stale-generation guard suppressed the publication.
    /// `publish` returns [`StickyOutcome::PrMerged`] for the live
    /// cancel-on-merge path instead.
    PrMergedSuppressed,
    /// Reserved for the finalizer: the completing run's generation
    /// is older than the current `ReviewState.review_generation`.
    /// `publish` does not own the suppression decision; it only
    /// surfaces the state the finalizer needs.
    SuppressedStaleGeneration,
}

/// One comment body from `GET /issues/comments/{id}` — the idempotency
/// compare input.
#[derive(Debug, Deserialize)]
struct CommentBodyWire {
    body: Option<String>,
    #[serde(default)]
    user: Option<MarkerUserWire>,
}

/// Fetch a comment's current body and author login. A 404
/// surfaces as [`CaduceusError::GitHubApi { status: 404, .. }`]
/// (gone-state A).
async fn fetch_comment_wire(
    client: &Client,
    owner: &str,
    repo: &str,
    comment_id: u64,
) -> CaduceusResult<(String, Option<String>)> {
    let path = format!("/repos/{owner}/{repo}/issues/comments/{comment_id}");
    let response = client.get(&path, ACCEPT_VALUE).await?;
    let wire: CommentBodyWire = serde_json::from_slice(&response.body).map_err(|err| {
        CaduceusError::Other(format!("comment {comment_id} body JSON parse: {err}"))
    })?;
    Ok((wire.body.unwrap_or_default(), wire.user.map(|u| u.login)))
}

/// Fetch a comment's current body (author-discarding twin of
/// [`fetch_comment_wire`] for lanes with no identity filter).
async fn fetch_comment_body(
    client: &Client,
    owner: &str,
    repo: &str,
    comment_id: u64,
) -> CaduceusResult<String> {
    Ok(fetch_comment_wire(client, owner, repo, comment_id).await?.0)
}

/// Publish (or re-publish) the sticky comment for one review (AC1–AC4).
///
/// * `state` is the current [`ReviewState`] (authoritative
///   `sticky_comment_id`, if any). The store is NOT written here — the
///   returned [`StickyOutcome`] carries the id the finalizer must
///   persist, keeping the `review_generation` CAS guard at the
///   finalizer.
/// * `input` carries the review + SHAs (consumed by the pure renderer).
/// * `pr_state` is the PR's current lifecycle (from
///   `poll_pr_merge_status`) — the caller resolves it once before
///   calling, so this function owns no merge-detection retry loop.
///
/// Flow: gone-states B/C/D are classified first (`PrNotFound` /
/// `PrClosedUnmerged` / `PrMerged` when cancel-on-merge, no HTTP);
/// still-open (and merged when cancel is off) proceed. Then the
/// publication mode picks the branch:
///
/// * `update` (default): with an authoritative id — fetch the current
///   body, byte-identical → `Unchanged` (no PATCH); different → PATCH.
///   A 404 on the GET or PATCH is gone-state A: latest-generation
///   marker search → adopt via PATCH, else create-new →
///   `CommentGoneRecreated`. With no authoritative id: marker search
///   first (crash-heal adoption for a create whose id was never
///   persisted), then the same compare/PATCH path; no marker → create.
/// * `new_comment`: a fresh comment per generation. `sticky_comment_id`
///   is IGNORED for targeting (it points at generation N-1); the exact
///   `gen=N` marker search is the only adoption path — found → compare/
///   PATCH/recreate the gen-N comment; absent → create. Historical
///   generations are never touched.
/// * `update_notify_on_change`: the `update` sticky lane above, plus a
///   notify lane — when the verdict differs from
///   `state.last_published_verdict` (incl. first publication, `None`), one fresh
///   comment carrying the full rendered body under the notify marker
///   is published with gen-exact exactly-once adoption. Sticky-lane
///   outcome is returned; a notify failure propagates so the finalizer
///   retry re-runs both lanes idempotently.
#[allow(clippy::too_many_arguments)] // plan surface: fixed 8-arg contract
pub async fn publish(
    client: &Client,
    cfg: &Config,
    owner: &str,
    repo: &str,
    pr_number: u64,
    state: &ReviewState,
    input: &RenderInput<'_>,
    pr_state: MergeStatus,
) -> CaduceusResult<StickyOutcome> {
    let body = render_sticky_comment(input);
    publish_body(
        client,
        cfg,
        owner,
        repo,
        pr_number,
        state,
        &body,
        input.publication_mode,
        input.review_generation,
        input.review.verdict,
        pr_state,
    )
    .await
}

/// v3 twin of [`publish`]: identical gone-state/voice/marker
/// machinery over the canonical v3 rendered body.
#[allow(clippy::too_many_arguments)]
pub async fn publish_v3(
    client: &Client,
    cfg: &Config,
    owner: &str,
    repo: &str,
    pr_number: u64,
    state: &ReviewState,
    input: &RenderInputV3<'_>,
    pr_state: MergeStatus,
) -> CaduceusResult<StickyOutcome> {
    let body = render_sticky_comment_v3(input);
    publish_body(
        client,
        cfg,
        owner,
        repo,
        pr_number,
        state,
        &body,
        input.publication_mode,
        input.review_generation,
        input.review.verdict,
        pr_state,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn publish_body(
    client: &Client,
    cfg: &Config,
    owner: &str,
    repo: &str,
    pr_number: u64,
    state: &ReviewState,
    body: &str,
    publication_mode: PublicationMode,
    generation: u64,
    verdict: Verdict,
    pr_state: MergeStatus,
) -> CaduceusResult<StickyOutcome> {
    // Gone-states B/C/D classification (as in the pre-refactor
    // `publish`): quiet skips with zero HTTP.
    match pr_state {
        MergeStatus::NotFound => return Ok(StickyOutcome::PrNotFound),
        MergeStatus::ClosedWithoutMerge => return Ok(StickyOutcome::PrClosedUnmerged),
        MergeStatus::Merged { .. } if crate::infra::config::cancel_on_merge(cfg) => {
            return Ok(StickyOutcome::PrMerged);
        }
        MergeStatus::Merged { .. } | MergeStatus::StillOpen => {}
    }

    // Public-voice gate BEFORE any HTTP (the wrappers gate
    // again internally, but the marker search and body compare below
    // are GETs, so the explicit gate here guarantees zero network
    // traffic for a rejected body).
    check_voice_or_error(body, cfg, VoiceChannel::Comment)?;
    // S3.4a: resolve the publishing identity once; every
    // adoption decision below is filtered by it.
    let identity = resolve_adoption_identity(client).await?;
    let sticky_outcome = match publication_mode {
        // New-comment mode: a FRESH comment per review
        // generation; historical comments are never edited. The
        // gen-scoped marker search is the only adoption path —
        // `sticky_comment_id` is ignored for targeting because it
        // points at generation N-1's comment (the id-first path would
        // overwrite history). Exactly-once per generation: a byte-
        // identical re-publish of gen N adopts the existing gen-N
        // comment as `Unchanged`; a deleted gen-N comment is
        // recreated (gone-state A) while older generations stay as-is.
        PublicationMode::NewComment => {
            let target = MarkerTarget::Generation(generation);
            match find_sticky_comment_by_marker_for_identity(
                client, owner, repo, pr_number, target, &identity,
            )
            .await?
            {
                Some(id) => match fetch_comment_body(client, owner, repo, id).await {
                    Ok(existing) if existing == body => {
                        Ok(StickyOutcome::Unchanged { comment_id: id })
                    }
                    Ok(_) => {
                        apply_update(
                            client, cfg, owner, repo, pr_number, id, body, target, &identity,
                        )
                        .await
                    }
                    Err(CaduceusError::GitHubApi { status: 404, .. }) => {
                        recreate_after_comment_gone(
                            client,
                            cfg,
                            owner,
                            repo,
                            pr_number,
                            body,
                            Some(id),
                            target,
                            &identity,
                        )
                        .await
                    }
                    Err(err) => Err(err),
                },
                None => {
                    let new_id =
                        create_pr_comment(client, cfg, owner, repo, pr_number, body).await?;
                    Ok(StickyOutcome::Published { comment_id: new_id })
                }
            }
        }
        PublicationMode::Update | PublicationMode::UpdateNotifyOnChange => {
            // S3.4a: the authoritative id is usable only when its
            // author matches the publishing identity. A
            // PAT-authored sticky under App identity is orphaned
            // by design (never adopted/edited/deleted) and falls
            // through to the filtered marker search / create-new
            // supersession below.
            let mut recreated: Option<StickyOutcome> = None;
            let authoritative = match state.sticky_comment_id {
                Some(id) => match fetch_comment_wire(client, owner, repo, id).await {
                    Ok((existing, author)) if identity.allows_author(author.as_deref()) => {
                        Some((id, existing))
                    }
                    Ok(_) => None,
                    Err(CaduceusError::GitHubApi { status: 404, .. }) => {
                        // Gone-state A: recreate, then fall
                        // through to the hybrid notify lane
                        // below — an early return here would
                        // skip verdict-flip notify.
                        recreated = Some(
                            recreate_after_comment_gone(
                                client,
                                cfg,
                                owner,
                                repo,
                                pr_number,
                                body,
                                Some(id),
                                MarkerTarget::Latest,
                                &identity,
                            )
                            .await?,
                        );
                        None
                    }
                    Err(err) => return Err(err),
                },
                None => None,
            };
            match recreated {
                Some(outcome) => Ok(outcome),
                None => match authoritative {
                    Some((id, existing)) if existing == body => {
                        Ok(StickyOutcome::Unchanged { comment_id: id })
                    }
                    Some((id, _)) => {
                        apply_update(
                            client,
                            cfg,
                            owner,
                            repo,
                            pr_number,
                            id,
                            body,
                            MarkerTarget::Latest,
                            &identity,
                        )
                        .await
                    }
                    None => {
                        match find_sticky_comment_by_marker_for_identity(
                            client,
                            owner,
                            repo,
                            pr_number,
                            MarkerTarget::Latest,
                            &identity,
                        )
                        .await?
                        {
                            Some(id) => {
                                // Crash-heal adoption (AC3): a prior create succeeded
                                // but the id was never persisted. PATCH the adopted
                                // id — no duplicate is created.
                                match fetch_comment_body(client, owner, repo, id).await {
                                    Ok(existing) if existing == body => {
                                        Ok(StickyOutcome::Unchanged { comment_id: id })
                                    }
                                    Ok(_) => {
                                        apply_update(
                                            client,
                                            cfg,
                                            owner,
                                            repo,
                                            pr_number,
                                            id,
                                            body,
                                            MarkerTarget::Latest,
                                            &identity,
                                        )
                                        .await
                                    }
                                    Err(CaduceusError::GitHubApi { status: 404, .. }) => {
                                        recreate_after_comment_gone(
                                            client,
                                            cfg,
                                            owner,
                                            repo,
                                            pr_number,
                                            body,
                                            Some(id),
                                            MarkerTarget::Latest,
                                            &identity,
                                        )
                                        .await
                                    }
                                    Err(err) => Err(err),
                                }
                            }
                            None => {
                                let new_id =
                                    create_pr_comment(client, cfg, owner, repo, pr_number, body)
                                        .await?;
                                Ok(StickyOutcome::Published { comment_id: new_id })
                            }
                        }
                    }
                },
            }
        }
    };
    let sticky_outcome = sticky_outcome?;

    // Hybrid notify lane: runs only when the verdict changed vs
    // the previous *published* generation, read from
    // `last_published_verdict` (set only at publish-terminal
    // save). `last_verdict` cannot serve: the completion step
    // overwrites it with the current verdict before publication
    // (per_review persist-before-terminal), so by publish time it
    // always equals `verdict` and the lane would never fire.
    // First publication (`None`) always notifies. Runs after the
    // sticky lane so a retry finds the sticky byte-identical
    // (`Unchanged`) and only the notify create repeats; the
    // notify lane's own gen-exact adoption makes that create
    // exactly-once across crashes.
    if publication_mode == PublicationMode::UpdateNotifyOnChange
        && state.last_published_verdict != Some(verdict)
    {
        publish_notify_comment(
            client, cfg, owner, repo, pr_number, body, generation, &identity,
        )
        .await?;
    }
    Ok(sticky_outcome)
}

/// Hybrid notify lane: publish the full rendered body as a fresh
/// comment under the notify marker for `generation`, exactly
/// once. Gen-exact adoption mirrors `new_comment`: an existing
/// notify comment with a byte-identical body is left alone, a
/// differing one is PATCHed, a deleted one (404) is recreated,
/// and absence creates fresh. Historical notify comments are
/// never touched.
#[allow(clippy::too_many_arguments)] // fixed helper surface
async fn publish_notify_comment(
    client: &Client,
    cfg: &Config,
    owner: &str,
    repo: &str,
    pr_number: u64,
    body: &str,
    generation: u64,
    identity: &AdoptionIdentity,
) -> CaduceusResult<()> {
    let notify_body = body.replace(
        &marker_for_generation(generation),
        &notify_marker_for_generation(generation),
    );
    let target = MarkerTarget::NotifyGeneration(generation);
    match find_sticky_comment_by_marker_for_identity(
        client, owner, repo, pr_number, target, identity,
    )
    .await?
    {
        Some(id) => match fetch_comment_body(client, owner, repo, id).await {
            Ok(existing) if existing == notify_body => Ok(()),
            Ok(_) => {
                update_pr_comment(client, cfg, owner, repo, id, &notify_body).await?;
                Ok(())
            }
            Err(CaduceusError::GitHubApi { status: 404, .. }) => {
                create_pr_comment(client, cfg, owner, repo, pr_number, &notify_body).await?;
                Ok(())
            }
            Err(err) => Err(err),
        },
        None => {
            create_pr_comment(client, cfg, owner, repo, pr_number, &notify_body).await?;
            Ok(())
        }
    }
}

/// PATCH an existing (authoritative or adopted) comment id. A 404 here
/// is gone-state A and routes to recovery with the caller's
/// [`MarkerTarget`]; everything else propagates.
#[allow(clippy::too_many_arguments)] // fixed 8-arg internal surface
async fn apply_update(
    client: &Client,
    cfg: &Config,
    owner: &str,
    repo: &str,
    pr_number: u64,
    comment_id: u64,
    body: &str,
    target: MarkerTarget,
    identity: &AdoptionIdentity,
) -> CaduceusResult<StickyOutcome> {
    match update_pr_comment(client, cfg, owner, repo, comment_id, body).await {
        Ok(()) => Ok(StickyOutcome::Published { comment_id }),
        Err(CaduceusError::GitHubApi { status: 404, .. }) => {
            recreate_after_comment_gone(
                client,
                cfg,
                owner,
                repo,
                pr_number,
                body,
                Some(comment_id),
                target,
                identity,
            )
            .await
        }
        Err(err) => Err(err),
    }
}

/// Gone-state A recovery (row A): the comment id is stale
/// (deleted by a human). Search the marker (capped pages, using the
/// caller's [`MarkerTarget`]); adopt the found comment via PATCH —
/// never create a duplicate when adoption is possible — otherwise
/// create a new one. Either way the caller gets
/// `CommentGoneRecreated` with the id to persist. A single recovery
/// pass: if the adopted PATCH 404s too (deleted in the race window),
/// fall through to create-new; if the create fails, the error
/// propagates for retryable-failure handling.
#[allow(clippy::too_many_arguments)] // fixed 8-arg internal surface
async fn recreate_after_comment_gone(
    client: &Client,
    cfg: &Config,
    owner: &str,
    repo: &str,
    pr_number: u64,
    body: &str,
    failed_id: Option<u64>,
    target: MarkerTarget,
    identity: &AdoptionIdentity,
) -> CaduceusResult<StickyOutcome> {
    let found = find_sticky_comment_by_marker_for_identity(
        client, owner, repo, pr_number, target, identity,
    )
    .await?;
    match found {
        Some(id) if Some(id) != failed_id => {
            match update_pr_comment(client, cfg, owner, repo, id, body).await {
                Ok(()) => Ok(StickyOutcome::CommentGoneRecreated { new_comment_id: id }),
                Err(CaduceusError::GitHubApi { status: 404, .. }) => {
                    let new_id =
                        create_pr_comment(client, cfg, owner, repo, pr_number, body).await?;
                    Ok(StickyOutcome::CommentGoneRecreated {
                        new_comment_id: new_id,
                    })
                }
                Err(err) => Err(err),
            }
        }
        _ => {
            let new_id = create_pr_comment(client, cfg, owner, repo, pr_number, body).await?;
            Ok(StickyOutcome::CommentGoneRecreated {
                new_comment_id: new_id,
            })
        }
    }
}
