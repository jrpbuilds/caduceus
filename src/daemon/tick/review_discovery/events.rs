//! Discovery event names and emitters.

use tracing::{debug, info};

// Event constants + emission shape (D2; fork-gate pattern)

/// Discovery event: a PR row passed eligibility (may be
/// admitted this tick, budget permitting).
pub const DISCOVERED_EVENT: &str = "review_discovered";
/// Discovery event: `enqueue_review` inserted the target.
pub const ADMITTED_EVENT: &str = "review_admitted";
/// Skip event: draft PR with `draft_pull_requests: false`.
pub const SKIPPED_DRAFT_EVENT: &str = "review_skipped_draft";
/// Skip event: the exact head SHA is already active in the
/// review queue or was already reviewed.
pub const SKIPPED_ALREADY_COMPLETE_EVENT: &str = "review_skipped_already_complete";
/// Skip event: CI for this head SHA failed; the SHA is
/// recorded durably so later polls take the already-complete path.
pub const SKIPPED_CI_FAILED_EVENT: &str = "review_skipped_ci_failed";
/// Poll event: the PR's head moved relative to a SHA the
/// daemon held (active entry or `last_reviewed_head_sha`).
pub const STALE_SHA_EVENT: &str = "review_stale_sha_observed";

/// Emit `review_discovered` (a row passed eligibility).
pub(super) fn emit_discovered(repo: &str, pr: u64, head_sha: &str) {
    info!(
        target: "caduceus",
        event = DISCOVERED_EVENT,
        repo = repo,
        pr = pr,
        head_sha = head_sha,
        "PR revision discovered for review"
    );
}

/// Emit `review_admitted` (D2: assigns this event to
/// discovery; fired only when `enqueue_review` returned `Inserted`).
pub(super) fn emit_admitted(repo: &str, pr: u64, head_sha: &str) {
    info!(
        target: "caduceus",
        event = ADMITTED_EVENT,
        repo = repo,
        pr = pr,
        head_sha = head_sha,
        "PR revision admitted into the review queue"
    );
}

/// Emit `review_skipped_draft`. Per-PR skip noise; the tick's
/// discovery stats line is the INFO aggregate.
pub(super) fn emit_skipped_draft(repo: &str, pr: u64, head_sha: &str) {
    debug!(
        target: "caduceus",
        event = SKIPPED_DRAFT_EVENT,
        repo = repo,
        pr = pr,
        head_sha = head_sha,
        "PR skipped: draft"
    );
}

/// Emit `review_skipped_already_complete` (dedup skip). DEBUG so
/// idle ticks do not write one INFO line per already-reviewed PR.
pub(super) fn emit_skipped_already_complete(repo: &str, pr: u64, head_sha: &str) {
    debug!(
        target: "caduceus",
        event = SKIPPED_ALREADY_COMPLETE_EVENT,
        repo = repo,
        pr = pr,
        head_sha = head_sha,
        "PR skipped: head SHA already queued or reviewed"
    );
}

/// Emit `review_skipped_ci_failed`. Per-PR skip noise; the tick's
/// discovery stats line is the INFO aggregate.
pub(super) fn emit_skipped_ci_failed(repo: &str, pr: u64, head_sha: &str) {
    debug!(
        target: "caduceus",
        event = SKIPPED_CI_FAILED_EVENT,
        repo = repo,
        pr = pr,
        head_sha = head_sha,
        "PR skipped: CI checks failed"
    );
}

/// Emit `review_stale_sha_observed` (the held SHA moved).
pub(super) fn emit_stale_sha(repo: &str, pr: u64, previous_sha: &str, observed_sha: &str) {
    info!(
        target: "caduceus",
        event = STALE_SHA_EVENT,
        repo = repo,
        pr = pr,
        previous_sha = previous_sha,
        observed_sha = observed_sha,
        "PR head moved since the last held revision"
    );
}
