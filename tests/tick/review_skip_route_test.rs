//! Review-side router tests: the fourth-route
//! quiet-skip fan-out of `handle_review_infra_or_retry` on a
//! `ReviewRunGuard`, mirroring `tests/daemon/awaiting_review_test.rs`
//! for the issue guard.
//!
//! Coverage:
//!
//! - `HeadShaUnavailable` → quiet skip (Skipped, attempts unchanged,
//!   `review_skipped_head_sha_unavailable` event);
//! - `ReviewGone` (`pr_not_found` / `closed_unmerged` / `merged`) → quiet skip
//!   (`review_skipped_pr_gone`);
//! - `ReviewSourceMutation` → Terminal NeedsAttention (attempts
//!   unchanged, no retry);
//! - Worker error → retry-budget (Queued + attempts+1);
//! - Infrastructure → backoff requeue (Queued, attempts unchanged,
//!   `next_attempt_at` set);
//! - the ISSUE-side fourth route (AC2): `HeadShaUnavailable` arriving
//!   the issue router skips the issue entry instead of
//!   routing to NeedsAttention.

use std::path::PathBuf;
use std::sync::Arc;

use caduceus::config::Config;
use caduceus::daemon::orchestration::ReviewRunGuard;
use caduceus::daemon::tick::per_review::handle_review_infra_or_retry_for_tests;
use caduceus::error::CaduceusError;
use caduceus::meta::TickOutcome;
use caduceus::orchestration::{classify_error, FailureClass};
use caduceus::review::{RepositoryId, ReviewTarget};
use caduceus::state::review::{ReviewPhase, ReviewQueueEntry, ReviewStore};
use caduceus::worktree::GitRunner;

#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::tempdir;

fn cfg(tmp: &std::path::Path) -> Config {
    Config::test_defaults(tmp)
}

fn repo_id() -> RepositoryId {
    RepositoryId {
        owner: "owner".to_string(),
        repo: "r".to_string(),
    }
}

fn target() -> ReviewTarget {
    ReviewTarget {
        repository: repo_id(),
        pull_request: 7,
        head_sha: "b".repeat(40),
        base_sha: "a".repeat(40),
        base_ref: "main".to_string(),
        merge_base: "a".repeat(40),
    }
}

fn seed_review_guard(state_dir: &std::path::Path) -> (Arc<ReviewStore>, ReviewRunGuard) {
    let store = Arc::new(ReviewStore::open(state_dir).expect("review store opens"));
    store
        .enqueue_review(&target())
        .expect("enqueue review target");
    let claimed = store
        .acquire_next_review("RUN-1", std::process::id(), chrono::Utc::now())
        .expect("acquire")
        .expect("eligible review entry");
    let runner = GitRunner::new(&cfg(state_dir));
    let guard = ReviewRunGuard::new(
        claimed.claim,
        Arc::clone(&store),
        PathBuf::from("/dev/null"),
        claimed.entry.target.clone(),
        runner,
    );
    (store, guard)
}

fn queue_entry(store: &ReviewStore) -> ReviewQueueEntry {
    store
        .review_queue_snapshot()
        .expect("review queue snapshot")
        .entries
        .values()
        .find(|e| e.target.pull_request == 7)
        .expect("review entry for PR 7")
        .clone()
}

// ---------------------------------------------------------------------------
// Fourth route: HeadShaUnavailable / ReviewGone → quiet skip
// ---------------------------------------------------------------------------

#[tokio::test]
async fn head_sha_unavailable_is_quiet_skip() {
    let state_dir = tempdir("review-skip-head-sha");
    let cfg = cfg(&state_dir);
    let (store, mut guard) = seed_review_guard(&state_dir);

    let err = CaduceusError::HeadShaUnavailable {
        sha: "b".repeat(40),
    };
    let class = classify_error(&err);
    assert_eq!(
        class,
        FailureClass::Infrastructure,
        "self-resolving infra, never fatal"
    );

    let outcome = handle_review_infra_or_retry_for_tests(cfg, &mut guard, &err, class)
        .await
        .expect("dispatch");
    assert_eq!(outcome, TickOutcome::Processed);

    let entry = queue_entry(&store);
    assert_eq!(entry.phase, ReviewPhase::Skipped);
    assert_eq!(entry.attempts, 0, "skip must not burn the retry budget");
    assert!(
        entry
            .last_error
            .as_deref()
            .unwrap_or_default()
            .contains("head SHA unavailable"),
        "skip reason must record the structured error"
    );
}

#[tokio::test]
async fn review_gone_pr_not_found_is_quiet_skip() {
    let state_dir = tempdir("review-skip-gone");
    let cfg = cfg(&state_dir);
    let (store, mut guard) = seed_review_guard(&state_dir);

    let err = CaduceusError::ReviewGone {
        reason: "pr_not_found".to_string(),
    };
    let class = classify_error(&err);
    assert_eq!(class, FailureClass::Infrastructure);

    let outcome = handle_review_infra_or_retry_for_tests(cfg, &mut guard, &err, class)
        .await
        .expect("dispatch");
    assert_eq!(outcome, TickOutcome::Processed);

    let entry = queue_entry(&store);
    assert_eq!(entry.phase, ReviewPhase::Skipped);
    assert_eq!(entry.attempts, 0);
    assert!(
        entry
            .last_error
            .as_deref()
            .unwrap_or_default()
            .contains("pr_not_found"),
        "skip reason must carry the gone reason"
    );
}

#[tokio::test]
async fn review_gone_closed_unmerged_is_quiet_skip() {
    let state_dir = tempdir("review-skip-closed");
    let cfg = cfg(&state_dir);
    let (store, mut guard) = seed_review_guard(&state_dir);

    let err = CaduceusError::ReviewGone {
        reason: "closed_unmerged".to_string(),
    };
    let class = classify_error(&err);
    let outcome = handle_review_infra_or_retry_for_tests(cfg, &mut guard, &err, class)
        .await
        .expect("dispatch");
    assert_eq!(outcome, TickOutcome::Processed);

    let entry = queue_entry(&store);
    assert_eq!(entry.phase, ReviewPhase::Skipped);
    assert_eq!(entry.attempts, 0);
}

#[tokio::test]
async fn review_gone_merged_is_quiet_skip() {
    let state_dir = tempdir("review-skip-merged");
    let cfg = cfg(&state_dir);
    let (store, mut guard) = seed_review_guard(&state_dir);

    let err = CaduceusError::ReviewGone {
        reason: "merged".to_string(),
    };
    let class = classify_error(&err);
    let outcome = handle_review_infra_or_retry_for_tests(cfg, &mut guard, &err, class)
        .await
        .expect("dispatch");
    assert_eq!(outcome, TickOutcome::Processed);

    let entry = queue_entry(&store);
    assert_eq!(entry.phase, ReviewPhase::Skipped);
    assert_eq!(entry.attempts, 0);
    assert!(
        entry
            .last_error
            .as_deref()
            .unwrap_or_default()
            .contains("merged"),
        "skip reason must carry merged"
    );
}

// ---------------------------------------------------------------------------
// Terminal route: mutation violation → NeedsAttention, worktree kept
// ---------------------------------------------------------------------------

#[tokio::test]
async fn mutation_violation_is_terminal_needs_attention() {
    let state_dir = tempdir("review-mutation-terminal");
    let cfg = cfg(&state_dir);
    let (store, mut guard) = seed_review_guard(&state_dir);

    let err = CaduceusError::ReviewSourceMutation {
        worktree_path: PathBuf::from("/tmp/repo"),
        detail: "worker-prompt.md control file modified by the worker".to_string(),
    };
    let class = classify_error(&err);
    assert_eq!(class, FailureClass::Terminal);

    let outcome = handle_review_infra_or_retry_for_tests(cfg, &mut guard, &err, class)
        .await
        .expect("dispatch");
    assert_eq!(outcome, TickOutcome::Failed);

    let entry = queue_entry(&store);
    assert_eq!(entry.phase, ReviewPhase::NeedsAttention);
    assert_eq!(entry.attempts, 0, "terminal routes never burn the budget");
    assert_eq!(
        entry.blocked_source.as_deref(),
        Some("review/mutation_violation")
    );
}

#[tokio::test]
async fn unknown_terminal_routes_to_needs_attention() {
    let state_dir = tempdir("review-terminal-unknown");
    let cfg = cfg(&state_dir);
    let (store, mut guard) = seed_review_guard(&state_dir);

    let err = CaduceusError::Worktree {
        context: "discover-dirty-main",
        stderr: "main checkout is dirty at /tmp/repo".to_string(),
    };
    let class = classify_error(&err);
    assert_eq!(class, FailureClass::Terminal);

    let outcome = handle_review_infra_or_retry_for_tests(cfg, &mut guard, &err, class)
        .await
        .expect("dispatch");
    assert_eq!(outcome, TickOutcome::Failed);

    let entry = queue_entry(&store);
    assert_eq!(entry.phase, ReviewPhase::NeedsAttention);
    assert_eq!(entry.attempts, 0);
}

// ---------------------------------------------------------------------------
// Retry-budget route
// ---------------------------------------------------------------------------

#[tokio::test]
async fn worker_error_retries_with_budget() {
    let state_dir = tempdir("review-worker-retry");
    let cfg = cfg(&state_dir);
    let (store, mut guard) = seed_review_guard(&state_dir);

    let err = CaduceusError::Worker {
        context: "result",
        stderr: "result file missing".to_string(),
    };
    let class = classify_error(&err);
    assert_eq!(class, FailureClass::Worker);

    let outcome = handle_review_infra_or_retry_for_tests(cfg, &mut guard, &err, class)
        .await
        .expect("dispatch");
    assert_eq!(outcome, TickOutcome::Processed);

    let entry = queue_entry(&store);
    assert_eq!(entry.phase, ReviewPhase::Queued);
    assert_eq!(
        entry.attempts, 1,
        "worker-attributable failure burns the budget"
    );
    assert!(entry.next_attempt_at.is_some(), "backoff must be scheduled");
    assert!(entry
        .last_error
        .as_deref()
        .unwrap_or_default()
        .contains("result file missing"));
}

// ---------------------------------------------------------------------------
// Infrastructure route: backoff requeue, attempts untouched
// ---------------------------------------------------------------------------

#[tokio::test]
async fn infrastructure_requeues_with_backoff() {
    let state_dir = tempdir("review-infra-requeue");
    let cfg = cfg(&state_dir);
    let (store, mut guard) = seed_review_guard(&state_dir);

    let err = CaduceusError::GitHubApi {
        status: 500,
        message: "GitHub transport error".to_string(),
    };
    let class = classify_error(&err);
    assert_eq!(class, FailureClass::Infrastructure);

    let outcome = handle_review_infra_or_retry_for_tests(cfg, &mut guard, &err, class)
        .await
        .expect("dispatch");
    assert_eq!(outcome, TickOutcome::Failed);

    let entry = queue_entry(&store);
    assert_eq!(entry.phase, ReviewPhase::Queued);
    assert_eq!(
        entry.attempts, 0,
        "infrastructure never increments attempts"
    );
    assert!(entry.next_attempt_at.is_some());
    assert!(entry
        .last_error
        .as_deref()
        .unwrap_or_default()
        .contains("GitHub transport error"));
}

// ---------------------------------------------------------------------------
// Finish-persist failure: errors propagate, never report tick success
// ---------------------------------------------------------------------------

/// Overwrite the queue file with garbage so the next store load
/// fails; returns the original bytes for restoration.
fn corrupt_queue(state_dir: &std::path::Path) -> Vec<u8> {
    let queue_path = state_dir.join(caduceus::state::review::REVIEW_QUEUE_FILENAME);
    let backup = std::fs::read(&queue_path).expect("queue file exists after claim");
    std::fs::write(&queue_path, b"not json").expect("corrupt queue file");
    backup
}

fn restore_queue(state_dir: &std::path::Path, backup: &[u8]) {
    let queue_path = state_dir.join(caduceus::state::review::REVIEW_QUEUE_FILENAME);
    std::fs::write(&queue_path, backup).expect("restore queue file");
}

#[tokio::test]
async fn quiet_skip_persist_failure_propagates_and_stays_in_progress() {
    let state_dir = tempdir("review-skip-persist-fails");
    let cfg = cfg(&state_dir);
    let (store, mut guard) = seed_review_guard(&state_dir);
    let backup = corrupt_queue(&state_dir);

    let err = CaduceusError::HeadShaUnavailable {
        sha: "b".repeat(40),
    };
    let class = classify_error(&err);
    let outcome = handle_review_infra_or_retry_for_tests(cfg, &mut guard, &err, class).await;
    assert!(
        outcome.is_err(),
        "failed skip persist must not report tick success"
    );

    restore_queue(&state_dir, &backup);
    let entry = queue_entry(&store);
    assert_eq!(
        entry.phase,
        ReviewPhase::InProgress,
        "failed finish leaves the entry InProgress for the reaper"
    );
}

#[tokio::test]
async fn infrastructure_persist_failure_propagates_and_stays_in_progress() {
    let state_dir = tempdir("review-infra-persist-fails");
    let cfg = cfg(&state_dir);
    let (store, mut guard) = seed_review_guard(&state_dir);
    let backup = corrupt_queue(&state_dir);

    let err = CaduceusError::GitHubApi {
        status: 500,
        message: "GitHub transport error".to_string(),
    };
    let class = classify_error(&err);
    assert_eq!(class, FailureClass::Infrastructure);
    let outcome = handle_review_infra_or_retry_for_tests(cfg, &mut guard, &err, class).await;
    assert!(
        outcome.is_err(),
        "failed infrastructure persist must not report tick success"
    );

    restore_queue(&state_dir, &backup);
    let entry = queue_entry(&store);
    assert_eq!(
        entry.phase,
        ReviewPhase::InProgress,
        "failed finish leaves the entry InProgress for the reaper"
    );
}
