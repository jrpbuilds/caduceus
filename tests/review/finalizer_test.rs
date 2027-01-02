//! Review publication finalizer tests.
//!
//! Coverage:
//!
//! - AC1: FSM transitions persisted and resumed across restart; no
//!   model re-run on GitHub failure (retryable failure →
//!   `FailedRetryable` + persisted backoff, history row untouched).
//! - AC2: stale-generation publication suppressed (history only, no
//!   comment); monotonicity via the store's generation CAS.
//! - AC3: merged → quiet skip + event (cancel-on-merge); publishes
//!   when cancel disabled; closed-unmerged → quiet skip + event;
//!   PR-404 → quiet skip.
//! - AC4: persisted backoff survives a store re-open (restart);
//!   `publication_attempt_count` is separate from worker attempts.
//! - AC5: crash-after-publish-before-mark produces no duplicate
//!   comment (marker adoption / byte-identical idempotency).

use caduceus::config::{Config, PublicationMode};
use caduceus::github::{poll_pr_merge_status, Client, HttpCache};
use caduceus::infra::logging::build_test_subscriber;
use caduceus::review::engine::capture::{
    assemble_capture, persist_capture, CaptureAssembly, CapturePersist, CapturePrepFacts,
};
use caduceus::review::engine::dedupe::TruncatedClusters;
use caduceus::review::engine::finder::FinderOutcome;
use caduceus::review::finalize::{
    EVENT_PUBLISHED, EVENT_PUBLISH_FAILED_RETRYABLE, EVENT_PUBLISH_STARTED,
};
use caduceus::review::sticky_comment::{
    marker_for_generation, render_sticky_comment, RenderInput, REVIEW_MARKER,
};
use caduceus::review::{
    backoff_delay, claim_for_publication, finalize_review, parse_review_result_any,
    DueFinalization, ExecutionStatus, FinalizeOutcome, FindingV1, PublicationState, RepositoryId,
    ReviewResultV1, ReviewState, ReviewTarget, ReviewV1, Severity, TokenUsage, Verdict,
    REVIEW_SCHEMA_VERSION_V1,
};
use caduceus::state::review::{ReviewHistoryRow, ReviewStore};
use chrono::{DateTime, TimeZone, Utc};
use wiremock::matchers::{header, method, path};
use wiremock::{Match, Mock, Request, ResponseTemplate};

use crate::fixtures;
use crate::review_support;

use fixtures::{tempdir, MockGitHub};

const TEST_TOKEN: &str = "ghp_testtoken_value_xyz";
const OWNER: &str = "octocat";
const REPO: &str = "hello-world";
const PR: u64 = 42;
const CREATE_COMMENT: (&str, &str) = ("POST", "/repos/octocat/hello-world/issues/42/comments");
const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

fn repository() -> RepositoryId {
    RepositoryId {
        owner: OWNER.to_string(),
        repo: REPO.to_string(),
    }
}

fn mock_client(gh: &MockGitHub) -> (Client, Config) {
    let state_dir = tempdir("finalize");
    let mut cfg = Config::test_defaults(&state_dir);
    cfg.api_base = gh.uri();
    cfg.github_token = Some(TEST_TOKEN.to_string());
    let cache = HttpCache::open(&state_dir).expect("cache opens");
    let client = Client::with_cache(&cfg, cache).expect("client builds");
    (client, cfg)
}

/// Matches requests that do NOT carry the named header. Disambiguates
/// the unconditional first GET (200 + ETag) from the conditional
/// re-GET (304) on the same path.
struct NoHeader(&'static str);

impl Match for NoHeader {
    fn matches(&self, req: &Request) -> bool {
        !req.headers.contains_key(self.0)
    }
}

fn sample_review() -> ReviewV1 {
    ReviewV1 {
        verdict: Verdict::Pass,
        summary: "looks good".to_string(),
        findings: vec![],
    }
}

fn result_json(review: Option<ReviewV1>) -> String {
    serde_json::to_string(&ReviewResultV1 {
        schema_version: REVIEW_SCHEMA_VERSION_V1,
        status: match review {
            Some(_) => ExecutionStatus::Success,
            None => ExecutionStatus::Failure,
        },
        review,
    })
    .expect("result serializes")
}

fn history_row(run_id: &str, generation: u64, review: Option<ReviewV1>) -> ReviewHistoryRow {
    ReviewHistoryRow {
        review_run_id: run_id.to_string(),
        repository: repository(),
        pull_request: PR,
        head_sha: SHA.to_string(),
        review_generation: generation,
        completed_at: Utc.with_ymd_and_hms(2026, 9, 7, 12, 0, 0).unwrap(),
        result_json: result_json(review),
    }
}

/// Seed a fresh store: `ReviewState` at `generation` in `publication`,
/// plus one durable history row for the run. Returns the store path so
/// a test can re-open it (restart semantics).
fn seeded_store(
    label: &str,
    generation: u64,
    publication: PublicationState,
) -> (ReviewStore, std::path::PathBuf) {
    let dir = tempdir(label);
    let store = ReviewStore::open(&dir).expect("review store opens");
    let mut state = ReviewState::new(repository(), PR, generation);
    state.publication_state = publication;
    store.save_review_state(&state).expect("seed state");
    store
        .append_history(history_row("run-1", generation, Some(sample_review())))
        .expect("seed history");
    (store, dir)
}

fn due(generation: u64) -> DueFinalization {
    DueFinalization {
        repository: repository(),
        pull_request: PR,
        run_generation: generation,
        head_sha: SHA.to_string(),
    }
}

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 9, 7, 13, 0, 0).unwrap()
}

/// The exact rendered body the finalizer publishes for
/// [`sample_review`] (marker adoption tests replay it): the v1
/// document migrates in memory through `parse_review_result_any`
/// and renders through the canonical v3 renderer, exactly as the
/// widened finalizer arm does — including the repo slug, which
/// links the Mockup A meta-line SHA.
fn rendered_body() -> String {
    let migrated =
        parse_review_result_any(&result_json(Some(sample_review()))).expect("sample migrates");
    let review = migrated.review.expect("sample review present");
    let repo_full = format!("{OWNER}/{REPO}");
    render_sticky_comment(&RenderInput {
        review: &review,
        meta: Some(&migrated.meta),
        reviewed_head_sha: SHA,
        current_head_sha: None,
        review_generation: 1,
        publication_mode: PublicationMode::Update,
        repo_full_name: Some(&repo_full),
        show_spend: false,
        min_display_confidence: None,
        is_fork: true,
        rerun_command: None,
    })
}

/// Mount the GitHub endpoints a happy-path publish consumes: the PR
/// lifecycle GET (still open), an empty marker-search page, and the
/// create endpoint returning `comment_id`.
async fn mount_publish_open(gh: &MockGitHub, comment_id: u64) {
    gh.mount(
        "GET",
        &format!("/repos/{OWNER}/{REPO}/pulls/{PR}"),
        serde_json::json!({ "state": "open", "merged": false }),
    )
    .await;
    gh.mount_paged(
        &format!("/repos/{OWNER}/{REPO}/issues/{PR}/comments"),
        vec![serde_json::json!([])],
    )
    .await;
    gh.mount_status(
        "POST",
        &format!("/repos/{OWNER}/{REPO}/issues/{PR}/comments"),
        201,
        serde_json::json!({ "id": comment_id, "body": "" }),
    )
    .await;
}

fn load_state(store: &ReviewStore) -> ReviewState {
    store
        .review_state(&repository(), PR)
        .expect("state read")
        .expect("state row exists")
}

// ---------------------------------------------------------------------------
// AC1 + AC3: happy path — Pending → Publishing → Published
// ---------------------------------------------------------------------------

#[tokio::test]
async fn happy_path_publishes_and_persists_terminal_state() {
    let gh = MockGitHub::start().await;
    mount_publish_open(&gh, 777).await;
    let (client, cfg) = mock_client(&gh);
    let (store, _dir) = seeded_store("fin-happy", 1, PublicationState::Pending);

    let outcome = finalize_review(
        &client,
        &cfg,
        &store,
        &due(1),
        now(),
        &caduceus::review::check_lane::LaneContext::disabled_for_tests(),
    )
    .await
    .expect("finalize succeeds");
    assert_eq!(outcome, FinalizeOutcome::Published);

    let state = load_state(&store);
    assert_eq!(state.publication_state, PublicationState::Published);
    assert_eq!(state.sticky_comment_id, Some(777));
    assert_eq!(state.publication_attempt_count, 1);
    assert_eq!(state.next_publish_at, None);
    assert_eq!(state.last_publish_error, None);
    assert_eq!(state.last_reviewed_head_sha.as_deref(), Some(SHA));
    assert_eq!(state.last_verdict, Some(Verdict::Pass));

    gh.assert_non_get_requests(&[CREATE_COMMENT]).await;
}

// ---------------------------------------------------------------------------
// AC3 row D: merged → quiet skip + event under cancel-on-merge
// ---------------------------------------------------------------------------

#[tokio::test]
#[serial_test::serial]
async fn merged_pr_is_quiet_skip_with_event() {
    let gh = MockGitHub::start().await;
    gh.mount(
        "GET",
        &format!("/repos/{OWNER}/{REPO}/pulls/{PR}"),
        serde_json::json!({
            "state": "closed",
            "merged": true,
            "merge_commit_sha": "ff00ff"
        }),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let (store, dir) = seeded_store("fin-merged", 1, PublicationState::Pending);

    let capture = dir.join("events.log");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&capture)
        .expect("open capture file");
    let (writer, guard) = tracing_appender::non_blocking(file);
    let subscriber = build_test_subscriber(writer);

    let outcome = {
        let _guard = tracing::subscriber::set_default(subscriber);
        finalize_review(
            &client,
            &cfg,
            &store,
            &due(1),
            now(),
            &caduceus::review::check_lane::LaneContext::disabled_for_tests(),
        )
        .await
        .expect("finalize succeeds")
    };
    drop(guard);

    assert_eq!(outcome, FinalizeOutcome::SkippedMerged);
    let body = std::fs::read_to_string(&capture).expect("read capture file");
    assert!(
        body.contains("review_skipped_pr_merged"),
        "skip event missing: {body}"
    );

    let state = load_state(&store);
    assert_eq!(state.publication_state, PublicationState::Published);
    assert_eq!(state.sticky_comment_id, None);
    assert_eq!(state.last_publish_error.as_deref(), Some("merged"));
    assert_eq!(state.last_verdict, Some(Verdict::Pass));
    gh.assert_non_get_requests(&[]).await;
}

#[tokio::test]
async fn merged_pr_publishes_when_cancel_disabled() {
    let gh = MockGitHub::start().await;
    gh.mount(
        "GET",
        &format!("/repos/{OWNER}/{REPO}/pulls/{PR}"),
        serde_json::json!({
            "state": "closed",
            "merged": true,
            "merge_commit_sha": "ff00ff"
        }),
    )
    .await;
    gh.mount_paged(
        &format!("/repos/{OWNER}/{REPO}/issues/{PR}/comments"),
        vec![serde_json::json!([])],
    )
    .await;
    gh.mount_status(
        "POST",
        &format!("/repos/{OWNER}/{REPO}/issues/{PR}/comments"),
        201,
        serde_json::json!({ "id": 901, "body": "" }),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let cfg = {
        let mut cfg = cfg;
        cfg.review = Some(caduceus::config::ReviewConfig {
            cancel_if_merged: false,
            ..review_support::oci_without_ci()
        });
        cfg
    };
    let (store, _dir) = seeded_store("fin-merged-off", 1, PublicationState::Pending);

    let outcome = finalize_review(
        &client,
        &cfg,
        &store,
        &due(1),
        now(),
        &caduceus::review::check_lane::LaneContext::disabled_for_tests(),
    )
    .await
    .expect("finalize succeeds");
    assert_eq!(outcome, FinalizeOutcome::Published, "flag off publishes");
    assert_eq!(load_state(&store).sticky_comment_id, Some(901));
}

#[tokio::test]
#[serial_test::serial]
async fn merged_finalize_keeps_existing_sticky_comment_id() {
    let gh = MockGitHub::start().await;
    gh.mount(
        "GET",
        &format!("/repos/{OWNER}/{REPO}/pulls/{PR}"),
        serde_json::json!({
            "state": "closed",
            "merged": true,
            "merge_commit_sha": "ff00ff"
        }),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let (store, _dir) = seeded_store("fin-merged-keep", 1, PublicationState::Pending);
    let mut state = load_state(&store);
    state.sticky_comment_id = Some(50);
    store.save_review_state(&state).expect("seed sticky id");

    let outcome = finalize_review(
        &client,
        &cfg,
        &store,
        &due(1),
        now(),
        &caduceus::review::check_lane::LaneContext::disabled_for_tests(),
    )
    .await
    .expect("finalize succeeds");
    assert_eq!(outcome, FinalizeOutcome::SkippedMerged);
    assert_eq!(
        load_state(&store).sticky_comment_id,
        Some(50),
        "prior sticky comment must remain"
    );
}

// ---------------------------------------------------------------------------
// AC3 row C: closed-unmerged → quiet skip + event, terminal sentinel
// ---------------------------------------------------------------------------

#[tokio::test]
#[serial_test::serial]
async fn closed_unmerged_is_quiet_skip_with_event() {
    let gh = MockGitHub::start().await;
    gh.mount(
        "GET",
        &format!("/repos/{OWNER}/{REPO}/pulls/{PR}"),
        serde_json::json!({ "state": "closed", "merged": false }),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let (store, dir) = seeded_store("fin-closed", 1, PublicationState::Pending);

    // Capture the skip event around the finalize (serial discipline:
    // callsite interest is cached process-wide). The subscriber is
    // installed for the current thread only; the #[tokio::test]
    // runtime is already driving this future on it.
    let capture = dir.join("events.log");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&capture)
        .expect("open capture file");
    let (writer, guard) = tracing_appender::non_blocking(file);
    let subscriber = build_test_subscriber(writer);

    let outcome = {
        let _guard = tracing::subscriber::set_default(subscriber);
        finalize_review(
            &client,
            &cfg,
            &store,
            &due(1),
            now(),
            &caduceus::review::check_lane::LaneContext::disabled_for_tests(),
        )
        .await
        .expect("finalize succeeds")
    };
    drop(guard);

    assert_eq!(outcome, FinalizeOutcome::SkippedClosedUnmerged);
    // Quiet skip + structured event (row C).
    let body = std::fs::read_to_string(&capture).expect("read capture file");
    assert!(
        body.contains("review_skipped_pr_closed_unmerged"),
        "skip event missing: {body}"
    );

    // Terminal: finalized without publication, no comment created.
    let state = load_state(&store);
    assert_eq!(state.publication_state, PublicationState::Published);
    assert_eq!(state.sticky_comment_id, None);
    assert_eq!(state.last_publish_error.as_deref(), Some("closed_unmerged"));
    gh.assert_non_get_requests(&[]).await;
}

// ---------------------------------------------------------------------------
// AC3 row B: PR-404 → quiet skip, no comment
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pr_not_found_is_quiet_skip() {
    let gh = MockGitHub::start().await;
    gh.mount_status(
        "GET",
        &format!("/repos/{OWNER}/{REPO}/pulls/{PR}"),
        404,
        serde_json::json!({ "message": "Not Found" }),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let (store, _dir) = seeded_store("fin-404", 1, PublicationState::Pending);

    let outcome = finalize_review(
        &client,
        &cfg,
        &store,
        &due(1),
        now(),
        &caduceus::review::check_lane::LaneContext::disabled_for_tests(),
    )
    .await
    .expect("finalize succeeds");
    assert_eq!(outcome, FinalizeOutcome::PrGone);

    let state = load_state(&store);
    assert_eq!(state.publication_state, PublicationState::Published);
    assert_eq!(state.sticky_comment_id, None);
    assert_eq!(state.last_publish_error.as_deref(), Some("pr_not_found"));
    gh.assert_non_get_requests(&[]).await;
}

// ---------------------------------------------------------------------------
// AC1 + AC4: retryable GitHub failure → FailedRetryable + persisted
// backoff; the model is never re-run (history row unchanged)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn github_failure_lands_in_failed_retryable_with_backoff() {
    let gh = MockGitHub::start().await;
    // Lifecycle probe succeeds; the comment create 503s.
    gh.mount(
        "GET",
        &format!("/repos/{OWNER}/{REPO}/pulls/{PR}"),
        serde_json::json!({ "state": "open", "merged": false }),
    )
    .await;
    gh.mount_paged(
        &format!("/repos/{OWNER}/{REPO}/issues/{PR}/comments"),
        vec![serde_json::json!([])],
    )
    .await;
    gh.mount_status(
        "POST",
        &format!("/repos/{OWNER}/{REPO}/issues/{PR}/comments"),
        503,
        serde_json::json!({ "message": "unavailable" }),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let (store, dir) = seeded_store("fin-retry", 1, PublicationState::Pending);

    let outcome = finalize_review(
        &client,
        &cfg,
        &store,
        &due(1),
        now(),
        &caduceus::review::check_lane::LaneContext::disabled_for_tests(),
    )
    .await
    .expect("finalize reports the retryable outcome");
    let next_attempt_at = match outcome {
        FinalizeOutcome::FailedRetryable { next_attempt_at } => next_attempt_at,
        other => panic!("expected FailedRetryable, got {other:?}"),
    };
    assert_eq!(
        next_attempt_at,
        now() + backoff_delay(1),
        "backoff for the first attempt"
    );

    // Retry state persisted: FailedRetryable + backoff + error, and
    // the attempt counter is the PUBLICATION counter (AC4).
    let state = load_state(&store);
    assert_eq!(state.publication_state, PublicationState::FailedRetryable);
    assert_eq!(state.next_publish_at, Some(next_attempt_at));
    assert!(state.last_publish_error.is_some(), "error persisted");
    assert_eq!(state.publication_attempt_count, 1);

    // AC1: the durable result is untouched — no model re-run.
    let rows = store
        .history_for_head_sha(&repository(), PR, SHA)
        .expect("history read");
    assert_eq!(rows.len(), 1, "exactly one history row");
    assert!(
        rows[0].result_json.contains("looks good"),
        "durable result unchanged"
    );

    // AC4: restart — re-open the store from disk; the backoff state
    // survives.
    let reopened = ReviewStore::open(&dir).expect("re-open");
    let state = load_state(&reopened);
    assert_eq!(state.publication_state, PublicationState::FailedRetryable);
    assert_eq!(state.next_publish_at, Some(next_attempt_at));
    assert_eq!(state.publication_attempt_count, 1);

    // Before the backoff elapses the step skips without a GitHub call.
    let gh2 = MockGitHub::start().await;
    let (client2, cfg2) = mock_client(&gh2);
    let outcome = finalize_review(
        &client2,
        &cfg2,
        &reopened,
        &due(1),
        now(),
        &caduceus::review::check_lane::LaneContext::disabled_for_tests(),
    )
    .await
    .expect("finalize succeeds");
    assert_eq!(outcome, FinalizeOutcome::SkipRetryNotDue);
    gh2.assert_no_requests_since(0).await;

    // After the backoff elapses the publication is retried (still
    // from the same durable result — never a model re-run).
    let gh3 = MockGitHub::start().await;
    mount_publish_open(&gh3, 778).await;
    let (client3, cfg3) = mock_client(&gh3);
    let later = now() + backoff_delay(1) + chrono::Duration::seconds(1);
    let outcome = finalize_review(
        &client3,
        &cfg3,
        &reopened,
        &due(1),
        later,
        &caduceus::review::check_lane::LaneContext::disabled_for_tests(),
    )
    .await
    .expect("finalize succeeds");
    assert_eq!(outcome, FinalizeOutcome::Published);
    let state = load_state(&reopened);
    assert_eq!(state.publication_state, PublicationState::Published);
    assert_eq!(state.sticky_comment_id, Some(778));
    assert_eq!(state.publication_attempt_count, 2, "retried once");
}

// A 304 on the lifecycle poll must publish, not retry forever

/// Mount the PR lifecycle endpoint as a two-arm conditional GET:
/// 200 + ETag for the unconditional request, 304 for the re-GET.
async fn mount_pulls_etag_then_304(gh: &MockGitHub) {
    let pulls_path = format!("/repos/{OWNER}/{REPO}/pulls/{PR}");
    gh.mount_with(|_| {
        Mock::given(method("GET"))
            .and(path(pulls_path.as_str()))
            .and(NoHeader("if-none-match"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("etag", "\"abc\"")
                    .set_body_string(r#"{"merged": false, "state": "open"}"#),
            )
            .expect(1)
    })
    .await;
    gh.mount_with(|_| {
        Mock::given(method("GET"))
            .and(path(pulls_path.as_str()))
            .and(header("if-none-match", "\"abc\""))
            .respond_with(ResponseTemplate::new(304))
            .expect(1)
    })
    .await;
}

#[tokio::test]
async fn lifecycle_poll_304_replay_publishes_instead_of_retrying() {
    let gh = MockGitHub::start().await;
    mount_pulls_etag_then_304(&gh).await;
    // Publish-path endpoints: empty marker-search page + create.
    gh.mount_paged(
        &format!("/repos/{OWNER}/{REPO}/issues/{PR}/comments"),
        vec![serde_json::json!([])],
    )
    .await;
    gh.mount_status(
        "POST",
        &format!("/repos/{OWNER}/{REPO}/issues/{PR}/comments"),
        201,
        serde_json::json!({ "id": 779, "body": "" }),
    )
    .await;

    let (client, cfg) = mock_client(&gh);
    let (store, _dir) = seeded_store("fin-304", 1, PublicationState::Pending);

    // Pre-warm the ETag cache through the same client the finalizer
    // will use, so the lifecycle poll below is the conditional GET.
    let warm = poll_pr_merge_status(&client, OWNER, REPO, PR).await;
    assert!(warm.is_ok(), "cache pre-warm poll succeeds");

    // The finalizer's first GitHub call now 304s. It must parse the
    // cached body and publish — NOT land in failed_retryable (the
    // Symptom: publication_state stuck, comment never posts).
    let outcome = finalize_review(
        &client,
        &cfg,
        &store,
        &due(1),
        now(),
        &caduceus::review::check_lane::LaneContext::disabled_for_tests(),
    )
    .await
    .expect("finalize step completes");
    assert_eq!(outcome, FinalizeOutcome::Published);
    let state = load_state(&store);
    assert_eq!(state.publication_state, PublicationState::Published);
    assert_eq!(state.sticky_comment_id, Some(779));
}

// ---------------------------------------------------------------------------
// AC2: stale-generation suppression — history only, no comment
// ---------------------------------------------------------------------------

#[tokio::test]
async fn stale_generation_is_suppressed_without_publishing() {
    let gh = MockGitHub::start().await;
    let (client, cfg) = mock_client(&gh);
    // Current state generation 2 (a newer admission bumped it); the
    // completing run finished under generation 1.
    let (store, _dir) = seeded_store("fin-stale", 2, PublicationState::Pending);

    let outcome = finalize_review(
        &client,
        &cfg,
        &store,
        &due(1),
        now(),
        &caduceus::review::check_lane::LaneContext::disabled_for_tests(),
    )
    .await
    .expect("finalize succeeds");
    assert_eq!(outcome, FinalizeOutcome::SuppressedStaleGeneration);

    gh.assert_no_requests_since(0).await;
    let state = load_state(&store);
    assert_eq!(state.publication_state, PublicationState::Pending);
    assert_eq!(state.publication_attempt_count, 0);

    // History only (AC2): the durable result remains.
    let rows = store
        .history_for_head_sha(&repository(), PR, SHA)
        .expect("history read");
    assert_eq!(rows.len(), 1, "result stays in history");
}

// ---------------------------------------------------------------------------
// AC2: concurrent admission — the stale run's claim loses the
// generation CAS and publication never starts
// ---------------------------------------------------------------------------

#[tokio::test]
async fn concurrent_admission_suppresses_stale_publication() {
    let gh = MockGitHub::start().await;
    let (client, cfg) = mock_client(&gh);
    let (store, _dir) = seeded_store("fin-cas", 1, PublicationState::Pending);

    // A newer admission bumps the generation after run-1 completed.
    let target = ReviewTarget {
        repository: repository(),
        pull_request: PR,
        head_sha: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
        base_sha: "cccccccccccccccccccccccccccccccccccccccc".to_string(),
        base_ref: "main".to_string(),
        merge_base: "dddddddddddddddddddddddddddddddddddddddd".to_string(),
    };
    store
        .enqueue_review(&target)
        .expect("second admission wins the race");
    let current = load_state(&store);
    assert_eq!(current.review_generation, 2, "generation bumped");

    // The stale run's finalization is suppressed before any publish.
    let outcome = finalize_review(
        &client,
        &cfg,
        &store,
        &due(1),
        now(),
        &caduceus::review::check_lane::LaneContext::disabled_for_tests(),
    )
    .await
    .expect("finalize succeeds");
    assert_eq!(outcome, FinalizeOutcome::SuppressedStaleGeneration);
    gh.assert_no_requests_since(0).await;

    // Claim-level check: a generation-regressing save is rejected by
    // the store CAS — `claim_for_publication` maps it to Ok(false).
    let mut stale = current.clone();
    stale.review_generation = 1;
    let claimed = claim_for_publication(&store, &stale).expect("claim checks CAS");
    assert!(!claimed, "regressing claim is rejected");
}

// ---------------------------------------------------------------------------
// AC1 + AC5: crash recovery — `Publishing` claim resumes; the orphaned
// comment is adopted via the marker, never duplicated
// ---------------------------------------------------------------------------

#[tokio::test]
async fn crashed_publishing_claim_resumes_and_publishes() {
    let gh = MockGitHub::start().await;
    // The crashed claim already created the comment whose id was
    // never persisted: the marker search finds it and publish adopts
    // it (byte-identical → Unchanged, no duplicate create).
    gh.mount(
        "GET",
        &format!("/repos/{OWNER}/{REPO}/pulls/{PR}"),
        serde_json::json!({ "state": "open", "merged": false }),
    )
    .await;
    let body = rendered_body();
    Mock::given(method("GET"))
        .and(path("/user"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "login": "caduceus-test" })),
        )
        .mount(gh.server())
        .await;
    gh.mount_paged(
        &format!("/repos/{OWNER}/{REPO}/issues/{PR}/comments"),
        vec![serde_json::json!([serde_json::json!({
            "id": 99,
            // The marker scan matches the UNTAGGED legacy prefix in the
            // list body (the search is generation-aware Task
            // 3; earlier comments parse as gen 0). The GET below
            // returns the freshly-rendered body — the byte-identical
            // compare target.
            "body": format!("an older review body\n{REVIEW_MARKER}"),
            "user": { "login": "caduceus-test" },
        })])],
    )
    .await;
    gh.mount_status(
        "GET",
        &format!("/repos/{OWNER}/{REPO}/issues/comments/99"),
        200,
        serde_json::json!({ "id": 99, "body": body, "user": { "login": "caduceus-test" } }),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let (store, _dir) = seeded_store("fin-crash", 1, PublicationState::Publishing);

    let outcome = finalize_review(
        &client,
        &cfg,
        &store,
        &due(1),
        now(),
        &caduceus::review::check_lane::LaneContext::disabled_for_tests(),
    )
    .await
    .expect("finalize succeeds");
    assert_eq!(
        outcome,
        FinalizeOutcome::PublishedUnchanged,
        "adopted the orphaned marker comment (byte-identical)"
    );

    let state = load_state(&store);
    assert_eq!(state.publication_state, PublicationState::Published);
    assert_eq!(state.sticky_comment_id, Some(99));
    gh.assert_non_get_requests(&[]).await;
}

#[tokio::test]
async fn crash_after_publish_before_mark_never_duplicates() {
    // Crash simulation: the claim is `Publishing` (id not persisted)
    // and the marker comment ALREADY exists with an older body —
    // publish must PATCH the adopted id, not create a second comment.
    let gh = MockGitHub::start().await;
    gh.mount(
        "GET",
        &format!("/repos/{OWNER}/{REPO}/pulls/{PR}"),
        serde_json::json!({ "state": "open", "merged": false }),
    )
    .await;
    Mock::given(method("GET"))
        .and(path("/user"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "login": "caduceus-test" })),
        )
        .mount(gh.server())
        .await;
    gh.mount_paged(
        &format!("/repos/{OWNER}/{REPO}/issues/{PR}/comments"),
        vec![serde_json::json!([serde_json::json!({
            "id": 55,
            "body": format!("an older review body\n{REVIEW_MARKER}"),
            "user": { "login": "caduceus-test" },
        })])],
    )
    .await;
    gh.mount_status(
        "GET",
        &format!("/repos/{OWNER}/{REPO}/issues/comments/55"),
        200,
        serde_json::json!({ "id": 55, "body": "an older review body", "user": { "login": "caduceus-test" } }),
    )
    .await;
    gh.mount_status(
        "PATCH",
        &format!("/repos/{OWNER}/{REPO}/issues/comments/55"),
        200,
        serde_json::json!({ "id": 55, "body": rendered_body() }),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let (store, _dir) = seeded_store("fin-dup", 1, PublicationState::Publishing);

    let outcome = finalize_review(
        &client,
        &cfg,
        &store,
        &due(1),
        now(),
        &caduceus::review::check_lane::LaneContext::disabled_for_tests(),
    )
    .await
    .expect("finalize succeeds");
    assert_eq!(
        outcome,
        FinalizeOutcome::Published,
        "adopted id patched in place"
    );

    gh.assert_non_get_requests(&[("PATCH", "/repos/octocat/hello-world/issues/comments/55")])
        .await;
    assert_eq!(load_state(&store).sticky_comment_id, Some(55));
}

// ---------------------------------------------------------------------------
// Pre-state guards: already-final and missing state
// ---------------------------------------------------------------------------

#[tokio::test]
async fn already_final_skips_without_github_call() {
    let gh = MockGitHub::start().await;
    let (client, cfg) = mock_client(&gh);
    let (store, _dir) = seeded_store("fin-final", 1, PublicationState::Published);

    let outcome = finalize_review(
        &client,
        &cfg,
        &store,
        &due(1),
        now(),
        &caduceus::review::check_lane::LaneContext::disabled_for_tests(),
    )
    .await
    .expect("finalize succeeds");
    assert_eq!(outcome, FinalizeOutcome::AlreadyFinal);
    gh.assert_no_requests_since(0).await;
}

#[tokio::test]
async fn missing_state_row_is_quiet_no_state() {
    let gh = MockGitHub::start().await;
    let (client, cfg) = mock_client(&gh);
    let dir = tempdir("fin-nostate");
    let store = ReviewStore::open(&dir).expect("store opens");

    let outcome = finalize_review(
        &client,
        &cfg,
        &store,
        &due(1),
        now(),
        &caduceus::review::check_lane::LaneContext::disabled_for_tests(),
    )
    .await
    .expect("finalize succeeds");
    assert_eq!(outcome, FinalizeOutcome::NoState);
    gh.assert_no_requests_since(0).await;
}

// ---------------------------------------------------------------------------
// AC1: non-success durable result finalizes quietly (never re-runs)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn failed_execution_result_finalizes_without_publication() {
    let gh = MockGitHub::start().await;
    let (client, cfg) = mock_client(&gh);
    let dir = tempdir("fin-failed");
    let store = ReviewStore::open(&dir).expect("store opens");
    let mut state = ReviewState::new(repository(), PR, 1);
    state.publication_state = PublicationState::Pending;
    store.save_review_state(&state).expect("seed state");
    store
        .append_history(history_row("run-1", 1, None))
        .expect("seed failed-run history");

    let outcome = finalize_review(
        &client,
        &cfg,
        &store,
        &due(1),
        now(),
        &caduceus::review::check_lane::LaneContext::disabled_for_tests(),
    )
    .await
    .expect("finalize succeeds");
    assert_eq!(outcome, FinalizeOutcome::NoState, "quiet finalize");
    gh.assert_no_requests_since(0).await;
    let state = load_state(&store);
    assert_eq!(state.publication_state, PublicationState::Published);
    assert_eq!(
        state.last_publish_error.as_deref(),
        Some("no_publishable_result")
    );
}

// ---------------------------------------------------------------------------
// Due v1 rows publish through the canonical v3
// renderer (in-memory migration); unknown schema versions are
// refused (no HTTP, blob byte-identical) and recorded retryable
// with claim+backoff instead of spinning pre-claim every poll.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn v1_row_publishes_via_canonical_v3_and_unknown_version_refused() {
    // A due v1 row with credential canaries (summary,
    // title, body, path, remediation) and structure-spoof strings
    // (marker-shaped, `</details>`-shaped) in finding text
    // publishes through the canonical v3 renderer: canaries are
    // redacted, spoofs cannot forge structure, and the migrated
    // footer discloses its synthesised fields (R517-B).
    let gh = MockGitHub::start().await;
    mount_publish_open(&gh, 78).await;
    let (client, cfg) = mock_client(&gh);
    let dir = tempdir("fin-v1-canonical");
    let store = ReviewStore::open(&dir).expect("store opens");
    let mut state = ReviewState::new(repository(), PR, 1);
    state.publication_state = PublicationState::Pending;
    store.save_review_state(&state).expect("seed state");
    let hostile = ReviewV1 {
        verdict: Verdict::Fail,
        summary: "summary sk-hunter2longvalue tail".to_string(),
        findings: vec![FindingV1 {
            severity: Severity::Blocking,
            title: format!("title sk-hunter2longvalue {REVIEW_MARKER}"),
            body: format!(
                "body sk-hunter2longvalue </details> {} end",
                marker_for_generation(1)
            ),
            path: Some("src/sk-hunter2longvalue.rs".to_string()),
            line: Some(7),
            remediation: Some("fix sk-hunter2longvalue now".to_string()),
        }],
    };
    store
        .append_history(history_row("run-1", 1, Some(hostile)))
        .expect("seed v1 history");

    let outcome = finalize_review(
        &client,
        &cfg,
        &store,
        &due(1),
        now(),
        &caduceus::review::check_lane::LaneContext::disabled_for_tests(),
    )
    .await
    .expect("finalize succeeds");
    assert_eq!(outcome, FinalizeOutcome::Published);
    let body = posted_comment_body(&gh).await;
    assert!(
        !body.contains("hunter2longvalue"),
        "credential canary redacted everywhere"
    );
    assert!(body.contains("«redacted»"), "redaction marker rendered");
    assert_eq!(
        body.matches(&marker_for_generation(1)).count(),
        2,
        "exactly the renderer head+tail markers; spoofs folded"
    );
    assert!(
        !body.contains("Spend & tokens"),
        "spend footer off by default (show_spend unset)"
    );
    assert!(
        !body.contains("| **Total** | | 0 |"),
        "no fabricated zero usage"
    );
    assert!(
        !body.contains("Provisional"),
        "migrated rows are not provisional"
    );
    assert!(
        body.contains("`legacy-v1-migration`"),
        "synthesised engine label"
    );
    assert!(
        body.contains("0 tool calls"),
        "disclosed synthesised tool-call count"
    );

    // A hand-built schema_version 99 blob is refused with no HTTP
    // and the persisted blob byte-identical, but the refusal is now
    // recorded retryable (claim → FailedRetryable + backoff)
    // instead of spinning pre-claim on every poll. The helper
    // also pins the write-free not-due skip and attempt/backoff
    // growth on the second due cycle (loop-safety P-L1/P-L2).
    assert_unknown_row_recorded_then_backs_off(
        "fin-v99-recorded",
        result_json(Some(sample_review())).replace("\"schema_version\":1", "\"schema_version\":99"),
        "schema",
    )
    .await;
}

// ---------------------------------------------------------------------------
// Backoff schedule (AC4 helper contract)
// ---------------------------------------------------------------------------

#[test]
fn backoff_schedule_is_exponential_with_one_hour_cap() {
    // P-L4: floor (n=0) and mid-growth (n=4) now asserted too.
    assert_eq!(backoff_delay(0), chrono::Duration::seconds(30));
    assert_eq!(backoff_delay(1), chrono::Duration::seconds(60));
    assert_eq!(backoff_delay(2), chrono::Duration::seconds(120));
    assert_eq!(backoff_delay(3), chrono::Duration::seconds(240));
    assert_eq!(backoff_delay(4), chrono::Duration::seconds(480));
    assert_eq!(backoff_delay(5), chrono::Duration::seconds(960));
    assert_eq!(backoff_delay(6), chrono::Duration::seconds(1920));
    // Cap: 2^7 * 30s = 3840s > 3600s → 1h; everything above stays 1h.
    assert_eq!(backoff_delay(7), chrono::Duration::seconds(3600));
    assert_eq!(backoff_delay(12), chrono::Duration::seconds(3600));
    assert_eq!(backoff_delay(50), chrono::Duration::seconds(3600));
}

// ---------------------------------------------------------------------------
// Unknown-version + corrupt rows record a retryable
// refusal (claim-first) instead of spinning pre-claim. Pins below
// cover prep pins 1-5 plus loop-safety P-L1..P-L6
// (caduceus-515-loop-safety.md).
// ---------------------------------------------------------------------------

/// Seed `blob` as the sole due row for PR 42 and drive the full
/// refusal lifecycle: recorded retryable at attempt 1 (+60s), a
/// write-free skip while not due, then attempt 2 with grown
/// backoff (+120s) once due. No HTTP and no blob mutation ever.
async fn assert_unknown_row_recorded_then_backs_off(label: &str, blob: String, error_needle: &str) {
    let gh = MockGitHub::start().await;
    let (client, cfg) = mock_client(&gh);
    let dir = tempdir(label);
    let store = ReviewStore::open(&dir).expect("store opens");
    let mut state = ReviewState::new(repository(), PR, 1);
    state.publication_state = PublicationState::Pending;
    store.save_review_state(&state).expect("seed state");
    store
        .append_history(ReviewHistoryRow {
            review_run_id: "run-unknown".to_string(),
            repository: repository(),
            pull_request: PR,
            head_sha: SHA.to_string(),
            review_generation: 1,
            completed_at: Utc.with_ymd_and_hms(2026, 9, 7, 12, 0, 0).unwrap(),
            result_json: blob.clone(),
        })
        .expect("seed unknown history");

    let blob_intact = |store: &ReviewStore| {
        let rows = store
            .history_for_head_sha(&repository(), PR, SHA)
            .expect("history read");
        assert_eq!(
            rows.last().expect("seeded row").result_json,
            blob,
            "persisted blob byte-identical"
        );
    };

    // First refusal: recorded retryable, attempt 1, 60s backoff.
    let t0 = now();
    let outcome = finalize_review(
        &client,
        &cfg,
        &store,
        &due(1),
        t0,
        &caduceus::review::check_lane::LaneContext::disabled_for_tests(),
    )
    .await
    .expect("first refusal records a retryable outcome");
    let next_attempt_at = match outcome {
        FinalizeOutcome::FailedRetryable { next_attempt_at } => next_attempt_at,
        _ => panic!("expected FailedRetryable outcome"),
    };
    assert_eq!(
        next_attempt_at,
        t0 + backoff_delay(1),
        "first refusal backs off 60s"
    );
    let recorded = load_state(&store);
    assert_eq!(
        recorded.publication_state,
        PublicationState::FailedRetryable,
        "refusal recorded as failed-retryable"
    );
    assert_eq!(
        recorded.publication_attempt_count, 1,
        "claim consumed exactly once"
    );
    assert_eq!(
        recorded.next_publish_at,
        Some(t0 + backoff_delay(1)),
        "backoff persisted"
    );
    assert!(
        recorded
            .last_publish_error
            .as_deref()
            .unwrap_or("")
            .contains(error_needle),
        "persisted error names the refusal cause"
    );
    gh.assert_no_requests_since(0).await;
    blob_intact(&store);

    // P-L2: while not due the poll is a pure skip — no re-record,
    // no state rewrite, no HTTP.
    let outcome = finalize_review(
        &client,
        &cfg,
        &store,
        &due(1),
        t0 + chrono::Duration::seconds(30),
        &caduceus::review::check_lane::LaneContext::disabled_for_tests(),
    )
    .await
    .expect("not-due poll succeeds");
    assert_eq!(
        outcome,
        FinalizeOutcome::SkipRetryNotDue,
        "not-due poll skips"
    );
    let after_skip = load_state(&store);
    assert_eq!(
        after_skip.publication_attempt_count, recorded.publication_attempt_count,
        "skip must not re-record the attempt"
    );
    assert_eq!(
        after_skip.next_publish_at, recorded.next_publish_at,
        "skip must not move the backoff"
    );
    assert_eq!(
        after_skip.last_publish_error, recorded.last_publish_error,
        "skip must not rewrite the persisted error"
    );
    gh.assert_no_requests_since(0).await;

    // P-L1: once due, the refusal re-records with attempt 2 and
    // grown backoff — catching a missing local claim mirror
    // (which would freeze the attempt at 0 with a flat 30s delay).
    let t1 = t0 + backoff_delay(1) + chrono::Duration::seconds(1);
    let outcome = finalize_review(
        &client,
        &cfg,
        &store,
        &due(1),
        t1,
        &caduceus::review::check_lane::LaneContext::disabled_for_tests(),
    )
    .await
    .expect("due refusal re-records");
    let next_attempt_at = match outcome {
        FinalizeOutcome::FailedRetryable { next_attempt_at } => next_attempt_at,
        _ => panic!("expected FailedRetryable outcome on second cycle"),
    };
    assert_eq!(
        next_attempt_at,
        t1 + backoff_delay(2),
        "second refusal backs off 120s"
    );
    let recorded = load_state(&store);
    assert_eq!(recorded.publication_attempt_count, 2, "attempt advances");
    assert_eq!(
        recorded.next_publish_at,
        Some(t1 + backoff_delay(2)),
        "grown backoff persisted"
    );
    gh.assert_no_requests_since(0).await;
    blob_intact(&store);
}

#[tokio::test]
async fn forward_v4_row_records_retryable_like_v99() {
    assert_unknown_row_recorded_then_backs_off(
        "fin-v4-recorded",
        result_json(Some(sample_review())).replace("\"schema_version\":1", "\"schema_version\":4"),
        "schema_version 4 is not supported (this daemon accepts 3)",
    )
    .await;
}

#[tokio::test]
async fn unknown_version_v1_shaped_row_records_refusal_without_publish() {
    // A v1-shaped document (valid v1 otherwise) relabelled to an
    // unknown version takes the recorded refusal (claim + backoff,
    // zero HTTP, blob intact) instead of any publish. Absent-version
    // rows cannot reach the finalizer through the store (append
    // validation requires an integer `schema_version`).
    assert_unknown_row_recorded_then_backs_off(
        "fin-v1-shaped-unknown",
        result_json(Some(sample_review())).replace("\"schema_version\":1", "\"schema_version\":99"),
        "schema_version 99 is not supported (this daemon accepts 3)",
    )
    .await;
}

#[tokio::test]
async fn schema_v2_row_records_typed_refusal() {
    let migrated =
        parse_review_result_any(&result_json(Some(sample_review()))).expect("sample migrates");
    let blob_v2 = serde_json::to_string(&migrated).expect("v3 blob serializes");
    let blob_v2 = blob_v2.replace("\"schema_version\":3", "\"schema_version\":2");
    assert!(blob_v2.contains("\"meta\""), "v2 blob carries meta");
    assert_unknown_row_recorded_then_backs_off(
        "fin-v2-recorded",
        blob_v2,
        "schema_version 2 is not supported (this daemon accepts 3)",
    )
    .await;
}

#[tokio::test]
async fn relabelled_v3_row_records_retryable_and_genuine_v3_publishes() {
    // A genuine v3 document relabelled to a version this binary
    // does not know takes the same recorded refusal (the refusal
    // is binary-relative). The genuine v3 blob publishing proves
    // the version boundary behaviourally.
    let migrated =
        parse_review_result_any(&result_json(Some(sample_review()))).expect("sample migrates");
    let blob_v3 = serde_json::to_string(&migrated).expect("v3 blob serializes");
    assert!(
        blob_v3.contains("\"schema_version\":3"),
        "genuine v3 blob carries version 3"
    );

    let gh = MockGitHub::start().await;
    mount_publish_open(&gh, 79).await;
    let (client, cfg) = mock_client(&gh);
    let dir = tempdir("fin-v3-genuine");
    let store = ReviewStore::open(&dir).expect("store opens");
    let mut state = ReviewState::new(repository(), PR, 1);
    state.publication_state = PublicationState::Pending;
    store.save_review_state(&state).expect("seed state");
    store
        .append_history(ReviewHistoryRow {
            review_run_id: "run-v3".to_string(),
            repository: repository(),
            pull_request: PR,
            head_sha: SHA.to_string(),
            review_generation: 1,
            completed_at: Utc.with_ymd_and_hms(2026, 9, 7, 12, 0, 0).unwrap(),
            result_json: blob_v3.clone(),
        })
        .expect("seed v3 history");
    let outcome = finalize_review(
        &client,
        &cfg,
        &store,
        &due(1),
        now(),
        &caduceus::review::check_lane::LaneContext::disabled_for_tests(),
    )
    .await
    .expect("genuine v3 finalizes");
    assert_eq!(outcome, FinalizeOutcome::Published, "genuine v3 publishes");
    gh.assert_non_get_requests(&[CREATE_COMMENT]).await;

    assert_unknown_row_recorded_then_backs_off(
        "fin-v3-relabelled",
        blob_v3.replace("\"schema_version\":3", "\"schema_version\":99"),
        "schema_version 99 is not supported (this daemon accepts 3)",
    )
    .await;
}

#[tokio::test]
async fn corrupt_current_version_blob_refuses_with_malformed_error() {
    // A current-version blob corrupted on disk never reaches the
    // finalizer parse: the store loader validates v3 blobs at read
    // and refuses the row with a malformed-document error before
    // any claim is consumed or GitHub call is made.
    let gh = MockGitHub::start().await;
    let (client, cfg) = mock_client(&gh);
    let dir = tempdir("fin-corrupt-recorded");
    let store = ReviewStore::open(&dir).expect("store opens");
    let mut state = ReviewState::new(repository(), PR, 1);
    state.publication_state = PublicationState::Pending;
    store.save_review_state(&state).expect("seed state");
    store
        .append_history(history_row("run-corrupt", 1, Some(sample_review())))
        .expect("seed valid history");

    let history_path = dir.join("review_history.json");
    let raw = std::fs::read_to_string(&history_path).expect("read history file");
    let mut doc: serde_json::Value = serde_json::from_str(&raw).expect("history parses");
    doc["rows"][0]["result_json"] =
        serde_json::Value::String("{\"schema_version\":3,\"unexpected\":true}".to_string());
    std::fs::write(&history_path, doc.to_string()).expect("corrupt history file");

    let err = finalize_review(
        &client,
        &cfg,
        &store,
        &due(1),
        now(),
        &caduceus::review::check_lane::LaneContext::disabled_for_tests(),
    )
    .await
    .expect_err("corrupt current-version blob must surface as an error");
    assert!(
        err.to_string().contains("malformed"),
        "refusal names the malformation: {err}"
    );
    gh.assert_no_requests_since(0).await;

    let state = load_state(&store);
    assert_eq!(
        state.publication_state,
        PublicationState::Pending,
        "no claim consumed before the load refusal"
    );
    assert_eq!(state.publication_attempt_count, 0);
}

#[tokio::test]
async fn publishing_strand_heals_into_retryable_on_next_poll() {
    // P-L5: a post-claim crash strand (Publishing, no next due,
    // attempt already consumed) records retryable on the next
    // finalize instead of dead-ending.
    let gh = MockGitHub::start().await;
    let (client, cfg) = mock_client(&gh);
    let dir = tempdir("fin-strand-heal");
    let store = ReviewStore::open(&dir).expect("store opens");
    let mut state = ReviewState::new(repository(), PR, 1);
    state.publication_state = PublicationState::Publishing;
    state.publication_attempt_count = 1;
    state.next_publish_at = None;
    store
        .save_review_state(&state)
        .expect("seed stranded state");
    let blob99 =
        result_json(Some(sample_review())).replace("\"schema_version\":1", "\"schema_version\":99");
    store
        .append_history(ReviewHistoryRow {
            review_run_id: "run-strand".to_string(),
            repository: repository(),
            pull_request: PR,
            head_sha: SHA.to_string(),
            review_generation: 1,
            completed_at: Utc.with_ymd_and_hms(2026, 9, 7, 12, 0, 0).unwrap(),
            result_json: blob99,
        })
        .expect("seed stranded history");

    let outcome = finalize_review(
        &client,
        &cfg,
        &store,
        &due(1),
        now(),
        &caduceus::review::check_lane::LaneContext::disabled_for_tests(),
    )
    .await
    .expect("stranded row records a retryable outcome");
    let next_attempt_at = match outcome {
        FinalizeOutcome::FailedRetryable { next_attempt_at } => next_attempt_at,
        _ => panic!("expected FailedRetryable outcome for stranded row"),
    };
    assert_eq!(
        next_attempt_at,
        now() + backoff_delay(2),
        "healed strand backs off at attempt 2"
    );
    let healed = load_state(&store);
    assert_eq!(
        healed.publication_state,
        PublicationState::FailedRetryable,
        "strand healed into failed-retryable"
    );
    assert_eq!(
        healed.publication_attempt_count, 2,
        "attempt advances past the strand"
    );
    gh.assert_no_requests_since(0).await;
}

#[tokio::test]
async fn unknown_sibling_does_not_block_same_poll_publish() {
    // Prep pin 5 + P-L3: one poll records the unknown row exactly
    // once (failed_retryable, not errors) while its valid sibling
    // publishes in the same poll; an immediate second poll makes
    // no further POST and does not re-record the refused row.
    const PR_OTHER: u64 = 43;
    let gh = MockGitHub::start().await;
    gh.mount(
        "GET",
        &format!("/repos/{OWNER}/{REPO}/pulls/{PR_OTHER}"),
        serde_json::json!({ "state": "open", "merged": false }),
    )
    .await;
    gh.mount_paged(
        &format!("/repos/{OWNER}/{REPO}/issues/{PR_OTHER}/comments"),
        vec![serde_json::json!([])],
    )
    .await;
    gh.mount_status(
        "POST",
        &format!("/repos/{OWNER}/{REPO}/issues/{PR_OTHER}/comments"),
        201,
        serde_json::json!({ "id": 880, "body": "" }),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let dir = tempdir("fin-sibling");
    let store = ReviewStore::open(&dir).expect("store opens");

    // PR 42: unknown-version row.
    let mut refused = ReviewState::new(repository(), PR, 1);
    refused.publication_state = PublicationState::Pending;
    store
        .save_review_state(&refused)
        .expect("seed refused state");
    let blob99 =
        result_json(Some(sample_review())).replace("\"schema_version\":1", "\"schema_version\":99");
    store
        .append_history(ReviewHistoryRow {
            review_run_id: "run-sibling-unknown".to_string(),
            repository: repository(),
            pull_request: PR,
            head_sha: SHA.to_string(),
            review_generation: 1,
            completed_at: Utc.with_ymd_and_hms(2026, 9, 7, 12, 0, 0).unwrap(),
            result_json: blob99,
        })
        .expect("seed unknown history");

    // PR 43: valid v1 row (publishes via canonical v3).
    let mut valid = ReviewState::new(repository(), PR_OTHER, 1);
    valid.publication_state = PublicationState::Pending;
    store.save_review_state(&valid).expect("seed valid state");
    store
        .append_history(ReviewHistoryRow {
            review_run_id: "run-sibling-valid".to_string(),
            repository: repository(),
            pull_request: PR_OTHER,
            head_sha: SHA.to_string(),
            review_generation: 1,
            completed_at: Utc.with_ymd_and_hms(2026, 9, 7, 12, 0, 0).unwrap(),
            result_json: result_json(Some(sample_review())),
        })
        .expect("seed valid history");

    let stats = caduceus::daemon::tick::review_finalize_step::poll_publication_step_for_tests(
        &client, &cfg, &store,
    )
    .await
    .expect("poll succeeds");
    assert_eq!(stats.failed_retryable, 1, "refusal recorded retryable");
    assert_eq!(stats.errors, 0, "refusal is not a poll error");
    assert_eq!(stats.published, 1, "sibling published in the same poll");
    let sibling_writes = [("POST", "/repos/octocat/hello-world/issues/43/comments")];
    gh.assert_non_get_requests(&sibling_writes).await;

    let refused_state = store
        .review_state(&repository(), PR)
        .expect("state read")
        .expect("refused state row exists");
    assert_eq!(
        refused_state.publication_state,
        PublicationState::FailedRetryable,
        "refused row recorded retryable"
    );
    assert_eq!(
        refused_state.publication_attempt_count, 1,
        "recorded exactly once"
    );
    let valid_state = store
        .review_state(&repository(), PR_OTHER)
        .expect("state read")
        .expect("valid state row exists");
    assert_eq!(
        valid_state.publication_state,
        PublicationState::Published,
        "sibling published"
    );
    assert_eq!(valid_state.sticky_comment_id, Some(880));

    // Immediate second poll: refused row is not-due (no
    // re-record), published sibling stays final — still one POST.
    let stats = caduceus::daemon::tick::review_finalize_step::poll_publication_step_for_tests(
        &client, &cfg, &store,
    )
    .await
    .expect("second poll succeeds");
    assert_eq!(stats.failed_retryable, 0, "no re-record while not due");
    assert_eq!(stats.errors, 0, "second poll has no errors");
    gh.assert_non_get_requests(&sibling_writes).await;
    let refused_state = store
        .review_state(&repository(), PR)
        .expect("state read")
        .expect("refused state row exists");
    assert_eq!(
        refused_state.publication_attempt_count, 1,
        "attempt unchanged while not due"
    );
}

// Publish-event capture (per-transition emission
// tests). Serial discipline: tracing callsite interest is cached
// process-wide; the subscriber is installed for the current thread
// only, and the #[tokio::test] runtime drives the future on it.

#[tokio::test]
#[serial_test::serial]
async fn publish_started_and_published_emit_on_happy_path() {
    let gh = MockGitHub::start().await;
    mount_publish_open(&gh, 777).await;
    let (client, cfg) = mock_client(&gh);
    let (store, dir) = seeded_store("fin-publish-event", 1, PublicationState::Pending);

    let capture = dir.join("events.log");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&capture)
        .expect("open capture file");
    let (writer, appender_guard) = tracing_appender::non_blocking(file);
    let subscriber = build_test_subscriber(writer);

    let outcome = {
        let _guard = tracing::subscriber::set_default(subscriber);
        finalize_review(
            &client,
            &cfg,
            &store,
            &due(1),
            now(),
            &caduceus::review::check_lane::LaneContext::disabled_for_tests(),
        )
        .await
        .expect("finalize succeeds")
    };
    drop(appender_guard);

    assert_eq!(outcome, FinalizeOutcome::Published);

    let body = std::fs::read_to_string(&capture).expect("read capture file");
    // The publish transition emits started → published.
    for expected in [EVENT_PUBLISH_STARTED, EVENT_PUBLISHED] {
        assert!(body.contains(expected), "missing {expected}: {body}");
    }
    assert!(
        !body.contains(EVENT_PUBLISH_FAILED_RETRYABLE),
        "retryable-failure leaked into the published path: {body}"
    );
}

#[tokio::test]
#[serial_test::serial]
async fn publish_failed_retryable_emits_on_github_failure() {
    let gh = MockGitHub::start().await;
    gh.mount(
        "GET",
        &format!("/repos/{OWNER}/{REPO}/pulls/{PR}"),
        serde_json::json!({ "state": "open", "merged": false }),
    )
    .await;
    gh.mount_paged(
        &format!("/repos/{OWNER}/{REPO}/issues/{PR}/comments"),
        vec![serde_json::json!([])],
    )
    .await;
    gh.mount_status(
        "POST",
        &format!("/repos/{OWNER}/{REPO}/issues/{PR}/comments"),
        503,
        serde_json::json!({ "message": "unavailable" }),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let (store, dir) = seeded_store("fin-fail-event", 1, PublicationState::Pending);

    let capture = dir.join("events.log");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&capture)
        .expect("open capture file");
    let (writer, appender_guard) = tracing_appender::non_blocking(file);
    let subscriber = build_test_subscriber(writer);

    let outcome = {
        let _guard = tracing::subscriber::set_default(subscriber);
        finalize_review(
            &client,
            &cfg,
            &store,
            &due(1),
            now(),
            &caduceus::review::check_lane::LaneContext::disabled_for_tests(),
        )
        .await
        .expect("finalize succeeds")
    };
    drop(appender_guard);

    assert!(matches!(outcome, FinalizeOutcome::FailedRetryable { .. }));

    let body = std::fs::read_to_string(&capture).expect("read capture file");
    // The retryable-failure transition emits started →
    // publish_failed_retryable; the comment was never published.
    for expected in [EVENT_PUBLISH_STARTED, EVENT_PUBLISH_FAILED_RETRYABLE] {
        assert!(body.contains(expected), "missing {expected}: {body}");
    }
    assert!(
        !body.contains(EVENT_PUBLISHED),
        "published leaked into the failed path: {body}"
    );
}

// Update banner wiring — finalize passes the generation

async fn posted_comment_body(gh: &MockGitHub) -> String {
    let writes: Vec<_> = gh
        .recorded_requests()
        .await
        .into_iter()
        .filter(|r| r.method.as_str() != "GET")
        .collect();
    assert_eq!(writes.len(), 1, "exactly one comment POST");
    let post = &writes[0];
    assert_eq!((post.method.as_str(), post.url.path()), CREATE_COMMENT);
    let payload: serde_json::Value = serde_json::from_slice(&post.body).expect("POST body is JSON");
    payload["body"].as_str().expect("body field").to_string()
}

#[tokio::test]
async fn generation_two_finalize_publishes_banner_body() {
    let gh = MockGitHub::start().await;
    mount_publish_open(&gh, 601).await;
    let (client, cfg) = mock_client(&gh);
    let (store, _dir) = seeded_store("fin-banner", 2, PublicationState::Pending);

    let outcome = finalize_review(
        &client,
        &cfg,
        &store,
        &due(2),
        now(),
        &caduceus::review::check_lane::LaneContext::disabled_for_tests(),
    )
    .await
    .expect("finalize succeeds");
    assert_eq!(outcome, FinalizeOutcome::Published);

    // `SHA` is forty `a`s (finalizer_test.rs:43), so the 12-char
    // prefix is "aaaaaaaaaaaa". Build the expected fragment from the
    // const so the assertion tracks it.
    let body = posted_comment_body(&gh).await;
    let expected = format!(
        "> [!IMPORTANT]\n> Updated for commit `{}` (review generation 2)",
        &SHA[..12]
    );
    assert!(
        body.contains(&expected),
        "banner on the wire for gen 2: {body}"
    );
}

#[tokio::test]
async fn generation_one_finalize_publishes_without_banner() {
    let gh = MockGitHub::start().await;
    mount_publish_open(&gh, 602).await;
    let (client, cfg) = mock_client(&gh);
    let (store, _dir) = seeded_store("fin-banner-one", 1, PublicationState::Pending);

    let outcome = finalize_review(
        &client,
        &cfg,
        &store,
        &due(1),
        now(),
        &caduceus::review::check_lane::LaneContext::disabled_for_tests(),
    )
    .await
    .expect("finalize succeeds");
    assert_eq!(outcome, FinalizeOutcome::Published);

    let body = posted_comment_body(&gh).await;
    assert!(!body.contains("[!IMPORTANT]"), "no banner on gen 1: {body}");
    assert!(
        body.starts_with(&marker_for_generation(1)),
        "marker still first"
    );
}

// New-comment publication mode wiring — the finalizer reads
// `publication_mode` from `cfg.review()` and the publish branch +
// banner suppression follow

/// Clone `cfg` with `review.publication_mode = NewComment`.
fn new_comment_cfg(mut cfg: Config) -> Config {
    cfg.review = Some(caduceus::config::ReviewConfig {
        publication_mode: PublicationMode::NewComment,
        ..review_support::oci_without_ci()
    });
    cfg
}

#[tokio::test]
async fn new_comment_finalize_creates_second_comment_and_repoints_id() {
    let gh = MockGitHub::start().await;
    gh.mount(
        "GET",
        &format!("/repos/{OWNER}/{REPO}/pulls/{PR}"),
        serde_json::json!({ "state": "open", "merged": false }),
    )
    .await;
    // Comment list shows ONLY the gen-1 comment (id 50) — the state's
    // sticky_comment_id points at it, but new_comment mode must NOT
    // PATCH it; the gen-2 marker search finds nothing and creates 51.
    gh.mount_paged(
        &format!("/repos/{OWNER}/{REPO}/issues/{PR}/comments"),
        vec![serde_json::json!([serde_json::json!({
            "id": 50,
            "body": rendered_body(),
        })])],
    )
    .await;
    gh.mount_status(
        "POST",
        &format!("/repos/{OWNER}/{REPO}/issues/{PR}/comments"),
        201,
        serde_json::json!({ "id": 51, "body": "" }),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let cfg = new_comment_cfg(cfg);
    let (store, _dir) = seeded_store("fin-nc", 2, PublicationState::Pending);
    let mut state = load_state(&store);
    state.sticky_comment_id = Some(50); // gen-1's comment
    store.save_review_state(&state).expect("seed sticky id");

    let outcome = finalize_review(
        &client,
        &cfg,
        &store,
        &due(2),
        now(),
        &caduceus::review::check_lane::LaneContext::disabled_for_tests(),
    )
    .await
    .expect("finalize succeeds");
    assert_eq!(outcome, FinalizeOutcome::Published);

    let state = load_state(&store);
    assert_eq!(
        state.sticky_comment_id,
        Some(51),
        "sticky_comment_id re-points to the gen-2 comment"
    );
    let body = posted_comment_body(&gh).await;
    assert!(
        body.starts_with(&marker_for_generation(2)),
        "created body carries the gen-2 marker: {body}"
    );
    assert!(
        !body.contains("[!IMPORTANT]"),
        "no banner in new_comment mode"
    );
}

#[tokio::test]
async fn stale_generation_suppression_holds_in_new_comment_mode() {
    let gh = MockGitHub::start().await;
    let (client, cfg) = mock_client(&gh);
    let cfg = new_comment_cfg(cfg);
    // Current state generation 2; the completing run finished under
    // generation 1 — same fixture as the update-mode suppression test,
    // but the cfg declares new_comment mode. The guard returns
    // before any HTTP call regardless of mode.
    let (store, _dir) = seeded_store("fin-nc-stale", 2, PublicationState::Pending);

    let outcome = finalize_review(
        &client,
        &cfg,
        &store,
        &due(1),
        now(),
        &caduceus::review::check_lane::LaneContext::disabled_for_tests(),
    )
    .await
    .expect("finalize succeeds");
    assert_eq!(outcome, FinalizeOutcome::SuppressedStaleGeneration);
    gh.assert_no_requests_since(0).await;
}

/// Schema v2 rows are unsupported: the finalizer records the
/// refusal retryable with backoff and never publishes (same
/// posture as unknown future versions).
#[tokio::test]
async fn v2_row_records_retryable_without_publish() {
    assert_unknown_row_recorded_then_backs_off(
        "fin-v2-recorded",
        result_json(Some(sample_review())).replace("\"schema_version\":1", "\"schema_version\":2"),
        "schema",
    )
    .await;
}

/// Native v3 rows publish through the canonical renderer
/// (T12): the generalised peek routes `Some(3)` to the canonical
/// arm; a gate_ran row carries no provisional marker (T14).
#[tokio::test]
async fn native_v3_row_publishes_through_canonical_renderer() {
    let gh = MockGitHub::start().await;
    mount_publish_open(&gh, 889).await;
    let (client, cfg) = mock_client(&gh);
    let (store, _dir) = seeded_store("fin-v3", 1, PublicationState::Pending);

    let v3 = caduceus::review::ReviewResult {
        schema_version: caduceus::review::REVIEW_SCHEMA_VERSION,
        status: ExecutionStatus::Success,
        review: Some(caduceus::review::Review {
            verdict: Verdict::Pass,
            summary: "gated clean".to_string(),
            findings: vec![],
        }),
        meta: caduceus::review::RunMeta {
            engine_version: "caduceus-engine-3".to_string(),
            finder_model: Some("test-model".to_string()),
            verifier_model: None,
            synth_model: None,
            usage: None,
            tool_calls: 0,
            started_at: None,
            finished_at: None,
            migrated_from_schema_version: None,
            rubric_version: None,
            gate_ran: true,
            lane_failures: vec![],
            degraded_reason: None,
            usage_calls_total: 0,
            usage_prompt_n: 0,
            usage_completion_n: 0,
            usage_total_n: 0,
            usd_ceiling_micro: 0,
            usd_pooled_micro: 0,
            usd_upstream_micro: 0,
            usd_computed_micro: 0,
            usd_estimated_micro: 0,
            usd_unavailable_n: 0,
            billed_equiv_tokens: None,
            billed_equiv_incomplete_n: 0,
            counted_face_tokens: None,
            weighted_charged_tokens: None,
            cached_read_tokens: 0,
            cached_read_incomplete_n: 0,
            leg_weight_stage: String::new(),
            finder_usage: None,
            verifier_usage: None,
            synth_usage: None,
            finder_usd_micro: None,
            verifier_usd_micro: None,
            synth_usd_micro: None,
            finder_tool_calls: None,
            verifier_tool_calls: None,
            synth_tool_calls: None,
            gate_mode: None,
            coverage: None,
        },
    };
    let row = ReviewHistoryRow {
        review_run_id: "run-v3".to_string(),
        repository: repository(),
        pull_request: PR,
        head_sha: SHA.to_string(),
        review_generation: 1,
        completed_at: Utc.with_ymd_and_hms(2026, 9, 7, 12, 0, 0).unwrap(),
        result_json: serde_json::to_string(&v3).expect("v3 serializes"),
    };
    store.append_history(row).expect("seed v3 history");

    let outcome = finalize_review(
        &client,
        &cfg,
        &store,
        &due(1),
        now(),
        &caduceus::review::check_lane::LaneContext::disabled_for_tests(),
    )
    .await
    .expect("finalize succeeds");
    assert_eq!(outcome, FinalizeOutcome::Published);
    let state = load_state(&store);
    assert_eq!(state.last_verdict, Some(Verdict::Pass));
    let body = posted_comment_body(&gh).await;
    assert!(
        !body.contains("provisional: no verifier yet"),
        "gate_ran v3 row is not provisional:\n{body}"
    );
    assert!(
        body.contains("gated clean"),
        "summary in POST body:\n{body}"
    );
}

// ---------------------------------------------------------------------------
// Provenance `-oci` suffix: runs that executed via the OCI binary
// layer stamp `-oci` onto the published engine identifier
// (render-only; the stored row keeps the bare version).
// In-process executions render unchanged.
// ---------------------------------------------------------------------------

/// Clone `cfg` into the binary-worker shape: OCI executor, sandbox
/// stanza with model + worker-key pass-env, and `review.engine`
/// set to `engine`.
fn provenance_cfg(mut cfg: Config, engine: caduceus::config::ReviewEngine) -> Config {
    cfg.sandbox = Some(caduceus::config::SandboxConfig {
        engine: caduceus::executor::SandboxEngine::Docker,
        image: "caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            .to_string(),
        pull_policy: Default::default(),
        resources: caduceus::config::SandboxResources {
            cpus: 1.0,
            memory_mb: 512,
            pids: 64,
            tmpfs_mb: 64,
            shm_mb: 64,
        },
        network: Default::default(),
        pass_env: vec![
            caduceus::executor::sandbox_spec::WORKER_LLM_API_KEY_ENV.to_string(),
        ],
        model: Some("test-model".to_string()),
        base_url: None,
        verifier_model: None,
        stop_timeout_seconds: 10,
        kill_timeout_seconds: 5,
        reconcile_timeout_seconds: 60,
        reserved_host_disk_mb: 2048,
    });
    cfg.review = Some(caduceus::config::ReviewConfig {
        engine,
        ..review_support::oci_without_ci()
    });
    cfg
}

/// A native v3 history row carrying `engine_version`.
fn v3_history_row(engine_version: &str) -> ReviewHistoryRow {
    let v3 = caduceus::review::ReviewResult {
        schema_version: caduceus::review::REVIEW_SCHEMA_VERSION,
        status: ExecutionStatus::Success,
        review: Some(caduceus::review::Review {
            verdict: Verdict::Pass,
            summary: "provenance check".to_string(),
            findings: vec![],
        }),
        meta: caduceus::review::RunMeta {
            engine_version: engine_version.to_string(),
            finder_model: Some("test-model".to_string()),
            verifier_model: None,
            synth_model: None,
            usage: None,
            tool_calls: 0,
            started_at: None,
            finished_at: None,
            migrated_from_schema_version: None,
            rubric_version: None,
            gate_ran: true,
            lane_failures: vec![],
            degraded_reason: None,
            usage_calls_total: 0,
            usage_prompt_n: 0,
            usage_completion_n: 0,
            usage_total_n: 0,
            usd_ceiling_micro: 0,
            usd_pooled_micro: 0,
            usd_upstream_micro: 0,
            usd_computed_micro: 0,
            usd_estimated_micro: 0,
            usd_unavailable_n: 0,
            billed_equiv_tokens: None,
            billed_equiv_incomplete_n: 0,
            counted_face_tokens: None,
            weighted_charged_tokens: None,
            cached_read_tokens: 0,
            cached_read_incomplete_n: 0,
            leg_weight_stage: String::new(),
            finder_usage: None,
            verifier_usage: None,
            synth_usage: None,
            finder_usd_micro: None,
            verifier_usd_micro: None,
            synth_usd_micro: None,
            finder_tool_calls: None,
            verifier_tool_calls: None,
            synth_tool_calls: None,
            gate_mode: None,
            coverage: None,
        },
    };
    ReviewHistoryRow {
        review_run_id: "run-v3".to_string(),
        repository: repository(),
        pull_request: PR,
        head_sha: SHA.to_string(),
        review_generation: 1,
        completed_at: Utc.with_ymd_and_hms(2026, 9, 7, 12, 0, 0).unwrap(),
        result_json: serde_json::to_string(&v3).expect("v3 serializes"),
    }
}

#[tokio::test]
async fn oci_binary_run_publishes_suffixed_engine_provenance() {
    let gh = MockGitHub::start().await;
    mount_publish_open(&gh, 890).await;
    let (client, cfg) = mock_client(&gh);
    let cfg = provenance_cfg(cfg, caduceus::config::ReviewEngine::Oci);
    let (store, _dir) = seeded_store("fin-prov-oci", 1, PublicationState::Pending);
    store
        .append_history(v3_history_row("caduceus-engine-3"))
        .expect("seed v3 history");

    let outcome = finalize_review(
        &client,
        &cfg,
        &store,
        &due(1),
        now(),
        &caduceus::review::check_lane::LaneContext::disabled_for_tests(),
    )
    .await
    .expect("finalize succeeds");
    assert_eq!(outcome, FinalizeOutcome::Published);

    let body = posted_comment_body(&gh).await;
    assert!(
        body.contains("`caduceus-engine-3-oci`"),
        "OCI execution stamps the -oci provenance suffix:\n{body}"
    );

    // Render-only: the durable history row still carries the bare
    // engine version — no stored-string rewrite.
    let rows = store
        .history_for_head_sha(&repository(), PR, SHA)
        .expect("history reads");
    let stored = &rows.last().expect("seeded row").result_json;
    assert!(
        stored.contains("\"engine_version\":\"caduceus-engine-3\""),
        "stored row keeps the bare engine version:\n{stored}"
    );
    assert!(
        !stored.contains("caduceus-engine-3-oci"),
        "suffix never reaches storage:\n{stored}"
    );
}

#[tokio::test]
async fn in_process_run_keeps_bare_engine_provenance() {
    let gh = MockGitHub::start().await;
    mount_publish_open(&gh, 891).await;
    let (client, cfg) = mock_client(&gh);
    // Binary stanza present, but the in-process engine arm wins at
    // dispatch — the publication derivation mirrors that order.
    let cfg = provenance_cfg(cfg, caduceus::config::ReviewEngine::InProcess);
    let (store, _dir) = seeded_store("fin-prov-inproc", 1, PublicationState::Pending);
    store
        .append_history(v3_history_row("caduceus-engine-3"))
        .expect("seed v3 history");

    let outcome = finalize_review(
        &client,
        &cfg,
        &store,
        &due(1),
        now(),
        &caduceus::review::check_lane::LaneContext::disabled_for_tests(),
    )
    .await
    .expect("finalize succeeds");
    assert_eq!(outcome, FinalizeOutcome::Published);

    let body = posted_comment_body(&gh).await;
    assert!(
        body.contains("`caduceus-engine-3`"),
        "in-process execution keeps the bare engine identifier:\n{body}"
    );
    assert!(
        !body.contains("caduceus-engine-3-oci"),
        "no -oci suffix for in-process runs:\n{body}"
    );
}

fn finding_history_row() -> ReviewHistoryRow {
    let mut row = v3_history_row("caduceus-engine-3");
    let mut v3: caduceus::review::ReviewResult =
        serde_json::from_str(&row.result_json).expect("v3 row parses");
    v3.review = Some(caduceus::review::Review {
        verdict: Verdict::Fail,
        summary: "Short executive takeaway.".to_string(),
        findings: vec![caduceus::review::Finding {
            id: "f_0123456789abcdef0123456789abcdef".to_string(),
            severity: caduceus::review::Severity::Blocking,
            category: caduceus::review::Category::Correctness,
            confidence: 92,
            title: "Unchecked slice".to_string(),
            body: "May panic on short input.".to_string(),
            path: Some("src/auth.rs".to_string()),
            line: Some(42),
            line_end: Some(46),
            symbol: None,
            evidence: vec![caduceus::review::Evidence {
                path: "src/auth.rs".to_string(),
                line_start: 42,
                line_end: 46,
                snippet: "let token = &header[7..];".to_string(),
            }],
            repro: None,
            remediation: Some("Use strip_prefix.".to_string()),
            source_finder: "core".to_string(),
            verifier: None,
            legacy: false,
            finder_confidence: Some(92),
            proposed_severity: None,
            gate: None,
        }],
    });
    row.result_json = serde_json::to_string(&v3).expect("v3 row serializes");
    row
}

#[tokio::test]
async fn finalize_same_repo_pr_emits_bare_permalink_with_single_pr_get() {
    let gh = MockGitHub::start().await;
    let pr_path = format!("/repos/{OWNER}/{REPO}/pulls/{PR}");
    gh.mount(
        "GET",
        &pr_path,
        serde_json::json!({
            "state": "open",
            "merged": false,
            "head": {"sha": SHA, "repo": {"full_name": format!("{}/{}", OWNER.to_uppercase(), REPO.to_uppercase())}},
            "base": {"sha": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "repo": {"full_name": format!("{OWNER}/{REPO}")}}
        }),
    )
    .await;
    gh.mount_paged(
        &format!("/repos/{OWNER}/{REPO}/issues/{PR}/comments"),
        vec![serde_json::json!([])],
    )
    .await;
    gh.mount_status(
        "POST",
        &format!("/repos/{OWNER}/{REPO}/issues/{PR}/comments"),
        201,
        serde_json::json!({ "id": 901, "body": "ok" }),
    )
    .await;

    let (client, cfg) = mock_client(&gh);
    let (store, _dir) = seeded_store("fin-same-repo", 1, PublicationState::Pending);
    store
        .append_history(finding_history_row())
        .expect("seed finding row");

    let outcome = finalize_review(
        &client,
        &cfg,
        &store,
        &due(1),
        now(),
        &caduceus::review::check_lane::LaneContext::disabled_for_tests(),
    )
    .await
    .expect("finalize succeeds");
    assert_eq!(outcome, FinalizeOutcome::Published);

    let body = posted_comment_body(&gh).await;
    let url = format!("https://github.com/{OWNER}/{REPO}/blob/{SHA}/src/auth.rs#L42-L46");
    assert!(
        body.contains(&format!("\n\n{url}\n\n</details>")),
        "same-repo PR renders bare permalink card:\n{body}"
    );
    assert!(!body.contains("```rust"), "no fenced fallback:\n{body}");
    let pr_gets = gh
        .received_requests()
        .iter()
        .filter(|r| r.method.as_str() == "GET" && r.url.path() == pr_path)
        .count();
    assert_eq!(pr_gets, 1, "lifecycle and fork posture come from one GET");
}

#[tokio::test]
async fn finalize_fork_pr_falls_back_to_fenced_code_with_single_pr_get() {
    let gh = MockGitHub::start().await;
    let pr_path = format!("/repos/{OWNER}/{REPO}/pulls/{PR}");
    gh.mount(
        "GET",
        &pr_path,
        serde_json::json!({
            "state": "open",
            "merged": false,
            "head": {"sha": SHA, "repo": {"full_name": "external-user/fork"}},
            "base": {"sha": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "repo": {"full_name": format!("{OWNER}/{REPO}")}}
        }),
    )
    .await;
    gh.mount_paged(
        &format!("/repos/{OWNER}/{REPO}/issues/{PR}/comments"),
        vec![serde_json::json!([])],
    )
    .await;
    gh.mount_status(
        "POST",
        &format!("/repos/{OWNER}/{REPO}/issues/{PR}/comments"),
        201,
        serde_json::json!({ "id": 902, "body": "ok" }),
    )
    .await;

    let (client, cfg) = mock_client(&gh);
    let (store, _dir) = seeded_store("fin-fork-pr", 1, PublicationState::Pending);
    store
        .append_history(finding_history_row())
        .expect("seed finding row");

    let outcome = finalize_review(
        &client,
        &cfg,
        &store,
        &due(1),
        now(),
        &caduceus::review::check_lane::LaneContext::disabled_for_tests(),
    )
    .await
    .expect("finalize succeeds");
    assert_eq!(outcome, FinalizeOutcome::Published);

    let body = posted_comment_body(&gh).await;
    let url = format!("https://github.com/{OWNER}/{REPO}/blob/{SHA}/src/auth.rs#L42-L46");
    assert!(
        !body.contains(&url),
        "fork PR must not emit bare permalink URL:\n{body}"
    );
    assert!(
        body.contains("```rust\nlet token = &header[7..];\n```"),
        "fork PR renders language-tagged fenced fallback:\n{body}"
    );
    assert!(
        !body.contains("Snippet redacted for safety"),
        "fork fallback has no redaction caption:\n{body}"
    );
    let pr_gets = gh
        .received_requests()
        .iter()
        .filter(|r| r.method.as_str() == "GET" && r.url.path() == pr_path)
        .count();
    assert_eq!(pr_gets, 1, "lifecycle and fork posture come from one GET");
}

// ---------------------------------------------------------------------------
// Spend persistence parity pin (display-audit option A): flipping
// `review.show_spend` changes only the published rendering —
// the spend figures persisted in the capture file and the SQLite
// history blob must be identical either way. One fabricated
// spend-bearing native v3 run drives the real finalize
// publication path and the real capture assembly+persist seams
// under both setting values.
// ---------------------------------------------------------------------------

const SPEND_PIN_USD_CEILING_MICRO: u64 = 100_000;
const SPEND_PIN_USD_POOLED_MICRO: u64 = 12_500;
const SPEND_PIN_TOKEN_CEILING: u64 = 6_000_000;

fn spend_pin_finder_row() -> TokenUsage {
    TokenUsage {
        prompt_tokens: Some(500),
        completion_tokens: Some(60),
        total_tokens: Some(560),
        input_uncached: Some(370),
        cache_read: Some(120),
        cache_write: Some(10),
        output_visible: Some(45),
        reasoning: Some(15),
        reported_charged_micro_usd: Some(4_500),
        upstream_micro_usd: Some(4_000),
        is_byok: Some(false),
        legs_complete: true,
        ..Default::default()
    }
}

fn spend_pin_verifier_row() -> TokenUsage {
    TokenUsage {
        prompt_tokens: Some(300),
        completion_tokens: Some(30),
        total_tokens: Some(330),
        input_uncached: Some(210),
        cache_read: Some(80),
        cache_write: Some(10),
        output_visible: Some(22),
        reasoning: Some(8),
        reported_charged_micro_usd: Some(2_000),
        upstream_micro_usd: Some(1_800),
        is_byok: Some(true),
        legs_complete: true,
        ..Default::default()
    }
}

fn spend_pin_synth_row() -> TokenUsage {
    TokenUsage {
        prompt_tokens: Some(100),
        completion_tokens: Some(10),
        total_tokens: Some(110),
        input_uncached: Some(100),
        cache_read: Some(0),
        cache_write: Some(0),
        output_visible: Some(9),
        reasoning: Some(1),
        reported_charged_micro_usd: None,
        upstream_micro_usd: None,
        is_byok: None,
        legs_complete: false,
        ..Default::default()
    }
}

/// One spend-bearing native v3 run: pooled + per-stage token
/// legs, per-rung USD splits, and presentation folds all carry
/// distinct nonzero figures so a silently zeroed store fails.
fn spend_pin_meta() -> caduceus::review::RunMeta {
    caduceus::review::RunMeta {
        engine_version: "caduceus-engine-3".to_string(),
        finder_model: Some("finder-model".to_string()),
        verifier_model: Some("verifier-model".to_string()),
        synth_model: Some("synth-model".to_string()),
        usage: Some(TokenUsage {
            prompt_tokens: Some(900),
            completion_tokens: Some(100),
            total_tokens: Some(1_000),
            input_uncached: Some(680),
            cache_read: Some(200),
            cache_write: Some(20),
            output_visible: Some(76),
            reasoning: Some(24),
            reported_charged_micro_usd: Some(6_500),
            upstream_micro_usd: Some(5_800),
            is_byok: Some(false),
            legs_complete: true,
            ..Default::default()
        }),
        tool_calls: 9,
        started_at: Some(Utc.with_ymd_and_hms(2026, 9, 7, 12, 0, 0).unwrap()),
        finished_at: Some(Utc.with_ymd_and_hms(2026, 9, 7, 12, 0, 30).unwrap()),
        migrated_from_schema_version: None,
        rubric_version: None,
        gate_ran: true,
        lane_failures: vec![],
        degraded_reason: None,
        usage_calls_total: 3,
        usage_prompt_n: 3,
        usage_completion_n: 3,
        usage_total_n: 3,
        usd_ceiling_micro: SPEND_PIN_USD_CEILING_MICRO,
        usd_pooled_micro: SPEND_PIN_USD_POOLED_MICRO,
        usd_upstream_micro: 5_000,
        usd_computed_micro: 4_500,
        usd_estimated_micro: 3_000,
        usd_unavailable_n: 0,
        billed_equiv_tokens: Some(950),
        billed_equiv_incomplete_n: 1,
        counted_face_tokens: Some(1_000),
        weighted_charged_tokens: Some(1_000),
        cached_read_tokens: 200,
        cached_read_incomplete_n: 1,
        leg_weight_stage: "reporting".to_string(),
        finder_usage: Some(spend_pin_finder_row()),
        verifier_usage: Some(spend_pin_verifier_row()),
        synth_usage: Some(spend_pin_synth_row()),
        finder_usd_micro: Some(7_000),
        verifier_usd_micro: Some(3_500),
        synth_usd_micro: Some(2_000),
        finder_tool_calls: Some(9),
        verifier_tool_calls: Some(0),
        synth_tool_calls: Some(0),
        gate_mode: None,
        coverage: None,
    }
}

fn spend_pin_result() -> caduceus::review::ReviewResult {
    caduceus::review::ReviewResult {
        schema_version: caduceus::review::REVIEW_SCHEMA_VERSION,
        status: ExecutionStatus::Success,
        review: Some(caduceus::review::Review {
            verdict: Verdict::Pass,
            summary: "spend pin".to_string(),
            findings: vec![],
        }),
        meta: spend_pin_meta(),
    }
}

/// `cfg` with the `review` block present and only
/// `show_spend` varied (the `provenance_cfg` literal shape).
fn spend_pin_cfg(mut cfg: Config, show_spend: bool) -> Config {
    cfg.review = Some(caduceus::config::ReviewConfig {
        show_spend,
        token_ceiling: SPEND_PIN_TOKEN_CEILING,
        ..review_support::in_process_without_ci()
    });
    cfg
}

/// Capture assembly inputs mirroring the engine call site: the
/// same spend-bearing meta stamp, finder usage rows, synth row,
/// and pooled/ceiling USD echoes.
fn spend_pin_assembly<'a>(
    meta: &'a caduceus::review::RunMeta,
    finder: &'a FinderOutcome,
    truncated: &'a TruncatedClusters,
) -> CaptureAssembly<'a> {
    CaptureAssembly {
        run_id: "spendpin-run-1".to_string(),
        meta_stamp: meta,
        degraded: false,
        degraded_reason: None,
        finder_outcome: finder,
        clusters: &[],
        verified: &[],
        decisions: &[],
        truncated,
        suspect_decode_failures: 0,
        secret: None,
        lane_usage: &[],
        lane_failures: &[],
        lane_skips: &[],
        lane_loop_stats: &[],
        review_token_ceiling: SPEND_PIN_TOKEN_CEILING,
        bucket_token_wall: 0,
        synth_outcome: Some("ok".to_string()),
        synth_attempts: 1,
        ceiling_pre_gate: false,
        review_usd_ceiling_micro: SPEND_PIN_USD_CEILING_MICRO,
        pooled_judged_micro_usd: SPEND_PIN_USD_POOLED_MICRO,
        usd_unavailable_n: 0,
        prep_facts: CapturePrepFacts::default(),
        leg_weight_stage: "reporting".to_string(),
        leg_weight_stamp: caduceus::review::engine::capture::LegWeightStamp::default(),
        synth_usage_responses: vec![Some(spend_pin_synth_row())],
        budget_preset: String::new(),
        pull_request: PR,
        head_sha: SHA.to_string(),
        merge_base_sha: String::new(),
        prep_timings: None,
        verifier_ms: None,
        synth_ms: None,
        route_class: String::new(),
        repository: String::new(),
        config_posture_sha256: String::new(),
        gate_signal: None,
        coverage: None,
    }
}

/// Every spend-bearing field of the history blob's meta.
fn spend_pin_history_subset(result_json: &str) -> serde_json::Value {
    let value: serde_json::Value = serde_json::from_str(result_json).expect("history blob parses");
    let meta = &value["meta"];
    serde_json::json!({
        "usd_ceiling_micro": meta["usd_ceiling_micro"],
        "usd_pooled_micro": meta["usd_pooled_micro"],
        "usd_upstream_micro": meta["usd_upstream_micro"],
        "usd_computed_micro": meta["usd_computed_micro"],
        "usd_estimated_micro": meta["usd_estimated_micro"],
        "finder_usd_micro": meta["finder_usd_micro"],
        "verifier_usd_micro": meta["verifier_usd_micro"],
        "synth_usd_micro": meta["synth_usd_micro"],
        "finder_tool_calls": meta["finder_tool_calls"],
        "verifier_tool_calls": meta["verifier_tool_calls"],
        "synth_tool_calls": meta["synth_tool_calls"],
        "usage": meta["usage"],
        "finder_usage": meta["finder_usage"],
        "verifier_usage": meta["verifier_usage"],
        "synth_usage": meta["synth_usage"],
        "usage_calls_total": meta["usage_calls_total"],
        "usage_prompt_n": meta["usage_prompt_n"],
        "usage_completion_n": meta["usage_completion_n"],
        "usage_total_n": meta["usage_total_n"],
        "counted_face_tokens": meta["counted_face_tokens"],
        "weighted_charged_tokens": meta["weighted_charged_tokens"],
        "cached_read_tokens": meta["cached_read_tokens"],
        "cached_read_incomplete_n": meta["cached_read_incomplete_n"],
        "billed_equiv_tokens": meta["billed_equiv_tokens"],
        "billed_equiv_incomplete_n": meta["billed_equiv_incomplete_n"],
    })
}

/// Every spend-bearing field of the capture file.
fn spend_pin_capture_subset(text: &str) -> serde_json::Value {
    let value: serde_json::Value = serde_json::from_str(text).expect("capture file parses");
    serde_json::json!({
        "pooled_judged_micro_usd": value["pooled_judged_micro_usd"],
        "review_usd_ceiling_micro": value["review_usd_ceiling_micro"],
        "review_token_ceiling": value["review_token_ceiling"],
        "bucket_token_wall": value["bucket_token_wall"],
        "pooled_finder_tokens": value["pooled_finder_tokens"],
        "finder_usage_responses": value["finder_usage_responses"],
        "verifier_usage_responses": value["verifier_usage_responses"],
        "synth_usage_responses": value["synth_usage_responses"],
        "finder_lane_usage_responses": value["finder_lane_usage_responses"],
    })
}

#[tokio::test]
async fn show_spend_flip_does_not_change_persisted_spend() {
    let mut history_subsets = Vec::new();
    let mut capture_subsets = Vec::new();
    let mut bodies = Vec::new();
    for show_spend in [false, true] {
        let gh = MockGitHub::start().await;
        mount_publish_open(&gh, 991).await;
        let (client, cfg) = mock_client(&gh);
        let cfg = spend_pin_cfg(cfg, show_spend);
        assert_eq!(
            caduceus::infra::config::show_spend(&cfg),
            show_spend,
            "flip resolves through the production getter"
        );
        let (store, _dir) = seeded_store(
            if show_spend {
                "fin-spendpin-on"
            } else {
                "fin-spendpin-off"
            },
            1,
            PublicationState::Pending,
        );
        let result = spend_pin_result();
        let seeded_blob = serde_json::to_string(&result).expect("seed blob serializes");
        store
            .append_history(ReviewHistoryRow {
                review_run_id: "run-spendpin".to_string(),
                repository: repository(),
                pull_request: PR,
                head_sha: SHA.to_string(),
                review_generation: 1,
                completed_at: Utc.with_ymd_and_hms(2026, 9, 7, 12, 0, 0).unwrap(),
                result_json: seeded_blob.clone(),
            })
            .expect("seed spend-pin history");

        let outcome = finalize_review(
            &client,
            &cfg,
            &store,
            &due(1),
            now(),
            &caduceus::review::check_lane::LaneContext::disabled_for_tests(),
        )
        .await
        .expect("finalize succeeds");
        assert_eq!(outcome, FinalizeOutcome::Published);

        // The stored blob survives finalize byte-identical...
        let rows = store
            .history_for_pull_request(&repository(), PR)
            .expect("history reads back");
        let row = rows
            .iter()
            .find(|r| r.review_run_id == "run-spendpin")
            .expect("seeded spend-pin row present");
        assert_eq!(
            row.result_json, seeded_blob,
            "finalize never rewrites the stored blob (show_spend={show_spend})"
        );
        history_subsets.push(spend_pin_history_subset(&row.result_json));
        bodies.push(posted_comment_body(&gh).await);

        // ...and the capture persisted from the same meta stamp
        // matches the per-review seam (`in_process` regime stamp).
        let cap_root = tempdir("spendpin-capture");
        let state = cap_root.join("state");
        std::fs::create_dir_all(&state).expect("state dir");
        let finder = FinderOutcome {
            captures: vec![],
            drops: vec![],
            usage_responses: vec![Some(spend_pin_finder_row())],
            model_used: "finder-model".to_string(),
            tool_calls: 4,
            degraded: None,
            suspect_decode_failures: 0,
            loop_stats: None,
        };
        let truncated = TruncatedClusters {
            count: 0,
            reason: "dedupe_cap_100",
        };
        let mut record = assemble_capture(spend_pin_assembly(&result.meta, &finder, &truncated));
        record.execution_regime = Some("in_process".to_string());
        let path = match persist_capture(&state, &record, "claim-spendpin") {
            CapturePersist::Written(path) => path,
            CapturePersist::Skipped(reason) => panic!("capture persist skipped: {reason}"),
        };
        let text = std::fs::read_to_string(&path).expect("capture file readable");
        capture_subsets.push(spend_pin_capture_subset(&text));
    }

    // Persistence parity: identical spend fields in both stores
    // under both setting values...
    assert_eq!(
        history_subsets[0], history_subsets[1],
        "history spend parity"
    );
    assert_eq!(
        capture_subsets[0], capture_subsets[1],
        "capture spend parity"
    );
    // ...with the fabricated figures intact (no vacuous pin),
    // while the published body alone flips its spend footer.
    assert_eq!(
        history_subsets[0]["usd_pooled_micro"],
        serde_json::json!(12_500)
    );
    assert_eq!(
        history_subsets[0]["finder_usd_micro"],
        serde_json::json!(7_000)
    );
    assert_eq!(
        history_subsets[0]["usage"]["total_tokens"],
        serde_json::json!(1_000)
    );
    assert_eq!(
        history_subsets[0]["finder_usage"]["cache_read"],
        serde_json::json!(120)
    );
    assert_eq!(
        capture_subsets[0]["pooled_judged_micro_usd"],
        serde_json::json!(12_500)
    );
    assert_eq!(
        capture_subsets[0]["review_usd_ceiling_micro"],
        serde_json::json!(100_000)
    );
    assert_eq!(
        capture_subsets[0]["finder_usage_responses"][0]["total_tokens"],
        serde_json::json!(560)
    );
    assert_eq!(
        capture_subsets[0]["synth_usage_responses"][0]["prompt_tokens"],
        serde_json::json!(100)
    );
    assert!(
        !bodies[0].contains("Spend & tokens"),
        "spend-off body carries no spend footer:\n{}",
        bodies[0]
    );
    assert!(
        bodies[1].contains("Spend & tokens"),
        "spend-on body carries the spend footer:\n{}",
        bodies[1]
    );
    assert!(
        bodies[1].contains("Cost $"),
        "spend-on body carries the cost line:\n{}",
        bodies[1]
    );
}

#[tokio::test]
async fn same_generation_racing_publication_claims_serialize_via_cas() {
    for use_sqlite in [false, true] {
        let gh = MockGitHub::start().await;
        mount_publish_open(&gh, 882).await;
        let (client, cfg) = mock_client(&gh);
        let dir = tempdir(if use_sqlite {
            "fin-cas-race-sqlite"
        } else {
            "fin-cas-race-json"
        });
        let store = if use_sqlite {
            ReviewStore::open_sqlite(&dir).expect("sqlite store opens")
        } else {
            ReviewStore::open(&dir).expect("json store opens")
        };

        let mut initial = ReviewState::new(repository(), PR, 1);
        initial.publication_state = PublicationState::Pending;
        store.save_review_state(&initial).expect("seed state");
        store
            .append_history(history_row("run-cas-race", 1, Some(sample_review())))
            .expect("seed history");

        // Two callers snapshot the same generation in Pending (attempt 0).
        let snap_a = load_state(&store);
        let snap_b = load_state(&store);
        assert!(
            claim_for_publication(&store, &snap_a).expect("first claim I/O"),
            "first racing claim on generation 1 must win the CAS"
        );
        assert!(
            !claim_for_publication(&store, &snap_b).expect("second claim I/O"),
            "second racing claim from stale Pending snapshot must lose the CAS"
        );

        let after_race = load_state(&store);
        assert_eq!(after_race.publication_state, PublicationState::Publishing);
        assert_eq!(after_race.publication_attempt_count, 1);

        // Stale attempt count on a Publishing snapshot also loses the CAS.
        let mut stale_attempt = after_race.clone();
        stale_attempt.publication_attempt_count = 0;
        assert!(
            !claim_for_publication(&store, &stale_attempt).expect("stale attempt CAS"),
            "mismatched attempt count must lose the CAS"
        );

        // Drive the row to Published; afterwards even a Published expected
        // snapshot cannot re-claim, and a second finalize_review skips cleanly
        // with zero duplicate POST.
        let outcome = finalize_review(
            &client,
            &cfg,
            &store,
            &due(1),
            now(),
            &caduceus::review::check_lane::LaneContext::disabled_for_tests(),
        )
        .await
        .expect("finalize succeeds");
        assert_eq!(outcome, FinalizeOutcome::Published);
        gh.assert_non_get_requests(&[CREATE_COMMENT]).await;

        let published = load_state(&store);
        assert_eq!(published.publication_state, PublicationState::Published);
        assert!(
            !claim_for_publication(&store, &published).expect("published CAS"),
            "Published row must never be re-claimed"
        );
        let before = gh.recorded_requests().await.len();
        let second = finalize_review(
            &client,
            &cfg,
            &store,
            &due(1),
            now(),
            &caduceus::review::check_lane::LaneContext::disabled_for_tests(),
        )
        .await
        .expect("second finalize skips");
        assert_eq!(second, FinalizeOutcome::AlreadyFinal);
        gh.assert_no_requests_since(before).await;
    }
}

#[tokio::test]
async fn publish_lock_skips_poll_without_flipping_live_publishing_row() {
    for use_sqlite in [false, true] {
        let gh = MockGitHub::start().await;
        mount_publish_open(&gh, 881).await;
        let (client, cfg) = mock_client(&gh);
        let dir = tempdir(if use_sqlite {
            "fin-publock-sqlite"
        } else {
            "fin-publock-json"
        });
        let store = if use_sqlite {
            ReviewStore::open_sqlite(&dir).expect("sqlite store opens")
        } else {
            ReviewStore::open(&dir).expect("json store opens")
        };

        let mut initial = ReviewState::new(repository(), PR, 1);
        initial.publication_state = PublicationState::Pending;
        store.save_review_state(&initial).expect("seed state");
        store
            .append_history(history_row("run-publock", 1, Some(sample_review())))
            .expect("seed history");
        assert!(
            claim_for_publication(&store, &initial).expect("live claim"),
            "simulate peer holding a live Publishing row"
        );

        let peer_lock = caduceus::state::PublishLock::try_acquire(&dir)
            .expect("publish lock I/O")
            .expect("peer acquires publish.lock");
        assert!(
            dir.join(caduceus::state::daemon_lock::PUBLISH_LOCK_FILENAME)
                .is_file(),
            "publish.lock file created under state_dir"
        );

        let contended =
            caduceus::daemon::tick::review_finalize_step::poll_publication_step_for_tests(
                &client, &cfg, &store,
            )
            .await
            .expect("contended poll skips cleanly");
        assert_eq!(
            contended,
            caduceus::daemon::tick::review_finalize_step::PublicationStats::default(),
            "contended poll must skip without reconciling or finalizing"
        );
        gh.assert_no_requests_since(0).await;

        let still_live = load_state(&store);
        assert_eq!(
            still_live.publication_state,
            PublicationState::Publishing,
            "live Publishing row must not be flipped while peer holds publish.lock"
        );
        assert_eq!(still_live.publication_attempt_count, 1);
        assert_eq!(still_live.next_publish_at, None);
        assert_eq!(still_live.last_publish_error, None);

        // Once the peer releases publish.lock (normal exit or OS reap on crash),
        // the next poll reconciles the stranded Publishing row and publishes it.
        drop(peer_lock);
        let recovered =
            caduceus::daemon::tick::review_finalize_step::poll_publication_step_for_tests(
                &client, &cfg, &store,
            )
            .await
            .expect("uncontended poll recovers strand");
        assert_eq!(recovered.reconciled_interrupted, 1);
        assert_eq!(recovered.published, 1);
        assert_eq!(recovered.errors, 0);
        gh.assert_non_get_requests(&[CREATE_COMMENT]).await;

        let final_state = load_state(&store);
        assert_eq!(final_state.publication_state, PublicationState::Published);
        assert_eq!(final_state.sticky_comment_id, Some(881));
        assert_eq!(final_state.publication_attempt_count, 2);
    }
}
