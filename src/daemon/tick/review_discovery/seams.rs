//! Public test seams over the discovery internals.

use std::sync::Mutex;

use crate::daemon::orchestration::{Clock, SystemClock};
use crate::daemon::tick::pr_surface::PrListCache;
use crate::github::Client;
use crate::infra::config::{Config, ReviewConfig};
use crate::infra::error::CaduceusResult;
use crate::repo::mirror::BareMirror;
use crate::review::RepositoryId;
use crate::scheduler::circuit::CircuitStore;
use crate::state::review::ReviewStore;
use crate::worktree::git_runner::GitRunner;

use super::events::{
    emit_admitted, emit_discovered, emit_skipped_already_complete, emit_skipped_ci_failed,
    emit_skipped_draft, emit_stale_sha,
};
use super::poll::poll_review_step;
use super::types::{HeldShas, ReviewDiscoveryStats, RowDecision};
use super::ForkRemoteResolver;
use super::{admit_fork_target, admit_target, classify_discovery_row};

/// Public test seam for the review step. Same body as
/// `poll_review_step` with the circuit disabled (`None`) and a
/// fresh empty list cache — preserves the legacy signature.
pub async fn poll_review_step_for_tests(
    repos: &[String],
    client: &Client,
    cfg: &Config,
    review_store: &ReviewStore,
    runner: &GitRunner,
    resolve_remote: &dyn Fn(&str, &str) -> CaduceusResult<String>,
    resolve_fork_remote: &ForkRemoteResolver,
) -> CaduceusResult<ReviewDiscoveryStats> {
    let clock = SystemClock;
    let mut cache = PrListCache::new();
    poll_review_step(
        repos,
        client,
        cfg,
        review_store,
        runner,
        resolve_remote,
        resolve_fork_remote,
        None,
        &clock,
        &mut cache,
    )
    .await
}

/// Extended test seam: same body as [`poll_review_step`] with an
/// injectable PR-surface circuit, clock, and shared list cache.
#[allow(clippy::too_many_arguments)] // mirrors poll_review_step
pub async fn poll_review_step_for_tests_with_surface(
    repos: &[String],
    client: &Client,
    cfg: &Config,
    review_store: &ReviewStore,
    runner: &GitRunner,
    resolve_remote: &dyn Fn(&str, &str) -> CaduceusResult<String>,
    resolve_fork_remote: &ForkRemoteResolver,
    circuit: Option<&Mutex<CircuitStore>>,
    clock: &dyn Clock,
    cache: &mut PrListCache,
) -> CaduceusResult<ReviewDiscoveryStats> {
    poll_review_step(
        repos,
        client,
        cfg,
        review_store,
        runner,
        resolve_remote,
        resolve_fork_remote,
        circuit,
        clock,
        cache,
    )
    .await
}

/// Public test seam: the pure eligibility classifier. Same body
/// as `classify_discovery_row`.
pub fn classify_discovery_row_for_tests(
    row: &crate::github::pr::PullRequestDetail,
    ar: &ReviewConfig,
    held: &HeldShas,
) -> RowDecision {
    classify_discovery_row(row, ar, held)
}

/// Public test seam: the structured `review_discovered`
/// emitter, for event-capture tests.
pub fn emit_discovered_for_tests(repo: &str, pr: u64, head_sha: &str) {
    emit_discovered(repo, pr, head_sha)
}

/// Public test seam: the structured `review_admitted` emitter,
/// for event-capture tests.
pub fn emit_admitted_for_tests(repo: &str, pr: u64, head_sha: &str) {
    emit_admitted(repo, pr, head_sha)
}

/// Public test seam: the structured `review_skipped_draft`
/// emitter, for event-capture tests.
pub fn emit_skipped_draft_for_tests(repo: &str, pr: u64, head_sha: &str) {
    emit_skipped_draft(repo, pr, head_sha)
}

/// Public test seam: the structured
/// `review_skipped_already_complete` emitter, for event-capture
/// tests.
pub fn emit_skipped_already_complete_for_tests(repo: &str, pr: u64, head_sha: &str) {
    emit_skipped_already_complete(repo, pr, head_sha)
}

/// Public test seam: the structured `review_skipped_ci_failed`
/// emitter, for event-capture tests.
pub fn emit_skipped_ci_failed_for_tests(repo: &str, pr: u64, head_sha: &str) {
    emit_skipped_ci_failed(repo, pr, head_sha)
}

/// Public test seam: the structured `review_stale_sha_observed`
/// emitter, for event-capture tests.
pub fn emit_stale_sha_for_tests(repo: &str, pr: u64, previous_sha: &str, observed_sha: &str) {
    emit_stale_sha(repo, pr, previous_sha, observed_sha)
}

/// Public test seam: one admission (fetch head SHA, fetch base
/// SHA, merge base, atomic enqueue). Same body as `admit_target`.
#[allow(clippy::too_many_arguments)]
pub async fn admit_target_for_tests(
    runner: &GitRunner,
    mirror: &BareMirror,
    review_store: &ReviewStore,
    repository: &RepositoryId,
    pull_request: u64,
    head_sha: &str,
    base_sha: &str,
    base_ref: &str,
) -> CaduceusResult<bool> {
    admit_target(
        runner,
        mirror,
        review_store,
        repository,
        pull_request,
        head_sha,
        base_sha,
        base_ref,
    )
    .await
}

/// Public test seam: one quarantine fork admission. Same body as
/// `admit_fork_target`.
#[allow(clippy::too_many_arguments)]
pub async fn admit_fork_target_for_tests(
    runner: &GitRunner,
    review_store: &ReviewStore,
    repository: &RepositoryId,
    pull_request: u64,
    head_sha: &str,
    base_sha: &str,
    base_ref: &str,
    head_repo: &str,
    fork_url: &str,
    base_url: &str,
) -> CaduceusResult<bool> {
    admit_fork_target(
        runner,
        review_store,
        repository,
        pull_request,
        head_sha,
        base_sha,
        base_ref,
        head_repo,
        fork_url,
        base_url,
    )
    .await
}
