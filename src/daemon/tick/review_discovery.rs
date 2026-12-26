//! In-tick Auto Review PR discovery + admission (D3).
//!
//! Step 5.5 of the tick pipeline (between issue polling and the
//! queue drain): for each watched repo, list pull
//! requests (`state=all`, client-side filtering per D4), classify
//! every row through the pure eligibility predicate, and
//! admit genuinely new head revisions into the review queue.
//!
//! Isolation tiers:
//! - per-ROW: malformed / ineligible / git errors (incl.
//!   `HeadShaUnavailable`) log + count + continue;
//! - per-REPO: list errors (500s, JSON parse) log + count
//!   `failed_repos` + continue to the next repo - the issue
//!   loop's break shape (tick/mod.rs) is NOT inherited (AC2);
//! - circuit-skip: a repo whose PR surface is permanently
//!   unavailable (`repository_pr_surface` circuit open) is skipped
//!   with `repos_circuit_open` and no HTTP until the re-probe
//!   cadence (#455);
//! - step-level: rate limit + review-store write errors return
//!   `Err` so the call site can classify and fold the error into
//!   the tick's `last_error` - the tick NEVER returns early from
//!   the PR step (AC3).
//!
//! Admission: lazy mirror bootstrap per repo, SHA-
//! anchored fetch of head + base SHA (`fetch_sha`),
//! merge-base computed through the mirror and persisted on
//! `ReviewTarget`, then the atomic
//! `ReviewStore::enqueue_review` (generation + queue write).
//! Nothing changed = no mirror work at all (AC7). The per-tick
//! admission budget `max_reviews_per_tick` bounds admissions
//! tick-wide and is checked BEFORE any git work (AC6).
//!
//! Discovery NEVER touches the queue/state files directly and
//! never fetches diffs or context (rate-limit discipline, D4).

use std::future::Future;
use std::pin::Pin;

use crate::review::RepositoryId;

/// Resolver seam that maps a fork PR's `head.repo.full_name` (e.g.
/// `forkuser/r`) to the fork's git clone URL for the quarantine
/// fetch. The tick wires the GitHub REST
/// `repos/{owner}/{repo}` lookup; tests wire local fixtures.
pub type ForkRemoteResolver = dyn Fn(&RepositoryId, &str) -> Pin<Box<dyn Future<Output = Option<String>> + Send + 'static>>
    + Send
    + Sync;

mod admission;
mod ci_gate;
mod classify;
mod events;
mod held;
mod poll;
#[cfg(feature = "test-seams")]
mod seams;
mod types;

pub(crate) use self::admission::{admit_fork_target, admit_target, prepare_review_target};
pub(crate) use self::classify::classify_discovery_row;
pub use self::events::{
    ADMITTED_EVENT, DISCOVERED_EVENT, SKIPPED_ALREADY_COMPLETE_EVENT, SKIPPED_CI_FAILED_EVENT,
    SKIPPED_DRAFT_EVENT, STALE_SHA_EVENT,
};
pub(crate) use self::poll::poll_review_step;
#[cfg(feature = "test-seams")]
pub use self::seams::{
    admit_target_for_tests, classify_discovery_row_for_tests, emit_admitted_for_tests,
    emit_discovered_for_tests, emit_skipped_already_complete_for_tests,
    emit_skipped_ci_failed_for_tests, emit_skipped_draft_for_tests, emit_stale_sha_for_tests,
    poll_review_step_for_tests, poll_review_step_for_tests_with_surface,
};
pub use self::types::{HeldShas, ReviewDiscoveryStats, RowAction, RowDecision};
