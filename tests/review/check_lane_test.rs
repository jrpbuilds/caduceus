//! Check-lane wiring pins (Phase 4 PR-A1c, design §11 W-A/W-D/W-E):
//! sticky-first isolation, adopt/create/complete execution,
//! fork + flag/static gates, zombie recovery, startup sweep,
//! and day-one render discipline. Harness mirrors
//! `finalizer_test.rs` (MockGitHub wiremock + temp ReviewStore).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use caduceus::config::{AutoReviewConfig, BudgetPreset, Config, ExpertLimits, PublicationMode};
use caduceus::github::check_run::CHECK_RUN_NAME;
use caduceus::github::{Client, HttpCache};
use caduceus::review::check_lane::{
    resolve_lane_context, run_due_check_lane_pass, run_startup_check_sweep, LaneContext,
};
use caduceus::review::sticky_comment::{render_sticky_comment_v3, RenderInputV3};
use caduceus::review::{
    Category, CheckConclusion, CheckFields, CheckOutcome, CheckState, ConclusionMap,
    DueFinalization, Evidence, ExecutionStatus, FinalizeOutcome, FindingV3, PublicationState,
    RepositoryId, ReviewResultV3, ReviewState, ReviewV3, RunMetaV3, Severity, TokenUsage, Verdict,
    REVIEW_SCHEMA_VERSION_V3,
};
use caduceus::state::review::{ReviewHistoryRow, ReviewStore};
use chrono::{DateTime, Duration, TimeZone, Utc};
use wiremock::matchers::{method, path};
use wiremock::{Mock, Request, Respond, ResponseTemplate};

#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::{tempdir, MockGitHub};

const TEST_TOKEN: &str = "ghp_testtoken_value_xyz";
const OWNER: &str = "octocat";
const REPO: &str = "hello-world";
const PR: u64 = 42;
const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SHA2: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn repository() -> RepositoryId {
    RepositoryId {
        owner: OWNER.to_string(),
        repo: REPO.to_string(),
    }
}

fn mock_client(gh: &MockGitHub) -> (Client, Config) {
    let state_dir = tempdir("check-lane");
    let mut cfg = Config::test_defaults(&state_dir);
    cfg.api_base = gh.uri();
    cfg.github_token = Some(TEST_TOKEN.to_string());
    let cache = HttpCache::open(&state_dir).expect("cache opens");
    let client = Client::with_cache(&cfg, cache).expect("client builds");
    (client, cfg)
}

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 9, 7, 13, 0, 0).unwrap()
}

fn meta_started(started_at: Option<DateTime<Utc>>) -> RunMetaV3 {
    RunMetaV3 {
        engine_version: "caduceus-engine-1".to_string(),
        finder_model: Some("test-model".to_string()),
        verifier_model: None,
        synth_model: None,
        usage: Some(TokenUsage {
            prompt_tokens: Some(100),
            completion_tokens: Some(50),
            total_tokens: Some(150),
            legs_complete: false,
            ..Default::default()
        }),
        tool_calls: 3,
        started_at,
        finished_at: None,
        migrated_from_schema_version: None,
        rubric_version: None,
        gate_ran: true,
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
    }
}

fn meta() -> RunMetaV3 {
    meta_started(Some(now() - Duration::seconds(60)))
}

fn finding(severity: Severity, title: &str, body: &str) -> FindingV3 {
    FindingV3 {
        id: "f_0123456789abcdef0123456789abcdef".to_string(),
        severity,
        category: Category::Security,
        confidence: 90,
        title: title.to_string(),
        body: body.to_string(),
        path: Some("src/main.rs".to_string()),
        line: Some(12),
        line_end: Some(12),
        symbol: None,
        evidence: vec![Evidence {
            path: "src/main.rs".to_string(),
            line_start: 12,
            line_end: 12,
            snippet: "let x = 1;".to_string(),
        }],
        repro: None,
        remediation: Some("use env".to_string()),
        source_finder: "core".to_string(),
        verifier: None,
        legacy: false,
        finder_confidence: Some(90),
        proposed_severity: None,
        gate: None,
    }
}

fn review_v3(findings: Vec<FindingV3>) -> ReviewV3 {
    let verdict = if findings.iter().any(|f| f.severity == Severity::Blocking) {
        Verdict::Fail
    } else {
        Verdict::Pass
    };
    ReviewV3 {
        verdict,
        summary: "summary\n\n**Coverage:** 3 of 3 files examined (3 paths read) · **Lane stops:** none · **Verdict scope:** clean over the examined set".to_string(),
        findings,
    }
}

fn blob_v3(review: Option<ReviewV3>, meta: RunMetaV3) -> String {
    let status = if review.is_some() {
        ExecutionStatus::Success
    } else {
        ExecutionStatus::Failure
    };
    serde_json::to_string(&ReviewResultV3 {
        schema_version: REVIEW_SCHEMA_VERSION_V3,
        status,
        review,
        meta,
    })
    .expect("blob serializes")
}

fn history_row(run_id: &str, generation: u64, head_sha: &str, blob: &str) -> ReviewHistoryRow {
    ReviewHistoryRow {
        review_run_id: run_id.to_string(),
        repository: repository(),
        pull_request: PR,
        head_sha: head_sha.to_string(),
        review_generation: generation,
        completed_at: Utc.with_ymd_and_hms(2026, 9, 7, 12, 0, 0).unwrap(),
        result_json: blob.to_string(),
    }
}

fn base_state(generation: u64, publication: PublicationState) -> ReviewState {
    let mut state = ReviewState::new(repository(), PR, generation);
    state.publication_state = publication;
    state
}

fn seed_store(
    label: &str,
    state: &ReviewState,
    rows: Vec<ReviewHistoryRow>,
) -> (ReviewStore, std::path::PathBuf) {
    let dir = tempdir(label);
    let store = ReviewStore::open(&dir).expect("review store opens");
    store.save_review_state(state).expect("seed state");
    for row in rows {
        store.append_history(row).expect("seed history");
    }
    (store, dir)
}

fn due(generation: u64, head_sha: &str) -> DueFinalization {
    DueFinalization {
        repository: repository(),
        pull_request: PR,
        run_generation: generation,
        head_sha: head_sha.to_string(),
    }
}

fn load_state(store: &ReviewStore) -> ReviewState {
    store
        .review_state(&repository(), PR)
        .expect("state read")
        .expect("state row exists")
}

fn check_fields_of(state: &ReviewState) -> CheckFields {
    CheckFields::from_review_state(state)
}

async fn mount_pulls(gh: &MockGitHub, body: serde_json::Value) {
    gh.mount("GET", &format!("/repos/{OWNER}/{REPO}/pulls/{PR}"), body)
        .await;
}

async fn mount_pulls_open(gh: &MockGitHub) {
    mount_pulls(
        gh,
        serde_json::json!({
            "state": "open", "merged": false,
            "head": {"sha": SHA, "repo": {"full_name": "octocat/hello-world"}},
            "base": {"sha": "cccc", "repo": {"full_name": "octocat/hello-world"}}
        }),
    )
    .await;
}

async fn mount_sticky_create(gh: &MockGitHub, comment_id: u64) {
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

fn check_run_json(
    id: u64,
    head_sha: &str,
    status: &str,
    conclusion: Option<&str>,
) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "name": CHECK_RUN_NAME,
        "head_sha": head_sha,
        "status": status,
        "conclusion": conclusion,
        "app": {"id": 6214891, "slug": "caduceus-review"}
    })
}

async fn mount_check_list(gh: &MockGitHub, head_sha: &str, runs: Vec<serde_json::Value>) {
    let total = runs.len() as u64;
    gh.mount(
        "GET",
        &format!("/repos/{OWNER}/{REPO}/commits/{head_sha}/check-runs"),
        serde_json::json!({ "total_count": total, "check_runs": runs }),
    )
    .await;
}

async fn mount_create(gh: &MockGitHub, status: u16, body: serde_json::Value) {
    gh.mount_status(
        "POST",
        &format!("/repos/{OWNER}/{REPO}/check-runs"),
        status,
        body,
    )
    .await;
}

async fn mount_patch_run(gh: &MockGitHub, run_id: u64, status: u16, body: serde_json::Value) {
    gh.mount_status(
        "PATCH",
        &format!("/repos/{OWNER}/{REPO}/check-runs/{run_id}"),
        status,
        body,
    )
    .await;
}

async fn mount_get_run(gh: &MockGitHub, run_id: u64, status: u16, body: serde_json::Value) {
    gh.mount_status(
        "GET",
        &format!("/repos/{OWNER}/{REPO}/check-runs/{run_id}"),
        status,
        body,
    )
    .await;
}

/// Sequential responder: pops templates in order, then repeats the
/// last. Hits counter is shared for assertions (mount_with mocks do
/// not feed MockGitHub's own tally).
#[derive(Clone)]
struct SeqResponder {
    queue: Arc<Mutex<VecDeque<ResponseTemplate>>>,
    last: Arc<Mutex<Option<ResponseTemplate>>>,
    hits: Arc<AtomicUsize>,
}

impl SeqResponder {
    fn new(templates: Vec<ResponseTemplate>) -> Self {
        Self {
            queue: Arc::new(Mutex::new(templates.into_iter().collect())),
            last: Arc::new(Mutex::new(None)),
            hits: Arc::new(AtomicUsize::new(0)),
        }
    }
    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

impl Respond for SeqResponder {
    fn respond(&self, _request: &Request) -> ResponseTemplate {
        self.hits.fetch_add(1, Ordering::SeqCst);
        let next = self.queue.lock().expect("queue lock").pop_front();
        match next {
            Some(template) => {
                *self.last.lock().expect("last lock") = Some(template.clone());
                template
            }
            None => self
                .last
                .lock()
                .expect("last lock")
                .clone()
                .expect("sequence non-empty"),
        }
    }
}

async fn mount_seq(
    gh: &MockGitHub,
    http_method: &str,
    path_pattern: String,
    templates: Vec<ResponseTemplate>,
) -> SeqResponder {
    let seq = SeqResponder::new(templates);
    let for_mock = seq.clone();
    gh.mount_with(move |_server| {
        Mock::given(method(http_method))
            .and(path(path_pattern.as_str()))
            .respond_with(for_mock)
    })
    .await;
    seq
}

fn requests_to(gh: &MockGitHub, needle: &str) -> Vec<Request> {
    gh.received_requests()
        .into_iter()
        .filter(|req| req.url.path().contains(needle))
        .collect()
}

fn count_requests(gh: &MockGitHub, http_method: &str, path_exact: &str) -> usize {
    gh.received_requests()
        .iter()
        .filter(|req| req.method.as_str() == http_method && req.url.path() == path_exact)
        .count()
}

fn request_body(req: &Request) -> serde_json::Value {
    serde_json::from_slice(&req.body).expect("request body is JSON")
}

fn patch_bodies(gh: &MockGitHub, run_id: u64) -> Vec<serde_json::Value> {
    let path = format!("/repos/{OWNER}/{REPO}/check-runs/{run_id}");
    gh.received_requests()
        .into_iter()
        .filter(|req| req.method.as_str() == "PATCH" && req.url.path() == path)
        .map(|req| request_body(&req))
        .collect()
}

/// Seed a Pending gen-1 row + PassClean v3 history blob (the
/// happy-path arrangement most W-A pins vary from).
fn happy_seed(label: &str) -> (ReviewStore, std::path::PathBuf, String) {
    let blob = blob_v3(Some(review_v3(vec![])), meta());
    let state = base_state(1, PublicationState::Pending);
    let (store, dir) = seed_store(label, &state, vec![history_row("run-1", 1, SHA, &blob)]);
    (store, dir, blob)
}

#[tokio::test]
async fn w_a1_happy_path_sticky_then_check_order() {
    let gh = MockGitHub::start().await;
    mount_pulls_open(&gh).await;
    mount_sticky_create(&gh, 99).await;
    mount_check_list(&gh, SHA, vec![]).await;
    mount_create(&gh, 201, check_run_json(7, SHA, "in_progress", None)).await;
    mount_get_run(&gh, 7, 200, check_run_json(7, SHA, "in_progress", None)).await;
    mount_patch_run(
        &gh,
        7,
        200,
        check_run_json(7, SHA, "completed", Some("success")),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let (store, _dir, blob) = happy_seed("a1");
    let ctx = LaneContext::enabled_for_tests();
    let outcome =
        caduceus::review::finalize_review(&client, &cfg, &store, &due(1, SHA), now(), &ctx)
            .await
            .expect("finalize ok");
    assert_eq!(outcome, FinalizeOutcome::Published);

    // Request order: sticky POST before adopt GET / create / PATCH.
    let log = gh.received_requests();
    let pos = |needle: &str, m: &str| {
        log.iter()
            .position(|r| r.url.path().contains(needle) && r.method.as_str() == m)
            .expect("request present")
    };
    let sticky_post = pos("/issues/42/comments", "POST");
    let adopt_get = pos("/commits/", "GET");
    let create_post = log
        .iter()
        .position(|r| {
            r.method.as_str() == "POST"
                && r.url.path() == format!("/repos/{OWNER}/{REPO}/check-runs")
        })
        .expect("create present");
    let patch_pos = pos("/check-runs/7", "PATCH");
    assert!(
        sticky_post < adopt_get && adopt_get < create_post && create_post < patch_pos,
        "order sticky<{sticky_post} adopt<{adopt_get} create<{create_post} patch<{patch_pos}"
    );

    // Sticky body byte-identical to the canonical v3 render.
    let parsed = caduceus::review::parse_review_result_any(&blob).expect("blob parses");
    let review = parsed.review.as_ref().expect("review present");
    let repo_full = format!("{OWNER}/{REPO}");
    let expected_body = render_sticky_comment_v3(&RenderInputV3 {
        review,
        meta: Some(&parsed.meta),
        reviewed_head_sha: SHA,
        current_head_sha: None,
        review_generation: 1,
        publication_mode: PublicationMode::Update,
        repo_full_name: Some(&repo_full),
        show_spend: false,
        min_display_confidence: None,
    });
    let sticky_req = log
        .iter()
        .find(|r| r.method.as_str() == "POST" && r.url.path().contains("/issues/42/comments"))
        .expect("sticky request");
    assert_eq!(request_body(sticky_req)["body"], expected_body);

    let state = load_state(&store);
    assert_eq!(state.publication_state, PublicationState::Published);
    let fields = check_fields_of(&state);
    assert_eq!(fields.check_state, CheckState::Completed);
    assert_eq!(fields.check_conclusion, Some(CheckConclusion::Success));
    assert_eq!(fields.check_run_id, Some(7));
    assert_eq!(ctx.counters().check_created, 1);
    assert_eq!(ctx.counters().check_completed, 1);
}

#[tokio::test]
async fn w_a2_lane_create_500_keeps_sticky_and_schedules_retry() {
    let gh = MockGitHub::start().await;
    mount_pulls_open(&gh).await;
    mount_sticky_create(&gh, 99).await;
    mount_check_list(&gh, SHA, vec![]).await;
    mount_create(&gh, 500, serde_json::json!({ "message": "boom" })).await;
    let (client, cfg) = mock_client(&gh);
    let (store, _dir, _blob) = happy_seed("a2");
    let ctx = LaneContext::enabled_for_tests();
    let outcome =
        caduceus::review::finalize_review(&client, &cfg, &store, &due(1, SHA), now(), &ctx)
            .await
            .expect("finalize ok");
    assert_eq!(outcome, FinalizeOutcome::Published);
    let state = load_state(&store);
    // Publication fields: exactly one claim, no retry debt.
    assert_eq!(state.publication_state, PublicationState::Published);
    assert_eq!(state.publication_attempt_count, 1);
    assert_eq!(state.next_publish_at, None);
    assert_eq!(state.last_publish_error, None);
    assert_eq!(state.sticky_comment_id, Some(99));
    let fields = check_fields_of(&state);
    assert_eq!(fields.check_state, CheckState::Queued);
    assert_eq!(fields.check_attempt_count, 1);
    assert_eq!(
        fields.check_next_attempt_at,
        Some(now() + Duration::seconds(1))
    );
    assert_eq!(
        fields.check_last_error_class,
        Some(caduceus::review::CheckLaneErrorClass::Retryable)
    );
    assert!(
        patch_bodies(&gh, 7).is_empty(),
        "no PATCH after failed create"
    );
}

#[tokio::test]
async fn w_a3_lane_complete_bare_403_abandons() {
    let gh = MockGitHub::start().await;
    mount_pulls_open(&gh).await;
    mount_sticky_create(&gh, 99).await;
    mount_check_list(&gh, SHA, vec![]).await;
    mount_create(&gh, 201, check_run_json(7, SHA, "in_progress", None)).await;
    mount_get_run(&gh, 7, 200, check_run_json(7, SHA, "in_progress", None)).await;
    mount_patch_run(
        &gh,
        7,
        403,
        serde_json::json!({ "message": "Resource not accessible by integration" }),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let (store, _dir, _blob) = happy_seed("a3");
    let ctx = LaneContext::enabled_for_tests();
    let outcome =
        caduceus::review::finalize_review(&client, &cfg, &store, &due(1, SHA), now(), &ctx)
            .await
            .expect("finalize ok");
    assert_eq!(outcome, FinalizeOutcome::Published);
    let state = load_state(&store);
    assert_eq!(state.publication_state, PublicationState::Published);
    assert_eq!(state.next_publish_at, None);
    assert_eq!(state.last_publish_error, None);
    let fields = check_fields_of(&state);
    assert_eq!(fields.check_state, CheckState::Abandoned);
    assert_eq!(
        fields.check_last_error_class,
        Some(caduceus::review::CheckLaneErrorClass::Forbidden)
    );
    assert_eq!(fields.check_run_id, Some(7));
}

#[tokio::test]
async fn w_a4_sticky_failure_sends_zero_check_requests() {
    let gh = MockGitHub::start().await;
    mount_pulls_open(&gh).await;
    gh.mount_paged(
        &format!("/repos/{OWNER}/{REPO}/issues/{PR}/comments"),
        vec![serde_json::json!([])],
    )
    .await;
    gh.mount_status(
        "POST",
        &format!("/repos/{OWNER}/{REPO}/issues/{PR}/comments"),
        500,
        serde_json::json!({ "message": "boom" }),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let (store, _dir, _blob) = happy_seed("a4");
    let ctx = LaneContext::enabled_for_tests();
    let outcome =
        caduceus::review::finalize_review(&client, &cfg, &store, &due(1, SHA), now(), &ctx)
            .await
            .expect("finalize ok");
    assert!(
        matches!(outcome, FinalizeOutcome::FailedRetryable { .. }),
        "sticky retryable, got {outcome:?}"
    );
    assert!(
        requests_to(&gh, "check-runs").is_empty(),
        "zero check-runs HTTP when sticky fails first"
    );
    let fields = check_fields_of(&load_state(&store));
    assert_eq!(fields.check_state, CheckState::Queued, "intent-only");
    assert_eq!(fields.check_head_sha.as_deref(), Some(SHA));
    assert_eq!(fields.check_review_generation, Some(1));
    assert_eq!(fields.check_run_id, None);
}

#[tokio::test]
async fn w_a6_finalize_twice_creates_exactly_once() {
    let gh = MockGitHub::start().await;
    mount_pulls_open(&gh).await;
    mount_sticky_create(&gh, 99).await;
    mount_check_list(&gh, SHA, vec![]).await;
    mount_create(&gh, 201, check_run_json(7, SHA, "in_progress", None)).await;
    mount_get_run(&gh, 7, 200, check_run_json(7, SHA, "in_progress", None)).await;
    mount_patch_run(
        &gh,
        7,
        200,
        check_run_json(7, SHA, "completed", Some("success")),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let (store, _dir, _blob) = happy_seed("a6");
    let ctx = LaneContext::enabled_for_tests();
    let first = caduceus::review::finalize_review(&client, &cfg, &store, &due(1, SHA), now(), &ctx)
        .await
        .expect("first finalize");
    assert_eq!(first, FinalizeOutcome::Published);
    let second =
        caduceus::review::finalize_review(&client, &cfg, &store, &due(1, SHA), now(), &ctx)
            .await
            .expect("second finalize");
    assert_eq!(second, FinalizeOutcome::AlreadyFinal);
    run_due_check_lane_pass(&client, &cfg, &store, now(), &ctx).await;
    assert_eq!(
        count_requests(&gh, "POST", &format!("/repos/{OWNER}/{REPO}/check-runs")),
        1,
        "exactly one create across finalize-twice + scan"
    );
    assert_eq!(
        check_fields_of(&load_state(&store)).check_state,
        CheckState::Completed
    );
}

#[tokio::test]
async fn w_a10_execution_error_completes_with_failure() {
    let gh = MockGitHub::start().await;
    mount_pulls_open(&gh).await;
    mount_check_list(&gh, SHA, vec![]).await;
    mount_create(&gh, 201, check_run_json(7, SHA, "in_progress", None)).await;
    mount_get_run(&gh, 7, 200, check_run_json(7, SHA, "in_progress", None)).await;
    mount_patch_run(
        &gh,
        7,
        200,
        check_run_json(7, SHA, "completed", Some("failure")),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let blob = blob_v3(None, meta());
    let state = base_state(1, PublicationState::Pending);
    let (store, _dir) = seed_store("a10", &state, vec![history_row("run-1", 1, SHA, &blob)]);
    let ctx = LaneContext::enabled_for_tests();
    let outcome =
        caduceus::review::finalize_review(&client, &cfg, &store, &due(1, SHA), now(), &ctx)
            .await
            .expect("finalize ok");
    assert_eq!(
        outcome,
        FinalizeOutcome::NoState,
        "sticky sentinel unchanged"
    );
    let row = load_state(&store);
    assert_eq!(
        row.last_publish_error.as_deref(),
        Some("no_publishable_result")
    );
    let fields = check_fields_of(&row);
    assert_eq!(fields.check_state, CheckState::Completed);
    assert_eq!(fields.check_conclusion, Some(CheckConclusion::Failure));
    let bodies = patch_bodies(&gh, 7);
    assert_eq!(bodies.len(), 1);
    assert_eq!(bodies[0]["conclusion"], "failure");
    assert_eq!(
        bodies[0]["output"]["title"],
        "Error — review did not complete"
    );
}

/// Published row with preset check fields + history (crash-window
/// scan arrangements).
fn published_seed(
    label: &str,
    fields: &CheckFields,
    blob: &str,
    head_sha: &str,
) -> (ReviewStore, std::path::PathBuf) {
    let mut state = base_state(1, PublicationState::Published);
    state.sticky_comment_id = Some(99);
    fields.apply_to(&mut state);
    seed_store(label, &state, vec![history_row("run-1", 1, head_sha, blob)])
}

fn intent_fields(state: CheckState, run_id: Option<u64>) -> CheckFields {
    CheckFields {
        check_state: state,
        check_head_sha: Some(SHA.to_string()),
        check_run_id: run_id,
        check_review_generation: Some(1),
        check_conclusion: None,
        check_last_error: None,
        check_last_error_class: None,
        check_attempt_count: 0,
        check_next_attempt_at: None,
    }
}

#[tokio::test]
async fn w_a5a_crash_post_intent_scan_creates_and_completes() {
    let gh = MockGitHub::start().await;
    mount_pulls_open(&gh).await;
    mount_check_list(&gh, SHA, vec![]).await;
    mount_create(&gh, 201, check_run_json(7, SHA, "in_progress", None)).await;
    mount_patch_run(
        &gh,
        7,
        200,
        check_run_json(7, SHA, "completed", Some("success")),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let blob = blob_v3(Some(review_v3(vec![])), meta());
    let (store, _dir) = published_seed("a5a", &intent_fields(CheckState::Queued, None), &blob, SHA);
    let ctx = LaneContext::enabled_for_tests();
    run_due_check_lane_pass(&client, &cfg, &store, now(), &ctx).await;
    let fields = check_fields_of(&load_state(&store));
    assert_eq!(fields.check_state, CheckState::Completed);
    assert_eq!(fields.check_run_id, Some(7));
}

#[tokio::test]
async fn w_a5b_crash_post_create_scan_patches_bound_id_only() {
    let gh = MockGitHub::start().await;
    mount_pulls_open(&gh).await;
    mount_get_run(&gh, 7, 200, check_run_json(7, SHA, "in_progress", None)).await;
    mount_patch_run(
        &gh,
        7,
        200,
        check_run_json(7, SHA, "completed", Some("success")),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let blob = blob_v3(Some(review_v3(vec![])), meta());
    let (store, _dir) = published_seed(
        "a5b",
        &intent_fields(CheckState::Running, Some(7)),
        &blob,
        SHA,
    );
    let ctx = LaneContext::enabled_for_tests();
    run_due_check_lane_pass(&client, &cfg, &store, now(), &ctx).await;
    assert_eq!(
        count_requests(&gh, "POST", &format!("/repos/{OWNER}/{REPO}/check-runs")),
        0,
        "zero POSTs on bound-id recovery"
    );
    assert_eq!(patch_bodies(&gh, 7).len(), 1);
    assert_eq!(
        check_fields_of(&load_state(&store)).check_state,
        CheckState::Completed
    );
}

#[tokio::test]
async fn w_a5c_crash_post_complete_scan_persists_without_patch() {
    let gh = MockGitHub::start().await;
    mount_pulls_open(&gh).await;
    mount_get_run(
        &gh,
        7,
        200,
        check_run_json(7, SHA, "completed", Some("success")),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let blob = blob_v3(Some(review_v3(vec![])), meta());
    let (store, _dir) = published_seed(
        "a5c",
        &intent_fields(CheckState::Running, Some(7)),
        &blob,
        SHA,
    );
    let ctx = LaneContext::enabled_for_tests();
    run_due_check_lane_pass(&client, &cfg, &store, now(), &ctx).await;
    assert!(patch_bodies(&gh, 7).is_empty(), "GET-match sends no PATCH");
    assert_eq!(
        count_requests(&gh, "POST", &format!("/repos/{OWNER}/{REPO}/check-runs")),
        0
    );
    let fields = check_fields_of(&load_state(&store));
    assert_eq!(fields.check_state, CheckState::Completed);
    assert_eq!(fields.check_conclusion, Some(CheckConclusion::Success));
}

#[tokio::test]
async fn w_a5d_crash_pre_persist_scan_adopts_existing_run() {
    let gh = MockGitHub::start().await;
    mount_pulls_open(&gh).await;
    mount_check_list(&gh, SHA, vec![check_run_json(7, SHA, "in_progress", None)]).await;
    mount_patch_run(
        &gh,
        7,
        200,
        check_run_json(7, SHA, "completed", Some("success")),
    )
    .await;
    mount_get_run(&gh, 7, 200, check_run_json(7, SHA, "in_progress", None)).await;
    let (client, cfg) = mock_client(&gh);
    let blob = blob_v3(Some(review_v3(vec![])), meta());
    let (store, _dir) = published_seed("a5d", &intent_fields(CheckState::Queued, None), &blob, SHA);
    let ctx = LaneContext::enabled_for_tests();
    run_due_check_lane_pass(&client, &cfg, &store, now(), &ctx).await;
    assert_eq!(
        count_requests(&gh, "POST", &format!("/repos/{OWNER}/{REPO}/check-runs")),
        0,
        "adopted id is patched, never re-created"
    );
    assert_eq!(patch_bodies(&gh, 7).len(), 1);
    let fields = check_fields_of(&load_state(&store));
    assert_eq!(fields.check_run_id, Some(7));
    assert_eq!(fields.check_state, CheckState::Completed);
}

#[tokio::test]
async fn w_a7_deadline_from_queued_creates_then_times_out() {
    let gh = MockGitHub::start().await;
    mount_pulls_open(&gh).await;
    mount_sticky_create(&gh, 99).await;
    mount_check_list(&gh, SHA, vec![]).await;
    mount_create(&gh, 201, check_run_json(7, SHA, "in_progress", None)).await;
    mount_patch_run(
        &gh,
        7,
        200,
        check_run_json(7, SHA, "completed", Some("timed_out")),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let stale = meta_started(Some(now() - Duration::seconds(7200)));
    let blob = blob_v3(Some(review_v3(vec![])), stale);
    let state = base_state(1, PublicationState::Pending);
    let (store, _dir) = seed_store("a7", &state, vec![history_row("run-1", 1, SHA, &blob)]);
    let ctx = LaneContext::enabled_for_tests();
    let outcome =
        caduceus::review::finalize_review(&client, &cfg, &store, &due(1, SHA), now(), &ctx)
            .await
            .expect("finalize ok");
    assert_eq!(outcome, FinalizeOutcome::Published);
    let bodies = patch_bodies(&gh, 7);
    assert_eq!(bodies.len(), 1);
    assert_eq!(bodies[0]["conclusion"], "timed_out");
    assert_eq!(bodies[0]["output"]["title"], "Timed out");
    let fields = check_fields_of(&load_state(&store));
    assert_eq!(fields.check_conclusion, Some(CheckConclusion::TimedOut));
}

#[tokio::test]
async fn w_a7b_deadline_from_running_patches_timed_out_without_readback() {
    let gh = MockGitHub::start().await;
    mount_pulls_open(&gh).await;
    mount_patch_run(
        &gh,
        7,
        200,
        check_run_json(7, SHA, "completed", Some("timed_out")),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    // Fail verdict + stale start: deadline still wins (precedence).
    let stale = meta_started(Some(now() - Duration::seconds(7200)));
    let blob = blob_v3(
        Some(review_v3(vec![finding(
            Severity::Blocking,
            "bug",
            "broken",
        )])),
        stale,
    );
    let (store, _dir) = published_seed(
        "a7b",
        &intent_fields(CheckState::Running, Some(7)),
        &blob,
        SHA,
    );
    let ctx = LaneContext::enabled_for_tests();
    run_due_check_lane_pass(&client, &cfg, &store, now(), &ctx).await;
    let bodies = patch_bodies(&gh, 7);
    assert_eq!(bodies.len(), 1);
    assert_eq!(bodies[0]["conclusion"], "timed_out");
    assert_eq!(
        count_requests(&gh, "GET", &format!("/repos/{OWNER}/{REPO}/check-runs/7")),
        0,
        "deadline path sends no GET readback"
    );
    assert_eq!(
        check_fields_of(&load_state(&store)).check_conclusion,
        Some(CheckConclusion::TimedOut)
    );
}

#[tokio::test]
async fn w_a8a_cancel_running_patches_cancelled() {
    let gh = MockGitHub::start().await;
    mount_pulls_open(&gh).await;
    mount_patch_run(
        &gh,
        7,
        200,
        check_run_json(7, SHA, "completed", Some("cancelled")),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let blob = blob_v3(Some(review_v3(vec![])), meta());
    let (store, _dir) = published_seed(
        "a8a",
        &intent_fields(CheckState::Running, Some(7)),
        &blob,
        SHA,
    );
    let token = tokio_util::sync::CancellationToken::new();
    token.cancel();
    let ctx = LaneContext::enabled_for_tests_with_token(token);
    run_due_check_lane_pass(&client, &cfg, &store, now(), &ctx).await;
    let bodies = patch_bodies(&gh, 7);
    assert_eq!(bodies.len(), 1);
    assert_eq!(bodies[0]["conclusion"], "cancelled");
    assert_eq!(bodies[0]["output"]["title"], "Cancelled");
    let fields = check_fields_of(&load_state(&store));
    assert_eq!(fields.check_state, CheckState::Completed);
    assert_eq!(fields.check_conclusion, Some(CheckConclusion::Cancelled));
}

#[tokio::test]
async fn w_a8b_cancel_queued_supersedes_locally_without_http() {
    let gh = MockGitHub::start().await;
    let (client, cfg) = mock_client(&gh);
    let blob = blob_v3(Some(review_v3(vec![])), meta());
    let (store, _dir) = published_seed("a8b", &intent_fields(CheckState::Queued, None), &blob, SHA);
    let token = tokio_util::sync::CancellationToken::new();
    token.cancel();
    let ctx = LaneContext::enabled_for_tests_with_token(token);
    run_due_check_lane_pass(&client, &cfg, &store, now(), &ctx).await;
    assert!(
        requests_to(&gh, "check-runs").is_empty(),
        "cancel-queued sends zero check HTTP"
    );
    let fields = check_fields_of(&load_state(&store));
    assert_eq!(fields.check_state, CheckState::Superseded);
    assert_eq!(fields.check_conclusion, None);
}

#[tokio::test]
async fn w_a9a_gone_closed_unmerged_supersedes_locally() {
    let gh = MockGitHub::start().await;
    mount_pulls(
        &gh,
        serde_json::json!({
            "state": "closed", "merged": false,
            "head": {"sha": SHA, "repo": {"full_name": "octocat/hello-world"}},
            "base": {"sha": "cccc", "repo": {"full_name": "octocat/hello-world"}}
        }),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let (store, _dir, _blob) = happy_seed("a9a");
    let ctx = LaneContext::enabled_for_tests();
    let outcome =
        caduceus::review::finalize_review(&client, &cfg, &store, &due(1, SHA), now(), &ctx)
            .await
            .expect("finalize ok");
    assert_eq!(outcome, FinalizeOutcome::SkippedClosedUnmerged);
    assert!(
        requests_to(&gh, "check-runs").is_empty(),
        "gone-closed sends zero check HTTP"
    );
    let fields = check_fields_of(&load_state(&store));
    assert_eq!(fields.check_state, CheckState::Superseded);
    assert_eq!(fields.check_run_id, None);
}

#[tokio::test]
async fn w_a9b_gone_merged_and_pr404_supersede_locally() {
    // Merged variant.
    let gh = MockGitHub::start().await;
    mount_pulls(
        &gh,
        serde_json::json!({
            "state": "closed", "merged": true, "merge_commit_sha": "ddd",
            "head": {"sha": SHA, "repo": {"full_name": "octocat/hello-world"}},
            "base": {"sha": "cccc", "repo": {"full_name": "octocat/hello-world"}}
        }),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let (store, _dir, _blob) = happy_seed("a9b-merged");
    let ctx = LaneContext::enabled_for_tests();
    let outcome =
        caduceus::review::finalize_review(&client, &cfg, &store, &due(1, SHA), now(), &ctx)
            .await
            .expect("finalize ok");
    assert_eq!(outcome, FinalizeOutcome::SkippedMerged);
    assert!(requests_to(&gh, "check-runs").is_empty());
    assert_eq!(
        check_fields_of(&load_state(&store)).check_state,
        CheckState::Superseded
    );

    // PR-404 variant (fresh harness/store).
    let gh = MockGitHub::start().await;
    gh.mount_status(
        "GET",
        &format!("/repos/{OWNER}/{REPO}/pulls/{PR}"),
        404,
        serde_json::json!({ "message": "Not Found" }),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let (store, _dir, _blob) = happy_seed("a9b-404");
    let ctx = LaneContext::enabled_for_tests();
    let outcome =
        caduceus::review::finalize_review(&client, &cfg, &store, &due(1, SHA), now(), &ctx)
            .await
            .expect("finalize ok");
    assert_eq!(outcome, FinalizeOutcome::PrGone);
    assert!(requests_to(&gh, "check-runs").is_empty());
    assert_eq!(
        check_fields_of(&load_state(&store)).check_state,
        CheckState::Superseded
    );
}

#[tokio::test]
async fn w_a17_fork_head_never_creates_and_supersedes_locally() {
    let gh = MockGitHub::start().await;
    mount_pulls(
        &gh,
        serde_json::json!({
            "state": "open", "merged": false,
            "head": {"sha": SHA, "repo": {"full_name": "someone/fork"}},
            "base": {"sha": "cccc", "repo": {"full_name": "octocat/hello-world"}}
        }),
    )
    .await;
    mount_sticky_create(&gh, 99).await;
    let (client, cfg) = mock_client(&gh);
    let (store, _dir, _blob) = happy_seed("a17");
    let ctx = LaneContext::enabled_for_tests();
    let outcome =
        caduceus::review::finalize_review(&client, &cfg, &store, &due(1, SHA), now(), &ctx)
            .await
            .expect("finalize ok");
    assert_eq!(
        outcome,
        FinalizeOutcome::Published,
        "sticky publishes for forks"
    );
    assert_eq!(
        count_requests(&gh, "POST", &format!("/repos/{OWNER}/{REPO}/check-runs")),
        0,
        "zero fork check POSTs"
    );
    assert!(requests_to(&gh, "check-runs").is_empty());
    assert_eq!(
        check_fields_of(&load_state(&store)).check_state,
        CheckState::Superseded
    );
}

#[tokio::test]
async fn w_a17b_missing_head_repo_supersedes_locally() {
    let gh = MockGitHub::start().await;
    mount_pulls(
        &gh,
        serde_json::json!({
            "state": "open", "merged": false,
            "head": {"sha": SHA, "repo": null},
            "base": {"sha": "cccc", "repo": {"full_name": "octocat/hello-world"}}
        }),
    )
    .await;
    mount_sticky_create(&gh, 99).await;
    let (client, cfg) = mock_client(&gh);
    let (store, _dir, _blob) = happy_seed("a17b");
    let ctx = LaneContext::enabled_for_tests();
    let outcome =
        caduceus::review::finalize_review(&client, &cfg, &store, &due(1, SHA), now(), &ctx)
            .await
            .expect("finalize ok");
    assert_eq!(outcome, FinalizeOutcome::Published);
    assert!(requests_to(&gh, "check-runs").is_empty());
    assert_eq!(
        check_fields_of(&load_state(&store)).check_state,
        CheckState::Superseded
    );
}

const PRED_SHA: &str = "cccccccccccccccccccccccccccccccccccccccc";

/// Gen-2 successor arrangement: gen1 history at PRED_SHA, gen2
/// Pending at SHA2 with the reset (NeverStarted, gen-bound)
/// check fields an enqueue leaves behind.
fn successor_seed(label: &str) -> (ReviewStore, std::path::PathBuf) {
    let blob1 = blob_v3(Some(review_v3(vec![])), meta());
    let blob2 = blob_v3(Some(review_v3(vec![])), meta());
    let mut state = base_state(2, PublicationState::Pending);
    CheckFields {
        check_review_generation: Some(2),
        ..Default::default()
    }
    .apply_to(&mut state);
    seed_store(
        label,
        &state,
        vec![
            history_row("run-1", 1, PRED_SHA, &blob1),
            history_row("run-2", 2, SHA2, &blob2),
        ],
    )
}

#[tokio::test]
async fn w_a11a_predecessor_retryable_blocks_successor_create_until_next_pass() {
    let gh = MockGitHub::start().await;
    mount_pulls_open(&gh).await;
    mount_sticky_create(&gh, 99).await;
    mount_check_list(
        &gh,
        PRED_SHA,
        vec![check_run_json(5, PRED_SHA, "in_progress", None)],
    )
    .await;
    let pred_patch = mount_seq(
        &gh,
        "PATCH",
        format!("/repos/{OWNER}/{REPO}/check-runs/5"),
        vec![
            ResponseTemplate::new(500).set_body_json(serde_json::json!({ "message": "boom" })),
            ResponseTemplate::new(200).set_body_json(check_run_json(
                5,
                PRED_SHA,
                "completed",
                Some("neutral"),
            )),
        ],
    )
    .await;
    mount_check_list(&gh, SHA2, vec![]).await;
    mount_create(&gh, 201, check_run_json(7, SHA2, "in_progress", None)).await;
    mount_get_run(&gh, 7, 200, check_run_json(7, SHA2, "in_progress", None)).await;
    mount_patch_run(
        &gh,
        7,
        200,
        check_run_json(7, SHA2, "completed", Some("success")),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let (store, _dir) = successor_seed("a11a");
    let ctx = LaneContext::enabled_for_tests();

    let outcome =
        caduceus::review::finalize_review(&client, &cfg, &store, &due(2, SHA2), now(), &ctx)
            .await
            .expect("finalize ok");
    assert_eq!(outcome, FinalizeOutcome::Published);
    assert_eq!(
        count_requests(&gh, "POST", &format!("/repos/{OWNER}/{REPO}/check-runs")),
        0,
        "no successor POST while predecessor supersede is retryable-failing"
    );
    assert_eq!(pred_patch.hits(), 1);
    assert_eq!(
        check_fields_of(&load_state(&store)).check_state,
        CheckState::Queued
    );

    // Next pass: predecessor PATCH succeeds, successor proceeds.
    run_due_check_lane_pass(&client, &cfg, &store, now(), &ctx).await;
    assert_eq!(pred_patch.hits(), 2);
    assert_eq!(
        count_requests(&gh, "POST", &format!("/repos/{OWNER}/{REPO}/check-runs")),
        1
    );
    let fields = check_fields_of(&load_state(&store));
    assert_eq!(fields.check_state, CheckState::Completed);
    assert_eq!(fields.check_run_id, Some(7));
}

#[tokio::test]
async fn w_a11b_predecessor_terminal_failure_proceeds_same_pass() {
    let gh = MockGitHub::start().await;
    mount_pulls_open(&gh).await;
    mount_sticky_create(&gh, 99).await;
    mount_check_list(
        &gh,
        PRED_SHA,
        vec![check_run_json(5, PRED_SHA, "in_progress", None)],
    )
    .await;
    mount_patch_run(
        &gh,
        5,
        403,
        serde_json::json!({ "message": "Resource not accessible by integration" }),
    )
    .await;
    mount_check_list(&gh, SHA2, vec![]).await;
    mount_create(&gh, 201, check_run_json(7, SHA2, "in_progress", None)).await;
    mount_get_run(&gh, 7, 200, check_run_json(7, SHA2, "in_progress", None)).await;
    mount_patch_run(
        &gh,
        7,
        200,
        check_run_json(7, SHA2, "completed", Some("success")),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let (store, _dir) = successor_seed("a11b");
    let ctx = LaneContext::enabled_for_tests();
    let outcome =
        caduceus::review::finalize_review(&client, &cfg, &store, &due(2, SHA2), now(), &ctx)
            .await
            .expect("finalize ok");
    assert_eq!(outcome, FinalizeOutcome::Published);
    assert_eq!(
        count_requests(&gh, "POST", &format!("/repos/{OWNER}/{REPO}/check-runs")),
        1,
        "terminal predecessor failure logs and proceeds same-pass"
    );
    assert_eq!(
        check_fields_of(&load_state(&store)).check_state,
        CheckState::Completed
    );
}

#[tokio::test]
async fn w_a12_retry_budget_across_ticks_honours_retry_after() {
    let gh = MockGitHub::start().await;
    mount_pulls_open(&gh).await;
    mount_check_list(&gh, SHA, vec![]).await;
    let template = || {
        ResponseTemplate::new(429)
            .insert_header("retry-after", "30")
            .set_body_json(serde_json::json!({ "message": "rate limited" }))
    };
    let posts = mount_seq(
        &gh,
        "POST",
        format!("/repos/{OWNER}/{REPO}/check-runs"),
        vec![template(), template(), template()],
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let blob = blob_v3(Some(review_v3(vec![])), meta());
    let (store, _dir) = published_seed("a12", &intent_fields(CheckState::Queued, None), &blob, SHA);
    let ctx = LaneContext::enabled_for_tests();
    let t0 = now();

    run_due_check_lane_pass(&client, &cfg, &store, t0, &ctx).await;
    let fields = check_fields_of(&load_state(&store));
    assert_eq!(fields.check_attempt_count, 1);
    assert_eq!(
        fields.check_next_attempt_at,
        Some(t0 + Duration::seconds(30))
    );

    // Before due: scan sends nothing.
    run_due_check_lane_pass(&client, &cfg, &store, t0 + Duration::seconds(29), &ctx).await;
    assert_eq!(posts.hits(), 1);
    assert_eq!(check_fields_of(&load_state(&store)).check_attempt_count, 1);

    run_due_check_lane_pass(&client, &cfg, &store, t0 + Duration::seconds(30), &ctx).await;
    let fields = check_fields_of(&load_state(&store));
    assert_eq!(fields.check_attempt_count, 2);
    assert_eq!(
        fields.check_next_attempt_at,
        Some(t0 + Duration::seconds(60))
    );

    run_due_check_lane_pass(&client, &cfg, &store, t0 + Duration::seconds(60), &ctx).await;
    let fields = check_fields_of(&load_state(&store));
    assert_eq!(fields.check_state, CheckState::Abandoned);
    assert_eq!(fields.check_attempt_count, 3);
    assert_eq!(fields.check_next_attempt_at, None);
    assert_eq!(posts.hits(), 3);
}

#[tokio::test]
async fn w_a13_unauthorized_refresh_retries_once_then_completes() {
    let gh = MockGitHub::start().await;
    mount_pulls_open(&gh).await;
    mount_get_run(&gh, 7, 200, check_run_json(7, SHA, "in_progress", None)).await;
    let patches = mount_seq(
        &gh,
        "PATCH",
        format!("/repos/{OWNER}/{REPO}/check-runs/7"),
        vec![
            ResponseTemplate::new(401)
                .set_body_json(serde_json::json!({ "message": "Bad credentials" })),
            ResponseTemplate::new(200).set_body_json(check_run_json(
                7,
                SHA,
                "completed",
                Some("success"),
            )),
        ],
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let blob = blob_v3(Some(review_v3(vec![])), meta());
    let (store, _dir) = published_seed(
        "a13",
        &intent_fields(CheckState::Running, Some(7)),
        &blob,
        SHA,
    );
    let ctx = LaneContext::enabled_for_tests();
    run_due_check_lane_pass(&client, &cfg, &store, now(), &ctx).await;
    assert_eq!(patches.hits(), 2, "one refresh-retry within the pass");
    assert_eq!(
        check_fields_of(&load_state(&store)).check_state,
        CheckState::Completed
    );
}

#[tokio::test]
async fn w_a13b_persistent_unauthorized_abandons_after_sequence() {
    let gh = MockGitHub::start().await;
    mount_pulls_open(&gh).await;
    mount_get_run(&gh, 7, 200, check_run_json(7, SHA, "in_progress", None)).await;
    let patches = mount_seq(
        &gh,
        "PATCH",
        format!("/repos/{OWNER}/{REPO}/check-runs/7"),
        vec![ResponseTemplate::new(401)
            .set_body_json(serde_json::json!({ "message": "Bad credentials" }))],
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let blob = blob_v3(Some(review_v3(vec![])), meta());
    let (store, _dir) = published_seed(
        "a13b",
        &intent_fields(CheckState::Running, Some(7)),
        &blob,
        SHA,
    );
    let ctx = LaneContext::enabled_for_tests();
    run_due_check_lane_pass(&client, &cfg, &store, now(), &ctx).await;
    assert_eq!(patches.hits(), 2);
    let fields = check_fields_of(&load_state(&store));
    assert_eq!(fields.check_state, CheckState::Abandoned);
    assert_eq!(
        fields.check_last_error_class,
        Some(caduceus::review::CheckLaneErrorClass::Unauthorized)
    );
}

#[tokio::test]
async fn w_a14_patch_404_adopts_replacement_run_same_pass() {
    let gh = MockGitHub::start().await;
    mount_pulls_open(&gh).await;
    mount_get_run(&gh, 7, 404, serde_json::json!({ "message": "Not Found" })).await;
    mount_check_list(&gh, SHA, vec![check_run_json(9, SHA, "in_progress", None)]).await;
    mount_patch_run(
        &gh,
        9,
        200,
        check_run_json(9, SHA, "completed", Some("success")),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let blob = blob_v3(Some(review_v3(vec![])), meta());
    let (store, _dir) = published_seed(
        "a14",
        &intent_fields(CheckState::Running, Some(7)),
        &blob,
        SHA,
    );
    let ctx = LaneContext::enabled_for_tests();
    run_due_check_lane_pass(&client, &cfg, &store, now(), &ctx).await;
    assert_eq!(patch_bodies(&gh, 9).len(), 1);
    let fields = check_fields_of(&load_state(&store));
    assert_eq!(
        fields.check_run_id,
        Some(9),
        "run id rebound to adopted run"
    );
    assert_eq!(fields.check_state, CheckState::Completed);
}

#[tokio::test]
async fn w_a14b_patch_404_adopt_miss_recreates_once() {
    let gh = MockGitHub::start().await;
    mount_pulls_open(&gh).await;
    mount_get_run(&gh, 7, 404, serde_json::json!({ "message": "Not Found" })).await;
    mount_check_list(&gh, SHA, vec![]).await;
    mount_create(&gh, 201, check_run_json(11, SHA, "in_progress", None)).await;
    mount_patch_run(
        &gh,
        11,
        200,
        check_run_json(11, SHA, "completed", Some("success")),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let blob = blob_v3(Some(review_v3(vec![])), meta());
    let (store, _dir) = published_seed(
        "a14b",
        &intent_fields(CheckState::Running, Some(7)),
        &blob,
        SHA,
    );
    let ctx = LaneContext::enabled_for_tests();
    run_due_check_lane_pass(&client, &cfg, &store, now(), &ctx).await;
    let fields = check_fields_of(&load_state(&store));
    assert_eq!(fields.check_run_id, Some(11));
    assert_eq!(fields.check_state, CheckState::Completed);
}

#[tokio::test]
async fn w_a14c_second_404_cycle_abandons() {
    let gh = MockGitHub::start().await;
    mount_pulls_open(&gh).await;
    mount_get_run(&gh, 7, 404, serde_json::json!({ "message": "Not Found" })).await;
    mount_get_run(&gh, 11, 404, serde_json::json!({ "message": "Not Found" })).await;
    mount_check_list(&gh, SHA, vec![]).await;
    mount_create(&gh, 201, check_run_json(11, SHA, "in_progress", None)).await;
    mount_patch_run(&gh, 11, 404, serde_json::json!({ "message": "Not Found" })).await;
    let (client, cfg) = mock_client(&gh);
    let blob = blob_v3(Some(review_v3(vec![])), meta());
    let (store, _dir) = published_seed(
        "a14c",
        &intent_fields(CheckState::Running, Some(7)),
        &blob,
        SHA,
    );
    let ctx = LaneContext::enabled_for_tests();

    run_due_check_lane_pass(&client, &cfg, &store, now(), &ctx).await;
    let fields = check_fields_of(&load_state(&store));
    assert_eq!(fields.check_state, CheckState::Running);
    assert_eq!(fields.check_run_id, Some(11));
    assert_eq!(
        fields.check_last_error_class,
        Some(caduceus::review::CheckLaneErrorClass::NotFound)
    );

    run_due_check_lane_pass(&client, &cfg, &store, now(), &ctx).await;
    assert_eq!(
        check_fields_of(&load_state(&store)).check_state,
        CheckState::Abandoned,
        "second consecutive adopt-miss abandons (design §7.3)"
    );
}

#[tokio::test]
async fn w_a15_flag_off_is_sticky_only_and_serializes_no_check_keys() {
    let gh = MockGitHub::start().await;
    mount_pulls_open(&gh).await;
    mount_sticky_create(&gh, 99).await;
    let (client, cfg) = mock_client(&gh);
    let (store, _dir, _blob) = happy_seed("a15");
    let ctx = LaneContext::disabled_for_tests();
    let outcome =
        caduceus::review::finalize_review(&client, &cfg, &store, &due(1, SHA), now(), &ctx)
            .await
            .expect("finalize ok");
    assert_eq!(outcome, FinalizeOutcome::Published);
    assert!(requests_to(&gh, "check-runs").is_empty());
    let json = serde_json::to_string(&load_state(&store)).expect("state serializes");
    assert!(
        !json.contains("check_state") && !json.contains("check_head_sha"),
        "flag-off rows keep the pre-A1a wire shape: {json}"
    );
}

#[tokio::test]
async fn w_a15b_flag_off_mid_flight_scan_sends_nothing() {
    let gh = MockGitHub::start().await;
    let (client, cfg) = mock_client(&gh);
    let blob = blob_v3(Some(review_v3(vec![])), meta());
    let (store, _dir) = published_seed(
        "a15b",
        &intent_fields(CheckState::Running, Some(7)),
        &blob,
        SHA,
    );
    let ctx = LaneContext::disabled_for_tests();
    run_due_check_lane_pass(&client, &cfg, &store, now(), &ctx).await;
    assert!(
        gh.received_requests().is_empty(),
        "gated-off scan sends zero requests (sweep owns Running rows)"
    );
    assert_eq!(
        check_fields_of(&load_state(&store)).check_state,
        CheckState::Running,
        "no resume-complete under gates off"
    );
}

#[tokio::test]
async fn w_a16_static_auth_resolves_disabled_and_stays_sticky_only() {
    let gh = MockGitHub::start().await;
    mount_pulls_open(&gh).await;
    mount_sticky_create(&gh, 99).await;
    let (client, cfg) = mock_client(&gh);
    assert!(cfg.github_app.is_none(), "wiremock cfg has no App block");
    let ctx = resolve_lane_context(&cfg, tokio_util::sync::CancellationToken::new());
    assert!(!ctx.gates_enabled(), "static auth disables the lane");
    let (store, _dir, _blob) = happy_seed("a16");
    let outcome =
        caduceus::review::finalize_review(&client, &cfg, &store, &due(1, SHA), now(), &ctx)
            .await
            .expect("finalize ok");
    assert_eq!(outcome, FinalizeOutcome::Published);
    assert!(requests_to(&gh, "check-runs").is_empty());
}

#[tokio::test]
async fn w_a18_rejected_complete_supersedes_zombie_in_same_pass() {
    let gh = MockGitHub::start().await;
    mount_pulls_open(&gh).await;
    mount_sticky_create(&gh, 99).await;
    mount_check_list(&gh, SHA, vec![]).await;
    mount_create(&gh, 201, check_run_json(7, SHA, "in_progress", None)).await;
    mount_get_run(&gh, 7, 200, check_run_json(7, SHA, "in_progress", None)).await;
    let patches = mount_seq(
        &gh,
        "PATCH",
        format!("/repos/{OWNER}/{REPO}/check-runs/7"),
        vec![
            ResponseTemplate::new(422)
                .set_body_json(serde_json::json!({ "message": "Validation Failed" })),
            ResponseTemplate::new(200).set_body_json(check_run_json(
                7,
                SHA,
                "completed",
                Some("neutral"),
            )),
        ],
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let (store, _dir, _blob) = happy_seed("a18");
    let ctx = LaneContext::enabled_for_tests();
    let outcome =
        caduceus::review::finalize_review(&client, &cfg, &store, &due(1, SHA), now(), &ctx)
            .await
            .expect("finalize ok");
    assert_eq!(outcome, FinalizeOutcome::Published);
    assert_eq!(patches.hits(), 2, "derived PATCH then supersede fallback");
    let fields = check_fields_of(&load_state(&store));
    assert_eq!(fields.check_state, CheckState::Superseded);
    assert_eq!(fields.check_conclusion, Some(CheckConclusion::Neutral));
}

#[tokio::test]
async fn w_a19_quota_403_is_retryable_not_forbidden() {
    let gh = MockGitHub::start().await;
    mount_pulls_open(&gh).await;
    mount_sticky_create(&gh, 99).await;
    mount_check_list(&gh, SHA, vec![]).await;
    gh.mount_with(|_server| {
        Mock::given(method("POST"))
            .and(path(format!("/repos/{OWNER}/{REPO}/check-runs")))
            .respond_with(
                ResponseTemplate::new(403)
                    .insert_header("x-ratelimit-remaining", "0")
                    .insert_header("x-ratelimit-limit", "5000")
                    .insert_header("retry-after", "30")
                    .set_body_json(serde_json::json!({
                        "message": "API rate limit exceeded"
                    })),
            )
    })
    .await;
    let (client, cfg) = mock_client(&gh);
    let (store, _dir, _blob) = happy_seed("a19");
    let ctx = LaneContext::enabled_for_tests();
    let outcome =
        caduceus::review::finalize_review(&client, &cfg, &store, &due(1, SHA), now(), &ctx)
            .await
            .expect("finalize ok");
    assert_eq!(outcome, FinalizeOutcome::Published);
    let fields = check_fields_of(&load_state(&store));
    assert_eq!(
        fields.check_state,
        CheckState::Queued,
        "quota 403 schedules a retry, never abandons (readout §4.11)"
    );
    assert_eq!(
        fields.check_last_error_class,
        Some(caduceus::review::CheckLaneErrorClass::Retryable)
    );
    assert_eq!(
        fields.check_next_attempt_at,
        Some(now() + Duration::seconds(30))
    );
}

#[tokio::test]
async fn w_a20_ambiguous_adopt_supersedes_extras_and_binds_newest() {
    let gh = MockGitHub::start().await;
    mount_pulls_open(&gh).await;
    // First list sees both live runs; after the extra is
    // supersede-completed the re-adopt list sees only the newest.
    let _lists = mount_seq(
        &gh,
        "GET",
        format!("/repos/{OWNER}/{REPO}/commits/{SHA}/check-runs"),
        vec![
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "total_count": 2,
                "check_runs": [
                    check_run_json(5, SHA, "in_progress", None),
                    check_run_json(6, SHA, "in_progress", None)
                ]
            })),
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "total_count": 1,
                "check_runs": [check_run_json(6, SHA, "in_progress", None)]
            })),
        ],
    )
    .await;
    mount_patch_run(
        &gh,
        5,
        200,
        check_run_json(5, SHA, "completed", Some("neutral")),
    )
    .await;
    mount_get_run(&gh, 6, 200, check_run_json(6, SHA, "in_progress", None)).await;
    mount_patch_run(
        &gh,
        6,
        200,
        check_run_json(6, SHA, "completed", Some("success")),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let blob = blob_v3(Some(review_v3(vec![])), meta());
    let (store, _dir) = published_seed("a20", &intent_fields(CheckState::Queued, None), &blob, SHA);
    let ctx = LaneContext::enabled_for_tests();
    run_due_check_lane_pass(&client, &cfg, &store, now(), &ctx).await;
    assert_eq!(
        count_requests(&gh, "POST", &format!("/repos/{OWNER}/{REPO}/check-runs")),
        0
    );
    let extra = patch_bodies(&gh, 5);
    assert_eq!(extra.len(), 1);
    assert_eq!(extra[0]["output"]["title"], "Superseded");
    let fields = check_fields_of(&load_state(&store));
    assert_eq!(fields.check_run_id, Some(6));
    assert_eq!(fields.check_state, CheckState::Completed);
}

fn completed_fields(conclusion: CheckConclusion) -> CheckFields {
    CheckFields {
        check_state: CheckState::Completed,
        check_head_sha: Some(SHA.to_string()),
        check_run_id: Some(7),
        check_review_generation: Some(1),
        check_conclusion: Some(conclusion),
        check_last_error: None,
        check_last_error_class: None,
        check_attempt_count: 0,
        check_next_attempt_at: None,
    }
}

#[tokio::test]
async fn w_d38_sweep_regression_supersedes_and_persists_locally() {
    let gh = MockGitHub::start().await;
    // PV-05: rerequest does not regress in practice (≥9s watch);
    // the sweep regression branch is the backstop for any cause.
    mount_get_run(&gh, 7, 200, check_run_json(7, SHA, "queued", None)).await;
    mount_patch_run(
        &gh,
        7,
        200,
        check_run_json(7, SHA, "completed", Some("neutral")),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let blob = blob_v3(Some(review_v3(vec![])), meta());
    let (store, _dir) = published_seed(
        "d38",
        &completed_fields(CheckConclusion::Success),
        &blob,
        SHA,
    );
    let ctx = LaneContext::enabled_for_tests();
    let stats = run_startup_check_sweep(&client, &cfg, &store, &ctx).await;
    assert_eq!(stats.regression_completed, 1);
    let bodies = patch_bodies(&gh, 7);
    assert_eq!(bodies.len(), 1);
    assert_eq!(bodies[0]["output"]["title"], "Superseded");
    let fields = check_fields_of(&load_state(&store));
    assert_eq!(fields.check_state, CheckState::Superseded);
    assert_eq!(fields.check_conclusion, Some(CheckConclusion::Neutral));
}

#[tokio::test]
async fn w_d39_sweep_completed_calm_is_noop() {
    let gh = MockGitHub::start().await;
    mount_get_run(
        &gh,
        7,
        200,
        check_run_json(7, SHA, "completed", Some("success")),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let blob = blob_v3(Some(review_v3(vec![])), meta());
    let (store, _dir) = published_seed(
        "d39",
        &completed_fields(CheckConclusion::Success),
        &blob,
        SHA,
    );
    let before = serde_json::to_string(&load_state(&store)).expect("serialize");
    let ctx = LaneContext::enabled_for_tests();
    let stats = run_startup_check_sweep(&client, &cfg, &store, &ctx).await;
    assert_eq!(stats, caduceus::review::check_lane::SweepStats::default());
    assert!(patch_bodies(&gh, 7).is_empty());
    let after = serde_json::to_string(&load_state(&store)).expect("serialize");
    assert_eq!(before, after, "row byte-equal after calm sweep");
}

#[tokio::test]
async fn w_d40_sweep_running_current_gen_sends_no_patch() {
    let gh = MockGitHub::start().await;
    mount_get_run(&gh, 7, 200, check_run_json(7, SHA, "in_progress", None)).await;
    let (client, cfg) = mock_client(&gh);
    let blob = blob_v3(Some(review_v3(vec![])), meta());
    let (store, _dir) = published_seed(
        "d40",
        &intent_fields(CheckState::Running, Some(7)),
        &blob,
        SHA,
    );
    let ctx = LaneContext::enabled_for_tests();
    let stats = run_startup_check_sweep(&client, &cfg, &store, &ctx).await;
    assert_eq!(stats.superseded_upstream, 0);
    assert!(
        patch_bodies(&gh, 7).is_empty(),
        "sweep only GETs current-gen Running (scan owns it)"
    );
}

#[tokio::test]
async fn w_d41_sweep_abandoned_zombie_superseded_once_local_stays() {
    let gh = MockGitHub::start().await;
    mount_get_run(&gh, 7, 200, check_run_json(7, SHA, "in_progress", None)).await;
    mount_patch_run(
        &gh,
        7,
        200,
        check_run_json(7, SHA, "completed", Some("neutral")),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let blob = blob_v3(Some(review_v3(vec![])), meta());
    let mut fields = intent_fields(CheckState::Abandoned, Some(7));
    fields.check_last_error_class = Some(caduceus::review::CheckLaneErrorClass::Retryable);
    let (store, _dir) = published_seed("d41", &fields, &blob, SHA);
    let ctx = LaneContext::enabled_for_tests();
    let stats = run_startup_check_sweep(&client, &cfg, &store, &ctx).await;
    assert_eq!(stats.zombie_cleared, 1);
    assert_eq!(patch_bodies(&gh, 7).len(), 1);
    assert_eq!(
        check_fields_of(&load_state(&store)).check_state,
        CheckState::Abandoned,
        "local stays Abandoned (diagnostics preserved)"
    );
}

#[tokio::test]
async fn w_d42_sweep_get_failure_leaves_row_untouched() {
    let gh = MockGitHub::start().await;
    mount_get_run(&gh, 7, 500, serde_json::json!({ "message": "boom" })).await;
    let (client, cfg) = mock_client(&gh);
    let blob = blob_v3(Some(review_v3(vec![])), meta());
    let (store, _dir) = published_seed(
        "d42",
        &completed_fields(CheckConclusion::Success),
        &blob,
        SHA,
    );
    let before = serde_json::to_string(&load_state(&store)).expect("serialize");
    let ctx = LaneContext::enabled_for_tests();
    let stats = run_startup_check_sweep(&client, &cfg, &store, &ctx).await;
    assert_eq!(stats.get_failures, 1);
    assert!(patch_bodies(&gh, 7).is_empty());
    let after = serde_json::to_string(&load_state(&store)).expect("serialize");
    assert_eq!(before, after);
}

#[tokio::test]
async fn w_d43_sweep_stale_generation_running_supersedes_http_only() {
    let gh = MockGitHub::start().await;
    mount_get_run(&gh, 7, 200, check_run_json(7, SHA, "in_progress", None)).await;
    mount_patch_run(
        &gh,
        7,
        200,
        check_run_json(7, SHA, "completed", Some("neutral")),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let blob = blob_v3(Some(review_v3(vec![])), meta());
    let mut state = base_state(2, PublicationState::Published);
    let stale = CheckFields {
        check_state: CheckState::Running,
        check_head_sha: Some(SHA.to_string()),
        check_run_id: Some(7),
        check_review_generation: Some(1),
        check_conclusion: None,
        check_last_error: None,
        check_last_error_class: None,
        check_attempt_count: 0,
        check_next_attempt_at: None,
    };
    stale.apply_to(&mut state);
    let (store, _dir) = seed_store("d43", &state, vec![history_row("run-2", 2, SHA, &blob)]);
    let before = check_fields_of(&load_state(&store));
    let ctx = LaneContext::enabled_for_tests();
    let stats = run_startup_check_sweep(&client, &cfg, &store, &ctx).await;
    assert_eq!(stats.superseded_upstream, 1);
    let bodies = patch_bodies(&gh, 7);
    assert_eq!(bodies.len(), 1);
    assert!(
        bodies[0]["output"]["summary"]
            .as_str()
            .expect("summary string")
            .contains(SHA),
        "successor sha named in supersede output: {bodies:?}"
    );
    assert_eq!(
        check_fields_of(&load_state(&store)),
        before,
        "stale-gen sweep is HTTP-only (no local persist)"
    );
}

#[tokio::test]
async fn w_d44_scan_recovers_validation_abandoned_zombie() {
    let gh = MockGitHub::start().await;
    mount_pulls_open(&gh).await;
    mount_get_run(&gh, 7, 200, check_run_json(7, SHA, "in_progress", None)).await;
    mount_patch_run(
        &gh,
        7,
        200,
        check_run_json(7, SHA, "completed", Some("neutral")),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let blob = blob_v3(Some(review_v3(vec![])), meta());
    let mut fields = intent_fields(CheckState::Abandoned, Some(7));
    fields.check_last_error_class = Some(caduceus::review::CheckLaneErrorClass::Validation);
    fields.check_last_error = Some("rejected complete".to_string());
    let (store, _dir) = published_seed("d44", &fields, &blob, SHA);
    let ctx = LaneContext::enabled_for_tests();
    run_due_check_lane_pass(&client, &cfg, &store, now(), &ctx).await;
    assert_eq!(
        patch_bodies(&gh, 7).len(),
        1,
        "scan supersede-completes the zombie"
    );
    assert_eq!(
        check_fields_of(&load_state(&store)).check_state,
        CheckState::Abandoned
    );
}

#[tokio::test]
async fn w_e43_multibyte_summary_respects_byte_cap_and_reserve() {
    let gh = MockGitHub::start().await;
    mount_pulls_open(&gh).await;
    mount_sticky_create(&gh, 99).await;
    mount_check_list(&gh, SHA, vec![]).await;
    mount_create(&gh, 201, check_run_json(7, SHA, "in_progress", None)).await;
    mount_get_run(&gh, 7, 200, check_run_json(7, SHA, "in_progress", None)).await;
    mount_patch_run(
        &gh,
        7,
        200,
        check_run_json(7, SHA, "completed", Some("neutral")),
    )
    .await;
    let (client, mut cfg) = mock_client(&gh);
    cfg.auto_review = Some(AutoReviewConfig {
        show_spend: true,
        checks_enabled: true,
        min_display_confidence: None,
        enabled: true,
        draft_pull_requests: false,
        rerun_command: "/caduceus review".to_string(),
        fork_policy: None,
        publication_mode: PublicationMode::Update,
        engine: caduceus::config::ReviewEngine::InProcess,
        require_ci_pass: true,
        cancel_if_merged: true,
        merge_poll_interval_seconds: 30,
        token_ceiling: 6_000_000,
        budget_preset: BudgetPreset::Recommended,
        limits: ExpertLimits::default(),
        usd_ceiling_micro: None,
        usd_rates: Default::default(),
        usd_rate_sources: Default::default(),
    });
    // Each finding body stays under the 16,384-byte blob limit;
    // ten multibyte bodies overflow the check summary cap.
    let huge_body = format!("{} {}", "é".repeat(4_000), "🔴".repeat(2_000));
    let findings: Vec<FindingV3> = (0..10)
        .map(|i| finding(Severity::Warning, &format!("huge {i}"), &huge_body))
        .collect();
    let blob = blob_v3(Some(review_v3(findings)), meta());
    let state = base_state(1, PublicationState::Pending);
    let (store, _dir) = seed_store("e43", &state, vec![history_row("run-1", 1, SHA, &blob)]);
    let ctx = LaneContext::enabled_for_tests();
    let outcome =
        caduceus::review::finalize_review(&client, &cfg, &store, &due(1, SHA), now(), &ctx)
            .await
            .expect("finalize ok");
    assert_eq!(outcome, FinalizeOutcome::Published);
    let bodies = patch_bodies(&gh, 7);
    assert_eq!(bodies.len(), 1);
    let summary = bodies[0]["output"]["summary"].as_str().expect("summary");
    let title = bodies[0]["output"]["title"].as_str().expect("title");
    assert!(
        summary.len() <= 65_535,
        "summary byte cap: {} bytes",
        summary.len()
    );
    assert!(
        summary.starts_with(title),
        "verdict line intact at summary head"
    );
    assert!(
        summary.contains("truncated"),
        "explicit truncation marker present"
    );
    assert!(title.chars().count() <= 255);
    assert_eq!(title, "Pass with warnings — 10 finding(s)");
}

#[tokio::test]
async fn w_e44_patch_shape_has_no_annotations_and_title_matches_fsm() {
    let gh = MockGitHub::start().await;
    mount_pulls_open(&gh).await;
    mount_sticky_create(&gh, 99).await;
    mount_check_list(&gh, SHA, vec![]).await;
    mount_create(&gh, 201, check_run_json(7, SHA, "in_progress", None)).await;
    mount_get_run(&gh, 7, 200, check_run_json(7, SHA, "in_progress", None)).await;
    mount_patch_run(
        &gh,
        7,
        200,
        check_run_json(7, SHA, "completed", Some("success")),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let (store, _dir, _blob) = happy_seed("e44");
    let ctx = LaneContext::enabled_for_tests();
    caduceus::review::finalize_review(&client, &cfg, &store, &due(1, SHA), now(), &ctx)
        .await
        .expect("finalize ok");
    let bodies = patch_bodies(&gh, 7);
    assert_eq!(bodies.len(), 1);
    let output = &bodies[0]["output"];
    assert!(
        output.get("annotations").is_none(),
        "no annotations key by construction: {output}"
    );
    let expected_title = caduceus::review::check_title_for(
        &CheckOutcome::PassClean { findings: 0 },
        &ConclusionMap::default(),
    );
    assert_eq!(output["title"], expected_title);
    let summary = output["summary"].as_str().expect("summary");
    assert_eq!(summary.lines().next(), Some(expected_title.as_str()));
}
