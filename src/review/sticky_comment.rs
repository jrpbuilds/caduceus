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
//! module takes the current [`crate::review::ReviewState`] in and returns a
//! [`StickyOutcome`] out; it never touches the store, so the
//! `review_generation` CAS guard stays with the finalizer.

mod marker;
mod publish;
mod render_v1;
mod render_v3;
mod text;

pub use self::marker::{
    find_sticky_comment_by_marker, find_sticky_comment_by_marker_for_identity,
    marker_for_generation, notify_marker_for_generation, resolve_adoption_identity,
    AdoptionIdentity, MarkerTarget, REVIEW_MARKER, STICKY_MARKER_SEARCH_MAX_PAGES,
};
pub use self::publish::{publish, publish_v3, StickyOutcome};
pub(crate) use self::render_v1::findings_in_severity_order;
pub use self::render_v1::{render_sticky_comment, RenderInput, STICKY_COMMENT_MAX_BYTES};
pub use self::render_v3::{render_spend_block, render_sticky_comment_v3, RenderInputV3};
pub(crate) use self::text::{bare_degraded_note, neutralised};
