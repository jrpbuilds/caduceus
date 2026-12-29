//! Restart behaviour of interrupted verdict publication.
//!
//! Invariant: a publication attempt interrupted before its terminal
//! save leaves `Publishing` persisted with the attempt consumed and
//! no retry instant. After the store is re-opened, the due scan must
//! surface that row again and a poll must drive it to a terminal
//! outcome — silently dropping the row loses a completed verdict.

use std::sync::Arc;

use caduceus::config::Config;
use caduceus::github::{Client, HttpCache};
use caduceus::infra::logging::build_test_subscriber;
use caduceus::review::check_lane::LaneContext;
use caduceus::review::finalize::{
    EVENT_PUBLISHED, EVENT_PUBLISH_INTERRUPTED, EVENT_PUBLISH_STALE_PENDING, EVENT_PUBLISH_STARTED,
};
use caduceus::review::{
    claim_for_publication, finalize_review, reconcile_interrupted_publications, ExecutionStatus,
    FinalizeOutcome, FindingV1, PublicationState, RepositoryId, Review, ReviewResult,
    ReviewResultV1, ReviewState, ReviewV1, RunMeta, Severity, Verdict, PUBLISH_ERROR_INTERRUPTED,
    REVIEW_SCHEMA_VERSION, REVIEW_SCHEMA_VERSION_V1,
};
use caduceus::state::review::{ReviewHistoryRow, ReviewPhase, ReviewStore};
use chrono::{DateTime, TimeZone, Utc};

#[path = "../fixtures/mod.rs"]
mod fixtures;
#[path = "lifecycle_harness.rs"]
mod harness;

use fixtures::{tempdir, GitDaemon, MockGitHub};

const TEST_TOKEN: &str = "ghp_testtoken_value_xyz";
const OWNER: &str = "octocat";
const REPO: &str = "hello-world";
const PR: u64 = 42;
const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn repository() -> RepositoryId {
    RepositoryId {
        owner: OWNER.to_string(),
        repo: REPO.to_string(),
    }
}

fn mock_client(gh: &MockGitHub) -> (Client, Config) {
    let state_dir = tempdir("pub-restart-client");
    let mut cfg = Config::test_defaults(&state_dir);
    cfg.api_base = gh.uri();
    cfg.github_token = Some(TEST_TOKEN.to_string());
    let cache = HttpCache::open(&state_dir).expect("cache opens");
    let client = Client::with_cache(&cfg, cache).expect("client builds");
    (client, cfg)
}

fn history_row() -> ReviewHistoryRow {
    let result_json = serde_json::to_string(&ReviewResultV1 {
        schema_version: REVIEW_SCHEMA_VERSION_V1,
        status: ExecutionStatus::Success,
        review: Some(ReviewV1 {
            verdict: Verdict::Pass,
            summary: "looks good".to_string(),
            findings: vec![],
        }),
    })
    .expect("result serializes");
    ReviewHistoryRow {
        review_run_id: "run-1".to_string(),
        repository: repository(),
        pull_request: PR,
        head_sha: SHA.to_string(),
        review_generation: 1,
        completed_at: Utc.with_ymd_and_hms(2026, 12, 21, 5, 3, 3).unwrap(),
        result_json,
    }
}

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 21, 5, 26, 0).unwrap()
}

fn load_state(store: &ReviewStore) -> ReviewState {
    store
        .review_state(&repository(), PR)
        .expect("state read")
        .expect("state row exists")
}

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

#[derive(Clone, Copy)]
enum ScanBackend {
    Json,
    Sqlite,
}

fn open_backend(backend: ScanBackend, dir: &std::path::Path) -> ReviewStore {
    match backend {
        ScanBackend::Json => ReviewStore::open(dir).expect("json store opens"),
        ScanBackend::Sqlite => ReviewStore::open_sqlite(dir).expect("sqlite store opens"),
    }
}

#[tokio::test]
async fn interrupted_claim_is_due_after_reopen_and_publishes() {
    for backend in [ScanBackend::Json, ScanBackend::Sqlite] {
        let gh = MockGitHub::start().await;
        mount_publish_open(&gh, 777).await;
        let (client, cfg) = mock_client(&gh);
        let dir = tempdir("pub-restart-strand");

        {
            let store = open_backend(backend, &dir);
            let state = ReviewState::new(repository(), PR, 1);
            store.save_review_state(&state).expect("seed state");
            store.append_history(history_row()).expect("seed history");
            let claimed = claim_for_publication(&store, &state).expect("claim succeeds");
            assert!(claimed, "claim persisted");
            let stranded = load_state(&store);
            assert_eq!(stranded.publication_state, PublicationState::Publishing);
            assert_eq!(stranded.publication_attempt_count, 1);
            assert_eq!(stranded.next_publish_at, None);
        }

        let store = open_backend(backend, &dir);
        let due = store.due_finalizations().expect("due scan after reopen");
        let entry = due
            .iter()
            .find(|d| d.pull_request == PR)
            .unwrap_or_else(|| panic!("interrupted row missing from due scan: {due:?}"));
        assert_eq!(entry.run_generation, 1);
        assert_eq!(entry.head_sha, SHA);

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
                entry,
                now(),
                &LaneContext::enabled_for_tests(),
            )
            .await
            .expect("finalize after reopen succeeds")
        };
        drop(guard);
        let body = std::fs::read_to_string(&capture).expect("read capture file");

        assert_eq!(outcome, FinalizeOutcome::Published);
        assert!(
            body.contains(EVENT_PUBLISH_STARTED),
            "started outcome missing: {body}"
        );
        assert!(
            body.contains(EVENT_PUBLISHED),
            "published outcome missing: {body}"
        );
        let state = load_state(&store);
        assert_eq!(state.publication_state, PublicationState::Published);
        assert_eq!(state.sticky_comment_id, Some(777));
        assert_eq!(
            state.publication_attempt_count, 2,
            "retry claim advances the attempt counter past the strand"
        );
        assert_eq!(gh.counts().post, 1, "exactly one sticky create");
    }
}

// ---------------------------------------------------------------------------
// Real-tick path: an interrupted attempt must publish on the next tick
// without re-running the review or losing the verdict.
// ---------------------------------------------------------------------------

fn pr_wire_row(base_sha: &str, head_sha: &str) -> serde_json::Value {
    serde_json::json!({
        "number": harness::PR,
        "title": "interrupted publication PR",
        "body": "Same head SHA on both ticks.",
        "state": "open",
        "draft": false,
        "merged": false,
        "merged_at": null,
        "user": { "login": "octocat" },
        "base": { "ref": "main", "sha": base_sha, "repo": { "full_name": "owner/r" } },
        "head": { "ref": "feature-x", "sha": head_sha, "repo": { "full_name": "owner/r" } }
    })
}

fn run_git(bare: &std::path::Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .current_dir(bare)
        .args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .output()
        .expect("git spawn");
    assert!(
        output.status.success(),
        "git {args:?} in {} failed: {}",
        bare.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn setup_git_daemon(label: &str) -> (GitDaemon, String, String) {
    let daemon = GitDaemon::start(label, "owner", "r.git");
    let bare = daemon.path().to_path_buf();
    let base_sha = run_git(&bare, &["rev-parse", "refs/heads/main"]);
    let tree = run_git(&bare, &["hash-object", "-w", "-t", "tree", "/dev/null"]);
    let head_sha = run_git(
        &bare,
        &["commit-tree", &tree, "-p", &base_sha, "-m", "feature"],
    );
    run_git(&bare, &["update-ref", "refs/heads/feature", &head_sha]);
    (daemon, base_sha, head_sha)
}

async fn mount_github(h: &harness::LifecycleHarness, base_sha: &str, head_sha: &str) {
    h.gh.mount("GET", "/repos/owner/r/issues", serde_json::json!([]))
        .await;
    h.gh.mount(
        "GET",
        "/repos/owner/r/pulls",
        serde_json::json!([pr_wire_row(base_sha, head_sha)]),
    )
    .await;
    h.gh.mount(
        "GET",
        &format!("/repos/owner/r/pulls/{}", harness::PR),
        pr_wire_row(base_sha, head_sha),
    )
    .await;
    h.gh.mount_paged(
        &format!("/repos/owner/r/issues/{}/comments", harness::PR),
        vec![serde_json::json!([])],
    )
    .await;
    h.gh.mount_status(
        "POST",
        &format!("/repos/owner/r/issues/{}/comments", harness::PR),
        201,
        serde_json::json!({ "id": harness::STICKY_COMMENT_ID, "body": "" }),
    )
    .await;
}

async fn run_tick(
    h: &harness::LifecycleHarness,
) -> caduceus::error::CaduceusResult<caduceus::meta::TickOutcome> {
    let mut cfg = h.cfg.clone();
    cfg.sandbox = None;
    cfg.poll_interval_seconds = 0;
    let services = h.services.clone();
    let pool = Arc::clone(&services.pool);
    caduceus::tick::tick(
        cfg,
        services,
        pool,
        tokio_util::sync::CancellationToken::new(),
    )
    .await
}

fn tick_state(h: &harness::LifecycleHarness) -> ReviewState {
    h.store
        .review_state(&h.repository(), harness::PR)
        .expect("state read")
        .expect("state row exists")
}

#[tokio::test]
#[serial_test::serial]
async fn interrupted_claim_publishes_on_next_real_tick() {
    for backend in [harness::Backend::Json, harness::Backend::Sqlite] {
        let h = harness::LifecycleHarness::start("pub-restart-tick", backend).await;
        let gitconfig = h._root.join("gitconfig");
        std::fs::write(&gitconfig, "[user]\n\tname = t\n\temail = t@example.com\n")
            .expect("write gitconfig (user)");
        std::env::set_var("GIT_CONFIG_GLOBAL", &gitconfig);
        let (daemon, base_sha, head_sha) = setup_git_daemon("pubrestarttick");
        std::fs::write(
            &gitconfig,
            format!(
                "[user]\n\tname = t\n\temail = t@example.com\n[url \"{}\"]\n\tinsteadOf = https://127.0.0.1/owner/r.git\n",
                daemon.uri()
            ),
        )
        .expect("write gitconfig (url rewrite)");
        mount_github(&h, &base_sha, &head_sha).await;

        run_tick(&h).await.expect("tick 1 succeeds");
        let s1 = tick_state(&h);
        assert_eq!(
            s1.publication_state,
            PublicationState::Pending,
            "tick 1 completes the review; publication is due next tick"
        );
        assert_eq!(
            s1.last_reviewed_head_sha.as_deref(),
            Some(head_sha.as_str())
        );

        // Interrupted attempt: the claim persists, then the process
        // dies before any terminal save.
        let claimed = claim_for_publication(&h.store, &s1).expect("claim succeeds");
        assert!(claimed);
        let stranded = tick_state(&h);
        assert_eq!(stranded.publication_state, PublicationState::Publishing);
        assert_eq!(stranded.publication_attempt_count, 1);
        assert_eq!(stranded.next_publish_at, None);

        let capture = h._root.join("tick2.log");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&capture)
            .expect("open capture file");
        let (writer, appender_guard) = tracing_appender::non_blocking(file);
        let subscriber = build_test_subscriber(writer);
        {
            let _guard = tracing::subscriber::set_default(subscriber);
            run_tick(&h).await.expect("tick 2 succeeds");
        }
        drop(appender_guard);
        let body = std::fs::read_to_string(&capture).expect("read tick2 log");

        assert!(
            body.contains(EVENT_PUBLISH_INTERRUPTED),
            "tick 2 must reconcile the interrupted attempt first:\n{body}"
        );
        assert!(
            body.contains(EVENT_PUBLISH_STARTED),
            "tick 2 must attempt the interrupted publication:\n{body}"
        );
        assert!(
            body.contains(EVENT_PUBLISHED),
            "tick 2 must publish the interrupted verdict:\n{body}"
        );
        assert_eq!(h.gh.counts().post, 1, "exactly one sticky comment created");
        let s2 = tick_state(&h);
        assert_eq!(s2.publication_state, PublicationState::Published);
        assert_eq!(s2.sticky_comment_id, Some(harness::STICKY_COMMENT_ID));

        let history_len = h
            .store
            .history_for_pull_request(&h.repository(), harness::PR)
            .expect("history read")
            .len();
        assert_eq!(history_len, 1, "the review must not re-run");
        let entry = h
            .store
            .review_queue_snapshot()
            .expect("queue snapshot")
            .entries
            .values()
            .find(|e| e.target.head_sha == head_sha)
            .expect("queue entry for head sha")
            .clone();
        assert_eq!(entry.phase, ReviewPhase::Done);
        assert_eq!(
            entry.review_generation, 1,
            "no re-admission generation bump"
        );

        drop(daemon);
    }
}

// ---------------------------------------------------------------------------
// Reconciliation pass: interrupted strands and the stale signal
// ---------------------------------------------------------------------------

fn history_row_for(pr: u64, verdict: Verdict, completed_at: DateTime<Utc>) -> ReviewHistoryRow {
    let findings = match verdict {
        Verdict::Fail => vec![FindingV1 {
            severity: Severity::Blocking,
            title: "blocking".to_string(),
            body: "blocking finding".to_string(),
            path: None,
            line: None,
            remediation: None,
        }],
        _ => vec![],
    };
    let result_json = serde_json::to_string(&ReviewResultV1 {
        schema_version: REVIEW_SCHEMA_VERSION_V1,
        status: ExecutionStatus::Success,
        review: Some(ReviewV1 {
            verdict,
            summary: "looks good".to_string(),
            findings,
        }),
    })
    .expect("result serializes");
    ReviewHistoryRow {
        review_run_id: format!("run-{pr}").to_string(),
        repository: repository(),
        pull_request: pr,
        head_sha: SHA.to_string(),
        review_generation: 1,
        completed_at,
        result_json,
    }
}

fn seeded_pending(
    store: &ReviewStore,
    pr: u64,
    publication: PublicationState,
    attempt_count: u32,
    last_verdict: Option<Verdict>,
) {
    let mut state = ReviewState::new(repository(), pr, 1);
    state.publication_state = publication;
    state.publication_attempt_count = attempt_count;
    state.last_verdict = last_verdict;
    state.last_reviewed_head_sha = Some(SHA.to_string());
    store.save_review_state(&state).expect("seed state");
}

fn state_for(store: &ReviewStore, pr: u64) -> ReviewState {
    store
        .review_state(&repository(), pr)
        .expect("state read")
        .expect("state row exists")
}

#[tokio::test]
async fn interrupted_attempt_reconciles_then_publishes() {
    for backend in [ScanBackend::Json, ScanBackend::Sqlite] {
        let gh = MockGitHub::start().await;
        mount_publish_open(&gh, 778).await;
        let (client, cfg) = mock_client(&gh);
        let dir = tempdir("pub-restart-reconcile");

        {
            let store = open_backend(backend, &dir);
            seeded_pending(
                &store,
                PR,
                PublicationState::Pending,
                0,
                Some(Verdict::Pass),
            );
            store.append_history(history_row()).expect("seed history");
            let state = state_for(&store, PR);
            assert!(claim_for_publication(&store, &state).expect("claim succeeds"));
        }

        let store = open_backend(backend, &dir);
        let capture = dir.join("events.log");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&capture)
            .expect("open capture file");
        let (writer, guard) = tracing_appender::non_blocking(file);
        let subscriber = build_test_subscriber(writer);
        let (stats, outcome) = {
            let _guard = tracing::subscriber::set_default(subscriber);
            let stats =
                reconcile_interrupted_publications(&store, now()).expect("reconcile succeeds");
            let stranded = state_for(&store, PR);
            assert_eq!(
                stranded.publication_state,
                PublicationState::FailedRetryable,
                "interrupted strand becomes failed-retryable"
            );
            assert_eq!(stranded.next_publish_at, Some(now()));
            assert_eq!(
                stranded.last_publish_error.as_deref(),
                Some(PUBLISH_ERROR_INTERRUPTED)
            );
            assert_eq!(
                stranded.publication_attempt_count, 1,
                "the interrupted attempt kept its consumed count"
            );
            let due = store.due_finalizations().expect("due scan after reconcile");
            let entry = due
                .iter()
                .find(|d| d.pull_request == PR)
                .expect("reconciled row stays due");
            let outcome = finalize_review(
                &client,
                &cfg,
                &store,
                entry,
                now(),
                &LaneContext::enabled_for_tests(),
            )
            .await
            .expect("finalize after reconcile succeeds");
            (stats, outcome)
        };
        drop(guard);
        let body = std::fs::read_to_string(&capture).expect("read capture file");

        assert_eq!(stats.interrupted, 1);
        assert_eq!(stats.stale_pending_warned, 0, "23m pending is not stale");
        assert!(
            body.contains(EVENT_PUBLISH_INTERRUPTED),
            "interrupted outcome missing: {body}"
        );
        assert!(
            body.contains(EVENT_PUBLISH_STARTED),
            "retry start missing: {body}"
        );
        assert!(
            body.contains(EVENT_PUBLISHED),
            "published outcome missing: {body}"
        );
        assert_eq!(outcome, FinalizeOutcome::Published);
        let state = state_for(&store, PR);
        assert_eq!(state.publication_state, PublicationState::Published);
        assert_eq!(state.sticky_comment_id, Some(778));
        assert_eq!(state.publication_attempt_count, 2);
        assert_eq!(gh.counts().post, 1, "exactly one sticky create");
    }
}

#[tokio::test]
async fn stale_signal_keys_on_passed_verdict_and_age() {
    let dir = tempdir("pub-restart-stale");
    let store = ReviewStore::open(&dir).expect("store opens");
    let aged = Utc.with_ymd_and_hms(2026, 12, 21, 3, 0, 0).unwrap();
    let fresh = Utc.with_ymd_and_hms(2026, 12, 21, 5, 20, 0).unwrap();

    seeded_pending(
        &store,
        42,
        PublicationState::Pending,
        0,
        Some(Verdict::Pass),
    );
    store
        .append_history(history_row_for(42, Verdict::Pass, aged))
        .expect("seed aged pass");
    seeded_pending(
        &store,
        43,
        PublicationState::Pending,
        0,
        Some(Verdict::Fail),
    );
    store
        .append_history(history_row_for(43, Verdict::Fail, aged))
        .expect("seed aged fail");
    seeded_pending(
        &store,
        44,
        PublicationState::Pending,
        0,
        Some(Verdict::Pass),
    );
    store
        .append_history(history_row_for(44, Verdict::Pass, fresh))
        .expect("seed fresh pass");
    seeded_pending(
        &store,
        45,
        PublicationState::Publishing,
        1,
        Some(Verdict::Pass),
    );
    store
        .append_history(history_row_for(45, Verdict::Pass, aged))
        .expect("seed aged stranded pass");
    // Divergence: state projection lost the verdict (crash between
    // history append and state save) — the durable history verdict
    // still drives the stale signal.
    seeded_pending(&store, 46, PublicationState::Pending, 0, None);
    store
        .append_history(history_row_for(46, Verdict::Pass, aged))
        .expect("seed aged pass with lost state verdict");
    // Inverse divergence: state projection says Pass but the
    // durable result is Fail — no stale signal.
    seeded_pending(
        &store,
        47,
        PublicationState::Pending,
        0,
        Some(Verdict::Pass),
    );
    store
        .append_history(history_row_for(47, Verdict::Fail, aged))
        .expect("seed aged fail with stale pass projection");

    let capture = dir.join("events.log");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&capture)
        .expect("open capture file");
    let (writer, guard) = tracing_appender::non_blocking(file);
    let subscriber = build_test_subscriber(writer);
    let stats = {
        let _guard = tracing::subscriber::set_default(subscriber);
        reconcile_interrupted_publications(&store, now()).expect("reconcile succeeds")
    };
    drop(guard);
    let body = std::fs::read_to_string(&capture).expect("read capture file");

    assert_eq!(stats.interrupted, 1, "only the stranded row reconciles");
    assert_eq!(
        stats.stale_pending_warned, 3,
        "aged passed rows warn (incl. lost state verdict); aged fail, \
         fresh, and inverse-divergence rows do not"
    );
    assert!(
        body.contains(EVENT_PUBLISH_STALE_PENDING),
        "stale signal missing: {body}"
    );
    assert!(
        body.contains(EVENT_PUBLISH_INTERRUPTED),
        "interrupted outcome missing: {body}"
    );
    assert_eq!(
        state_for(&store, 42).publication_state,
        PublicationState::Pending,
        "the stale signal does not mutate pending rows"
    );
    assert_eq!(
        state_for(&store, 45).publication_state,
        PublicationState::FailedRetryable
    );
}

fn history_row_v3_native(pr: u64, completed_at: DateTime<Utc>) -> ReviewHistoryRow {
    let result_json = serde_json::to_string(&ReviewResult {
        schema_version: REVIEW_SCHEMA_VERSION,
        status: ExecutionStatus::Success,
        review: Some(Review {
            verdict: Verdict::Pass,
            summary: "looks good".to_string(),
            findings: vec![],
        }),
        meta: RunMeta {
            engine_version: "test-engine".to_string(),
            finder_model: None,
            verifier_model: None,
            synth_model: None,
            usage: None,
            tool_calls: 0,
            started_at: None,
            finished_at: None,
            migrated_from_schema_version: None,
            rubric_version: None,
            gate_ran: false,
            lane_failures: Vec::new(),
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
        },
    })
    .expect("result serializes");
    ReviewHistoryRow {
        review_run_id: format!("run-v3-{pr}").to_string(),
        repository: repository(),
        pull_request: pr,
        head_sha: SHA.to_string(),
        review_generation: 1,
        completed_at,
        result_json,
    }
}

#[test]
fn native_v3_pending_publication_carries_verdict_and_stale_signal() {
    let dir = tempdir("pub-restart-native-v3");
    let store = ReviewStore::open(&dir).expect("store opens");
    let aged = Utc.with_ymd_and_hms(2026, 12, 21, 3, 0, 0).unwrap();

    seeded_pending(
        &store,
        48,
        PublicationState::Pending,
        0,
        Some(Verdict::Pass),
    );
    store
        .append_history(history_row_v3_native(48, aged))
        .expect("seed native v3 history");

    let pending = store.pending_publications().expect("pending scan");
    let entry = pending
        .iter()
        .find(|p| p.state.pull_request == 48)
        .expect("native v3 row is pending");
    assert_eq!(entry.verdict, Some(Verdict::Pass));

    let stats = reconcile_interrupted_publications(&store, now()).expect("reconcile succeeds");
    assert_eq!(stats.stale_pending_warned, 1);
    assert_eq!(stats.interrupted, 0);
}
