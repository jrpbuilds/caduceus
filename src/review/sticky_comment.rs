//! Sticky PR comment publication for Auto Review.
//! See `docs/auto-review.md`.
//!
//! One comment per PR carries the current review verdict. The renderer
//! ([`render_sticky_comment`]) is pure and deterministic: it reserves the
//! header, footer, and truncation notice up front and drops findings from
//! the tail inside [`STICKY_COMMENT_MAX_BYTES`].
//!
//! [`publish`] handles the four gone-states (deleted comment recovery,
//! vanished PR, closed-unmerged PR, and merged PR with `cancel_if_merged`);
//! generation CAS gating stays with the finalizer.

mod marker;
mod publish;
mod render;
mod summary;
mod text;

pub use self::marker::{
    find_sticky_comment_by_marker, find_sticky_comment_by_marker_for_identity,
    marker_for_generation, notify_marker_for_generation, resolve_adoption_identity,
    AdoptionIdentity, MarkerTarget, REVIEW_MARKER, STICKY_MARKER_SEARCH_MAX_PAGES,
};
pub use self::publish::{publish, StickyOutcome};
pub use self::render::{
    render_spend_block, render_sticky_comment, RenderInput, STICKY_COMMENT_MAX_BYTES,
};
pub(crate) use self::text::{bare_degraded_note, neutralised};
