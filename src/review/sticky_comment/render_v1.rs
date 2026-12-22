//! Sticky-comment body renderer (v1 shape) and its inputs.

use crate::infra::config::PublicationMode;
use crate::review::{Finding, Review, Severity, Verdict};

use super::marker::marker_for_generation;

/// Hard cap on the rendered sticky body. Matches the validator's
/// `DEFAULT_COMMENT_MAX_BYTES` (`src/github/client/voice.rs`) and GitHub's
/// documented 65,536-byte comment limit.
pub const STICKY_COMMENT_MAX_BYTES: usize = 65_536;

/// Truncation notice appended when at least one finding was dropped.
/// Reserved in every render's budget so it can always be appended.
pub(super) const TRUNCATION_NOTICE: &str =
    "_Additional findings truncated to fit the comment size limit._\n";

/// Byte reserve for the collapsed-section omission note
/// (`[N more below-threshold finding(s) omitted: sticky size
/// cap]`): the note's worst-case length at the 100-finding
/// merge cap, reserved alongside the collapsed heading so
/// the note always fits when some collapsed findings are
/// omitted (#829 F1).
pub(super) const COLLAPSED_NOTE_RESERVE: usize = 96;

// ---------------------------------------------------------------------------
// Renderer (pure)
// ---------------------------------------------------------------------------

/// Inputs to the sticky-comment renderer. All fields the renderer needs
/// to reserve header space and detect staleness; none of the gone-state
/// or HTTP machinery (those live on [`super::publish::publish`]).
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
pub(super) fn renders_update_banner(mode: PublicationMode) -> bool {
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
pub(super) fn push_char_bounded(out: &mut String, text: &str, max_bytes: usize) {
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
pub(super) fn short_sha(sha: &str) -> &str {
    if sha.len() > 12 && sha.is_char_boundary(12) {
        &sha[..12]
    } else {
        sha
    }
}
