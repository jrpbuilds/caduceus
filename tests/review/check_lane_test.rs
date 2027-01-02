//! Check-lane wiring pins:
//! sticky-first isolation, adopt/create/complete execution,
//! fork + flag/static gates, zombie recovery, startup sweep,
//! and day-one render discipline. Harness mirrors
//! `finalizer_test.rs` (MockGitHub wiremock + temp ReviewStore).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use caduceus::config::{Config, PublicationMode, ReviewConfig};
use caduceus::github::check_run::CHECK_RUN_NAME;
use caduceus::github::{Client, HttpCache};
use caduceus::review::check_lane::{
    render_finding_lines, resolve_lane_context, run_due_check_lane_pass,
    run_lane_pass_after_sticky, run_startup_check_sweep, seed_check_context, LaneContext, LaneSeed,
};
use caduceus::review::sticky_comment::{render_sticky_comment, RenderInput};
use caduceus::review::{
    Category, CheckConclusion, CheckFields, CheckOutcome, CheckState, ConclusionMap, CoverageMeta,
    DueFinalization, Evidence, ExecutionStatus, FinalizeOutcome, Finding, PublicationState,
    RepositoryId, Review, ReviewResult, ReviewResultV1, ReviewState, ReviewV1, RunMeta, Severity,
    TokenUsage, Verdict, REVIEW_SCHEMA_VERSION, REVIEW_SCHEMA_VERSION_V1,
};
use caduceus::state::review::{ReviewHistoryRow, ReviewStore};
use chrono::{DateTime, Duration, TimeZone, Utc};
use wiremock::matchers::{method, path};
use wiremock::{Mock, Request, Respond, ResponseTemplate};

use crate::fixtures;
use crate::review_support;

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

fn meta_started(started_at: Option<DateTime<Utc>>) -> RunMeta {
    RunMeta {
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
    }
}

fn meta() -> RunMeta {
    meta_started(Some(now() - Duration::seconds(60)))
}

fn finding(severity: Severity, title: &str, body: &str) -> Finding {
    Finding {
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

fn review_v3(findings: Vec<Finding>) -> Review {
    let verdict = if findings.iter().any(|f| f.severity == Severity::Blocking) {
        Verdict::Fail
    } else {
        Verdict::Pass
    };
    Review {
        verdict,
        summary: "summary\n\n**Coverage:** 3 of 3 files examined (3 paths read) · **Lane stops:** none · **Verdict scope:** clean over the examined set".to_string(),
        findings,
    }
}

fn blob_v3(review: Option<Review>, meta: RunMeta) -> String {
    let status = if review.is_some() {
        ExecutionStatus::Success
    } else {
        ExecutionStatus::Failure
    };
    serde_json::to_string(&ReviewResult {
        schema_version: REVIEW_SCHEMA_VERSION,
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

/// Sequential responder that also captures request bodies
/// (`mount_with` mocks bypass MockGitHub's received tally).
#[derive(Clone)]
struct CaptureSeqResponder {
    queue: Arc<Mutex<VecDeque<ResponseTemplate>>>,
    last: Arc<Mutex<Option<ResponseTemplate>>>,
    bodies: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl CaptureSeqResponder {
    fn new(templates: Vec<ResponseTemplate>) -> Self {
        Self {
            queue: Arc::new(Mutex::new(templates.into_iter().collect())),
            last: Arc::new(Mutex::new(None)),
            bodies: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn captured_bodies(&self) -> Vec<serde_json::Value> {
        self.bodies
            .lock()
            .expect("bodies lock")
            .iter()
            .map(|b| serde_json::from_slice(b).expect("body is JSON"))
            .collect()
    }
}

impl Respond for CaptureSeqResponder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        self.bodies
            .lock()
            .expect("bodies lock")
            .push(request.body.clone());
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
/// happy-path arrangement most wiring pins vary from).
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
    let expected_body = render_sticky_comment(&RenderInput {
        review,
        meta: Some(&parsed.meta),
        reviewed_head_sha: SHA,
        current_head_sha: None,
        review_generation: 1,
        publication_mode: PublicationMode::Update,
        repo_full_name: Some(&repo_full),
        show_spend: false,
        min_display_confidence: None,
        is_fork: false,
        rerun_command: None,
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

/// Gen-3 successor arrangement: gen1 history at PRED_SHA, gen2 at
/// SHA, gen3 Pending at SHA2 with the reset (NeverStarted,
/// gen-bound) check fields an enqueue leaves behind.
fn successor_seed3(label: &str) -> (ReviewStore, std::path::PathBuf) {
    let blob = blob_v3(Some(review_v3(vec![])), meta());
    let mut state = base_state(3, PublicationState::Pending);
    CheckFields {
        check_review_generation: Some(3),
        ..Default::default()
    }
    .apply_to(&mut state);
    seed_store(
        label,
        &state,
        vec![
            history_row("run-1", 1, PRED_SHA, &blob),
            history_row("run-2", 2, SHA, &blob),
            history_row("run-3", 3, SHA2, &blob),
        ],
    )
}

#[tokio::test]
async fn w_a11c_every_predecessor_head_superseded_before_create() {
    let gh = MockGitHub::start().await;
    mount_pulls_open(&gh).await;
    mount_sticky_create(&gh, 99).await;
    mount_check_list(
        &gh,
        PRED_SHA,
        vec![check_run_json(5, PRED_SHA, "in_progress", None)],
    )
    .await;
    mount_check_list(&gh, SHA, vec![check_run_json(6, SHA, "in_progress", None)]).await;
    let patch5 = mount_seq(
        &gh,
        "PATCH",
        format!("/repos/{OWNER}/{REPO}/check-runs/5"),
        vec![ResponseTemplate::new(200).set_body_json(check_run_json(
            5,
            PRED_SHA,
            "completed",
            Some("neutral"),
        ))],
    )
    .await;
    let patch6 = mount_seq(
        &gh,
        "PATCH",
        format!("/repos/{OWNER}/{REPO}/check-runs/6"),
        vec![ResponseTemplate::new(200).set_body_json(check_run_json(
            6,
            SHA,
            "completed",
            Some("neutral"),
        ))],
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
    let (store, _dir) = successor_seed3("a11c");
    let ctx = LaneContext::enabled_for_tests();
    let outcome =
        caduceus::review::finalize_review(&client, &cfg, &store, &due(3, SHA2), now(), &ctx)
            .await
            .expect("finalize ok");
    assert_eq!(outcome, FinalizeOutcome::Published);
    assert_eq!(patch6.hits(), 1, "gen2 predecessor run superseded");
    assert_eq!(patch5.hits(), 1, "gen1 predecessor run superseded");
    assert_eq!(
        count_requests(&gh, "POST", &format!("/repos/{OWNER}/{REPO}/check-runs")),
        1,
        "successor create proceeds after every predecessor superseded"
    );
}

#[tokio::test]
async fn w_a11d_retryable_failure_on_any_predecessor_aborts_create() {
    let gh = MockGitHub::start().await;
    mount_pulls_open(&gh).await;
    mount_sticky_create(&gh, 99).await;
    mount_check_list(
        &gh,
        PRED_SHA,
        vec![check_run_json(5, PRED_SHA, "in_progress", None)],
    )
    .await;
    mount_check_list(&gh, SHA, vec![check_run_json(6, SHA, "in_progress", None)]).await;
    mount_patch_run(&gh, 5, 500, serde_json::json!({ "message": "boom" })).await;
    mount_patch_run(
        &gh,
        6,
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
    let (store, _dir) = successor_seed3("a11d");
    let ctx = LaneContext::enabled_for_tests();
    let outcome =
        caduceus::review::finalize_review(&client, &cfg, &store, &due(3, SHA2), now(), &ctx)
            .await
            .expect("finalize ok");
    assert_eq!(outcome, FinalizeOutcome::Published);
    assert_eq!(
        count_requests(&gh, "PATCH", &format!("/repos/{OWNER}/{REPO}/check-runs/5")),
        1,
        "gen1 predecessor supersede attempted"
    );
    assert_eq!(
        count_requests(&gh, "POST", &format!("/repos/{OWNER}/{REPO}/check-runs")),
        0,
        "retryable failure on any predecessor aborts successor create"
    );
}

fn count_check_list(gh: &MockGitHub, head_sha: &str) -> usize {
    count_requests(
        gh,
        "GET",
        &format!("/repos/{OWNER}/{REPO}/commits/{head_sha}/check-runs"),
    )
}

#[tokio::test]
async fn w_a11e_multi_head_predecessor_list_calls_are_exactly_one_per_head() {
    let gh = MockGitHub::start().await;
    mount_pulls_open(&gh).await;
    mount_sticky_create(&gh, 99).await;
    mount_check_list(
        &gh,
        PRED_SHA,
        vec![check_run_json(5, PRED_SHA, "in_progress", None)],
    )
    .await;
    mount_check_list(&gh, SHA, vec![check_run_json(6, SHA, "in_progress", None)]).await;
    mount_patch_run(
        &gh,
        5,
        200,
        check_run_json(5, PRED_SHA, "completed", Some("neutral")),
    )
    .await;
    mount_patch_run(
        &gh,
        6,
        200,
        check_run_json(6, SHA, "completed", Some("neutral")),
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
    let (store, _dir) = successor_seed3("a11e");
    let ctx = LaneContext::enabled_for_tests();
    let outcome =
        caduceus::review::finalize_review(&client, &cfg, &store, &due(3, SHA2), now(), &ctx)
            .await
            .expect("finalize ok");
    assert_eq!(outcome, FinalizeOutcome::Published);
    assert_eq!(
        count_check_list(&gh, PRED_SHA),
        1,
        "gen1 predecessor: exactly one list call"
    );
    assert_eq!(
        count_check_list(&gh, SHA),
        1,
        "gen2 predecessor: exactly one list call"
    );
    assert_eq!(
        count_check_list(&gh, SHA2),
        1,
        "successor adopt: exactly one list call"
    );
    assert_eq!(
        count_requests(&gh, "POST", &format!("/repos/{OWNER}/{REPO}/check-runs")),
        1
    );
}

fn pred_sha(index: usize) -> String {
    format!("{index:040x}")
}

#[tokio::test]
async fn w_a11f_predecessor_head_cap_truncates_and_creates_successor() {
    use caduceus::review::check_lane::MAX_PREDECESSOR_HEADS;

    let pred_count = MAX_PREDECESSOR_HEADS + 1;
    let gh = MockGitHub::start().await;
    mount_pulls_open(&gh).await;
    mount_sticky_create(&gh, 99).await;
    let mut heads = Vec::with_capacity(pred_count);
    for i in 1..=pred_count {
        let sha = pred_sha(i);
        mount_check_list(&gh, &sha, vec![]).await;
        heads.push(sha);
    }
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
    let blob = blob_v3(Some(review_v3(vec![])), meta());
    let generation = pred_count as u64 + 1;
    let mut state = base_state(generation, PublicationState::Pending);
    CheckFields {
        check_review_generation: Some(generation),
        ..Default::default()
    }
    .apply_to(&mut state);
    let mut rows = Vec::with_capacity(pred_count + 1);
    for (i, sha) in heads.iter().enumerate() {
        let gen = (i + 1) as u64;
        rows.push(history_row(&format!("run-{gen}"), gen, sha, &blob));
    }
    rows.push(history_row(
        &format!("run-{generation}"),
        generation,
        SHA2,
        &blob,
    ));
    let (store, _dir) = seed_store("a11f", &state, rows);
    let ctx = LaneContext::enabled_for_tests();
    let outcome = caduceus::review::finalize_review(
        &client,
        &cfg,
        &store,
        &due(generation, SHA2),
        now(),
        &ctx,
    )
    .await
    .expect("finalize ok");
    assert_eq!(outcome, FinalizeOutcome::Published);
    let listed: usize = heads.iter().map(|sha| count_check_list(&gh, sha)).sum();
    assert_eq!(
        listed, MAX_PREDECESSOR_HEADS,
        "predecessor list calls stop at the cap"
    );
    assert_eq!(
        count_check_list(&gh, &heads[0]),
        0,
        "oldest predecessor beyond the cap is not listed"
    );
    assert_eq!(
        count_requests(&gh, "POST", &format!("/repos/{OWNER}/{REPO}/check-runs")),
        1,
        "successor create proceeds after truncating predecessor heads to the cap"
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
    assert_eq!(
        fields.check_attempt_count, 0,
        "typed rate-limit waits do not consume MAX_ATTEMPTS"
    );
    assert_eq!(
        fields.check_next_attempt_at,
        Some(t0 + Duration::seconds(30))
    );

    // Before due: scan sends nothing.
    run_due_check_lane_pass(&client, &cfg, &store, t0 + Duration::seconds(29), &ctx).await;
    assert_eq!(posts.hits(), 1);
    assert_eq!(check_fields_of(&load_state(&store)).check_attempt_count, 0);

    run_due_check_lane_pass(&client, &cfg, &store, t0 + Duration::seconds(30), &ctx).await;
    let fields = check_fields_of(&load_state(&store));
    assert_eq!(fields.check_attempt_count, 0);
    assert_eq!(
        fields.check_next_attempt_at,
        Some(t0 + Duration::seconds(60))
    );

    run_due_check_lane_pass(&client, &cfg, &store, t0 + Duration::seconds(60), &ctx).await;
    let fields = check_fields_of(&load_state(&store));
    assert_eq!(fields.check_state, CheckState::Queued);
    assert_eq!(fields.check_attempt_count, 0);
    assert_eq!(
        fields.check_next_attempt_at,
        Some(t0 + Duration::seconds(90))
    );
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
async fn w_a14d_adopt_rebind_and_complete_clears_not_found_error() {
    // (1) 404 -> adopt replacement -> PATCH 200 -> Completed clears both error fields.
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
        "a14d-clean",
        &intent_fields(CheckState::Running, Some(7)),
        &blob,
        SHA,
    );
    let ctx = LaneContext::enabled_for_tests();
    run_due_check_lane_pass(&client, &cfg, &store, now(), &ctx).await;
    let fields = check_fields_of(&load_state(&store));
    assert_eq!(fields.check_run_id, Some(9));
    assert_eq!(fields.check_state, CheckState::Completed);
    assert_eq!(fields.check_last_error, None);
    assert_eq!(fields.check_last_error_class, None);

    // (2) 404 -> adopt replacement -> PATCH 500 Retryable replaces stale NotFound,
    // then retry GET 200 + PATCH 200 -> Completed clears both fields.
    let gh2 = MockGitHub::start().await;
    mount_pulls_open(&gh2).await;
    mount_get_run(&gh2, 7, 404, serde_json::json!({ "message": "Not Found" })).await;
    mount_get_run(&gh2, 9, 200, check_run_json(9, SHA, "in_progress", None)).await;
    mount_check_list(&gh2, SHA, vec![check_run_json(9, SHA, "in_progress", None)]).await;
    mount_seq(
        &gh2,
        "PATCH",
        format!("/repos/{OWNER}/{REPO}/check-runs/9"),
        vec![
            ResponseTemplate::new(500)
                .set_body_json(serde_json::json!({ "message": "Server Error" })),
            ResponseTemplate::new(200).set_body_json(check_run_json(
                9,
                SHA,
                "completed",
                Some("success"),
            )),
        ],
    )
    .await;
    let (client2, cfg2) = mock_client(&gh2);
    let (store2, _dir2) = published_seed(
        "a14d-retry",
        &intent_fields(CheckState::Running, Some(7)),
        &blob,
        SHA,
    );
    run_due_check_lane_pass(&client2, &cfg2, &store2, now(), &ctx).await;
    let mid = check_fields_of(&load_state(&store2));
    assert_eq!(mid.check_run_id, Some(9));
    assert_eq!(mid.check_state, CheckState::Running);
    assert_eq!(
        mid.check_last_error_class,
        Some(caduceus::review::CheckLaneErrorClass::Retryable)
    );
    assert!(mid.check_last_error.is_some());

    let retry_at = mid.check_next_attempt_at.expect("retry scheduled");
    run_due_check_lane_pass(&client2, &cfg2, &store2, retry_at, &ctx).await;
    let done = check_fields_of(&load_state(&store2));
    assert_eq!(done.check_run_id, Some(9));
    assert_eq!(done.check_state, CheckState::Completed);
    assert_eq!(done.check_last_error, None);
    assert_eq!(done.check_last_error_class, None);

    // (3) Stale error on Running -> terminal deadline clears both fields on persisted row.
    let gh3 = MockGitHub::start().await;
    mount_pulls_open(&gh3).await;
    mount_patch_run(
        &gh3,
        7,
        200,
        check_run_json(7, SHA, "completed", Some("timed_out")),
    )
    .await;
    let (client3, cfg3) = mock_client(&gh3);
    let stale_meta = meta_started(Some(now() - Duration::seconds(7200)));
    let stale_blob = blob_v3(Some(review_v3(vec![])), stale_meta);
    let mut stale_fields = intent_fields(CheckState::Running, Some(7));
    stale_fields.check_last_error = Some("check run not found on readback".to_string());
    stale_fields.check_last_error_class = Some(caduceus::review::CheckLaneErrorClass::NotFound);
    let (store3, _dir3) = published_seed("a14d-deadline", &stale_fields, &stale_blob, SHA);
    run_due_check_lane_pass(&client3, &cfg3, &store3, now(), &ctx).await;
    let timed_out = check_fields_of(&load_state(&store3));
    assert_eq!(timed_out.check_state, CheckState::Completed);
    assert_eq!(timed_out.check_conclusion, Some(CheckConclusion::TimedOut));
    assert_eq!(timed_out.check_last_error, None);
    assert_eq!(timed_out.check_last_error_class, None);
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
async fn w_a21_fork_poll_transient_failure_defers_without_superseding() {
    let gh = MockGitHub::start().await;
    gh.mount_status(
        "GET",
        &format!("/repos/{OWNER}/{REPO}/pulls/{PR}"),
        500,
        serde_json::json!({ "message": "boom" }),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let blob = blob_v3(Some(review_v3(vec![])), meta());
    let (store, _dir) = published_seed("a21", &intent_fields(CheckState::Queued, None), &blob, SHA);
    let ctx = LaneContext::enabled_for_tests();
    run_due_check_lane_pass(&client, &cfg, &store, now(), &ctx).await;
    assert!(
        requests_to(&gh, "check-runs").is_empty(),
        "transient fork-poll failure creates nothing upstream"
    );
    let fields = check_fields_of(&load_state(&store));
    assert_eq!(
        fields.check_state,
        CheckState::Queued,
        "row defers (stays Queued), never terminally superseded on a transient fault"
    );
    assert_eq!(
        fields.check_last_error_class,
        Some(caduceus::review::CheckLaneErrorClass::Retryable)
    );
    assert!(
        fields.check_next_attempt_at.is_some(),
        "retry debt persisted so the next pass spaces out"
    );
}

#[tokio::test]
async fn w_a22_gate_off_zombie_issues_no_http() {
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
    fields.check_last_error_class = Some(caduceus::review::CheckLaneErrorClass::Validation);
    fields.check_last_error = Some("rejected complete".to_string());
    let (store, _dir) = published_seed("a22", &fields, &blob, SHA);
    let ctx = LaneContext::disabled_for_tests();
    run_due_check_lane_pass(&client, &cfg, &store, now(), &ctx).await;
    assert!(
        gh.received_requests().is_empty(),
        "checks_enabled=false stays sticky-only: zombie recovery sends no HTTP"
    );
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
async fn sweep_retries_unsettled_supersede_then_skips_settled_row() {
    let gh = MockGitHub::start().await;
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
        &intent_fields(CheckState::Superseded, Some(7)),
        &blob,
        SHA,
    );
    let ctx = LaneContext::enabled_for_tests();
    let stats = run_startup_check_sweep(&client, &cfg, &store, &ctx).await;
    assert_eq!(stats.superseded_upstream, 1);
    let bodies = patch_bodies(&gh, 7);
    assert_eq!(bodies.len(), 1);
    assert_eq!(bodies[0]["output"]["title"], "Superseded");
    let fields = check_fields_of(&load_state(&store));
    assert_eq!(fields.check_state, CheckState::Superseded);
    assert_eq!(fields.check_conclusion, Some(CheckConclusion::Neutral));
    run_startup_check_sweep(&client, &cfg, &store, &ctx).await;
    assert_eq!(
        count_requests(&gh, "GET", &format!("/repos/{OWNER}/{REPO}/check-runs/7")),
        1
    );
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
    assert_eq!(
        count_requests(&gh, "GET", &format!("/repos/{OWNER}/{REPO}/check-runs/7")),
        0
    );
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
        &intent_fields(CheckState::Running, Some(7)),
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
    let state = base_state(2, PublicationState::Published);
    let (store, _dir) = seed_store("d43", &state, vec![history_row("run-2", 2, SHA, &blob)]);
    // Queue entry for the successor generation (enqueue bumps to
    // gen3 and resets the check lane; the stale binding is then
    // re-applied on top).
    store
        .enqueue_review(&caduceus::review::ReviewTarget {
            repository: repository(),
            pull_request: PR,
            head_sha: SHA.to_string(),
            base_sha: SHA2.to_string(),
            base_ref: "main".to_string(),
            merge_base: SHA2.to_string(),
        })
        .expect("enqueue successor");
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
    let mut state = load_state(&store);
    stale.apply_to(&mut state);
    store.save_review_state(&state).expect("save stale binding");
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
async fn w_d43b_sweep_stale_generation_names_current_head_as_successor() {
    // The stale binding's check_head_sha is the OLD head; the
    // supersede summary must name the CURRENT generation's head
    // (the queue target) as successor, not the stale run's own head.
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
    let state = base_state(1, PublicationState::Published);
    let (store, _dir) = seed_store("d43b", &state, vec![history_row("run-1", 1, SHA, &blob)]);
    // Admit gen2 at SHA2 (bumps generation, resets the check lane),
    // then re-apply the stale gen1 Running binding on top.
    store
        .enqueue_review(&caduceus::review::ReviewTarget {
            repository: repository(),
            pull_request: PR,
            head_sha: SHA2.to_string(),
            base_sha: SHA.to_string(),
            base_ref: "main".to_string(),
            merge_base: SHA.to_string(),
        })
        .expect("enqueue gen2");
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
    let mut state = load_state(&store);
    stale.apply_to(&mut state);
    store.save_review_state(&state).expect("save stale binding");
    let ctx = LaneContext::enabled_for_tests();
    let stats = run_startup_check_sweep(&client, &cfg, &store, &ctx).await;
    assert_eq!(stats.superseded_upstream, 1);
    let bodies = patch_bodies(&gh, 7);
    assert_eq!(bodies.len(), 1);
    let summary = bodies[0]["output"]["summary"]
        .as_str()
        .expect("summary string");
    assert!(
        summary.contains(SHA2),
        "successor is the current head: {summary}"
    );
    assert!(
        !summary.contains(&format!("Successor head SHA: {SHA}")),
        "stale run's own head must not be named successor: {summary}"
    );
}

#[tokio::test]
async fn w_d43c_sweep_stale_generation_without_queue_uses_orphan_wording() {
    // No queue entry for the current generation: successor lookup
    // misses and supersede-complete uses the orphan template.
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
    let state = base_state(2, PublicationState::Published);
    let (store, _dir) = seed_store("d43c", &state, vec![history_row("run-2", 2, SHA2, &blob)]);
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
    let mut state = load_state(&store);
    stale.apply_to(&mut state);
    store.save_review_state(&state).expect("save stale binding");
    let before = check_fields_of(&load_state(&store));
    let ctx = LaneContext::enabled_for_tests();
    let stats = run_startup_check_sweep(&client, &cfg, &store, &ctx).await;
    assert_eq!(stats.superseded_upstream, 1);
    let bodies = patch_bodies(&gh, 7);
    assert_eq!(bodies.len(), 1);
    let summary = bodies[0]["output"]["summary"]
        .as_str()
        .expect("summary string");
    assert_eq!(
        summary, "Superseded (no successor recorded; orphan sweep or operator action).",
        "orphan wording when no queue entry names a successor: {summary}"
    );
    assert!(
        !summary.contains("Successor head SHA:"),
        "no successor head named: {summary}"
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
async fn w_d45_scan_zombie_converges_and_leaves_due_set() {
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
    let (store, _dir) = published_seed("d45", &fields, &blob, SHA);
    let ctx = LaneContext::enabled_for_tests();
    run_due_check_lane_pass(&client, &cfg, &store, now(), &ctx).await;
    assert_eq!(patch_bodies(&gh, 7).len(), 1, "zombie supersede-competed");
    let converged = check_fields_of(&load_state(&store));
    assert_eq!(converged.check_state, CheckState::Abandoned);
    assert_eq!(converged.check_run_id, None, "recovery binding cleared");
    assert_eq!(
        converged.check_last_error_class, None,
        "error class cleared: row leaves the zombie due arm"
    );
    let before = gh.received_requests().len();
    run_due_check_lane_pass(&client, &cfg, &store, now() + Duration::seconds(600), &ctx).await;
    assert_eq!(
        gh.received_requests().len(),
        before,
        "converged zombie is never re-polled"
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
    enable_spend(&mut cfg);
    // Each finding body stays under the 16,384-byte blob limit;
    // ten multibyte bodies overflow the check summary cap.
    let huge_body = format!("{} {}", "é".repeat(4_000), "🔴".repeat(2_000));
    let findings: Vec<Finding> = (0..10)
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

// ---------------------------------------------------------------------------
// Shared spend footer pins in the check summary.
// ---------------------------------------------------------------------------

const TRUNC_MARKER: &str = "\n\n… (findings truncated to fit the check output cap)";
const SUMMARY_CAP: usize = 65_535;
const ONE_WARNING_TITLE: &str = "Pass with warnings — 1 finding(s)";
const SIZED_TITLE: &str = "Pass with warnings — 5 finding(s)";
const REVIEW_V3_CONTEXT: &str = "**Coverage:** 3 of 3 files examined (3 paths read) · **Lane stops:** none · **Verdict scope:** clean over the examined set";

fn summary_with_context(title: impl AsRef<str>, rest: &str) -> String {
    let title = title.as_ref();
    if rest.is_empty() {
        format!("{title}\n\n{REVIEW_V3_CONTEXT}")
    } else {
        format!("{title}\n\n{REVIEW_V3_CONTEXT}\n\n{rest}")
    }
}

fn enable_spend(cfg: &mut Config) {
    cfg.review = Some(ReviewConfig {
        show_spend: true,
        ..review_support::in_process_with_ci()
    });
}

fn lane_stage_usage(prompt: u64, completion: u64, total: u64, cache_read: u64) -> TokenUsage {
    TokenUsage {
        prompt_tokens: Some(prompt),
        completion_tokens: Some(completion),
        total_tokens: Some(total),
        cache_read: Some(cache_read),
        legs_complete: false,
        ..Default::default()
    }
}

fn full_meta() -> RunMeta {
    let mut m = meta();
    m.verifier_model = Some("verifier-model/2".to_string());
    m.synth_model = Some("synth-model:3".to_string());
    m.finder_usage = Some(lane_stage_usage(1_000, 500, 1_500, 200));
    m.verifier_usage = Some(lane_stage_usage(2_000, 700, 2_700, 300));
    m.synth_usage = Some(lane_stage_usage(3_000, 900, 3_900, 400));
    m.finder_usd_micro = Some(120_000);
    m.verifier_usd_micro = Some(240_000);
    m.synth_usd_micro = Some(360_000);
    m.usd_ceiling_micro = 1_000_000;
    m.usd_pooled_micro = 720_000;
    m.usd_upstream_micro = 10_000;
    m.usd_computed_micro = 20_000;
    m.usd_estimated_micro = 30_000;
    m.counted_face_tokens = Some(8_100);
    m.cached_read_tokens = 900;
    m.tool_calls = 17;
    m
}

fn spend_block(meta: &RunMeta) -> String {
    caduceus::review::render_spend_block(meta)
}

fn one_warning_review(body: &str) -> Review {
    review_v3(vec![finding(Severity::Warning, "sized finding", body)])
}

async fn finalize_happy(
    label: &str,
    blob: String,
    spend: bool,
    patch_conclusion: Option<&str>,
) -> (MockGitHub, ReviewStore, std::path::PathBuf, FinalizeOutcome) {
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
        check_run_json(7, SHA, "completed", patch_conclusion),
    )
    .await;
    let (client, mut cfg) = mock_client(&gh);
    if spend {
        enable_spend(&mut cfg);
    }
    let state = base_state(1, PublicationState::Pending);
    let (store, dir) = seed_store(label, &state, vec![history_row("run-1", 1, SHA, &blob)]);
    let ctx = LaneContext::enabled_for_tests();
    let outcome =
        caduceus::review::finalize_review(&client, &cfg, &store, &due(1, SHA), now(), &ctx)
            .await
            .expect("finalize ok");
    (gh, store, dir, outcome)
}

fn sticky_body(gh: &MockGitHub) -> String {
    let req = gh
        .received_requests()
        .into_iter()
        .find(|r| r.method.as_str() == "POST" && r.url.path().contains("/issues/42/comments"))
        .expect("sticky request");
    request_body(&req)["body"]
        .as_str()
        .expect("sticky body")
        .to_string()
}

fn patch_summary(gh: &MockGitHub, run_id: u64) -> (String, String) {
    let bodies = patch_bodies(gh, run_id);
    assert_eq!(bodies.len(), 1, "exactly one complete PATCH");
    (
        bodies[0]["output"]["title"]
            .as_str()
            .expect("title")
            .to_string(),
        bodies[0]["output"]["summary"]
            .as_str()
            .expect("summary")
            .to_string(),
    )
}

/// Five-finding review whose bodies split `body` across
/// findings under the 16,384-byte per-finding blob limit the v3
/// validator enforces (a single finding cannot reach the cap).
fn sized_review(body: &str) -> Review {
    let mut chunks: Vec<String> = vec![String::new(); 5];
    let mut slot = 0;
    for ch in body.chars() {
        if chunks[slot].len() + ch.len_utf8() > 16_000 {
            slot += 1;
        }
        chunks[slot].push(ch);
    }
    review_v3(
        chunks
            .into_iter()
            .enumerate()
            .map(|(i, chunk)| finding(Severity::Warning, &format!("sized finding {i}"), &chunk))
            .collect(),
    )
}

/// Total finding-body byte count that makes the five-finding
/// summary exactly `SUMMARY_CAP` bytes (blocks are linear in
/// body length for plain padding text).
fn sized_body_len_needed(meta: &RunMeta, title: &str) -> usize {
    let base = render_finding_lines(&sized_review("")).join("\n\n").len();
    SUMMARY_CAP - title.len() - 2 - REVIEW_V3_CONTEXT.len() - 2 - 2 - spend_block(meta).len() - base
}

#[tokio::test]
async fn w_f_b1_happy_path_summary_carries_spend_footer() {
    let meta = full_meta();
    let review = one_warning_review("broken thing");
    let joined = render_finding_lines(&review).join("\n\n");
    let blob = blob_v3(Some(review), meta.clone());
    let blob_keep = blob.clone();
    let (gh, store, _dir, outcome) = finalize_happy("fb1", blob, true, Some("neutral")).await;
    assert_eq!(outcome, FinalizeOutcome::Published);
    let (title, summary) = patch_summary(&gh, 7);
    assert_eq!(title, ONE_WARNING_TITLE);
    let footer = spend_block(&meta);
    assert_eq!(
        summary,
        summary_with_context(title, &format!("{joined}\n\n{footer}"))
    );
    let parsed = caduceus::review::parse_review_result_any(&blob_keep).expect("blob parses");
    let parsed_review = parsed.review.as_ref().expect("review present");
    let repo_full = format!("{OWNER}/{REPO}");
    let expected_sticky = render_sticky_comment(&RenderInput {
        review: parsed_review,
        meta: Some(&parsed.meta),
        reviewed_head_sha: SHA,
        current_head_sha: None,
        review_generation: 1,
        publication_mode: PublicationMode::Update,
        repo_full_name: Some(&repo_full),
        show_spend: true,
        min_display_confidence: None,
        is_fork: false,
        rerun_command: Some("/caduceus review"),
    });
    assert_eq!(sticky_body(&gh), expected_sticky);
    let log = gh.received_requests();
    let sticky_pos = log
        .iter()
        .position(|r| r.method.as_str() == "POST" && r.url.path().contains("/issues/42/comments"))
        .expect("sticky request");
    let patch_pos = log
        .iter()
        .position(|r| r.method.as_str() == "PATCH" && r.url.path().contains("/check-runs/7"))
        .expect("patch request");
    assert!(
        sticky_pos < patch_pos,
        "sticky publishes before check PATCH"
    );
    assert_eq!(
        check_fields_of(&load_state(&store)).check_state,
        CheckState::Completed
    );
}

#[tokio::test]
async fn w_f_b2_spend_off_summary_matches_day_one() {
    let meta = full_meta();
    let review = one_warning_review("broken thing");
    let joined = render_finding_lines(&review).join("\n\n");
    let blob = blob_v3(Some(review), meta);
    let (gh, _store, _dir, outcome) = finalize_happy("fb2", blob, false, Some("neutral")).await;
    assert_eq!(outcome, FinalizeOutcome::Published);
    let (title, summary) = patch_summary(&gh, 7);
    assert_eq!(title, ONE_WARNING_TITLE);
    assert_eq!(summary, summary_with_context(title, &joined));
    assert!(
        !summary.contains("Spend & tokens"),
        "day-one shape: {summary}"
    );
    let sticky = sticky_body(&gh);
    assert!(
        !sticky.contains("Spend & tokens"),
        "spend off sticky: {sticky}"
    );
    assert!(
        sticky.contains("`caduceus-engine-1`"),
        "provenance: {sticky}"
    );
}

#[tokio::test]
async fn w_f_b3_execution_error_and_v1_blob_footers() {
    // Execution-error seed: meta in the blob, footer None.
    let blob = blob_v3(None, full_meta());
    let (gh, _store, _dir, outcome) = finalize_happy("fb3a", blob, true, Some("failure")).await;
    assert_eq!(outcome, FinalizeOutcome::NoState);
    let (title, summary) = patch_summary(&gh, 7);
    assert_eq!(title, "Error — review did not complete");
    assert_eq!(summary, title, "title-only summary, zero footer bytes");

    // Canonical v1 blobs migrate in memory at finalize (peek routes
    // schema 1 to the v3 arm), so the migrated meta seeds the same
    // footer the sticky renders — parity, with every leg absent.
    let v1_blob = serde_json::to_string(&ReviewResultV1 {
        schema_version: REVIEW_SCHEMA_VERSION_V1,
        status: ExecutionStatus::Success,
        review: Some(ReviewV1 {
            verdict: Verdict::Pass,
            summary: "looks good".to_string(),
            findings: vec![],
        }),
    })
    .expect("v1 blob serializes");
    let migrated_meta = caduceus::review::parse_review_result_any(&v1_blob)
        .expect("v1 parses")
        .meta;
    let (gh, _store, _dir, outcome) = finalize_happy("fb3b", v1_blob, true, Some("success")).await;
    assert_eq!(outcome, FinalizeOutcome::Published);
    let (title, summary) = patch_summary(&gh, 7);
    assert_eq!(title, "Pass — 0 findings");
    assert_eq!(
        summary,
        format!("{title}\n\n{}", spend_block(&migrated_meta)),
        "migrated footer matches sticky spend block"
    );
}

#[tokio::test]
async fn w_f_b4_voice_gate_safe_footer_model_ids() {
    let mut meta = full_meta();
    meta.finder_model = Some("org/finder-v1.2:fast".to_string());
    meta.verifier_model = Some("verifier.model-2:x".to_string());
    meta.synth_model = Some("synth-model_3".to_string());
    let blob = blob_v3(Some(one_warning_review("broken thing")), meta.clone());
    let (gh, store, _dir, _outcome) = finalize_happy("fb4", blob, true, Some("neutral")).await;
    let (_title, summary) = patch_summary(&gh, 7);
    assert!(
        summary.ends_with(&spend_block(&meta)),
        "footer verbatim past pre-HTTP validation: {summary}"
    );
    assert_eq!(
        check_fields_of(&load_state(&store)).check_state,
        CheckState::Completed
    );
}

#[tokio::test]
async fn w_f_b5_meta_fuzz_shapes_no_panic() {
    let mut meta = full_meta();
    // Absent models, not empty strings: the v3 blob validator
    // rejects empty model stamps at seed time.
    meta.finder_model = None;
    meta.verifier_model = None;
    meta.synth_model = None;
    meta.finder_usage = None;
    meta.verifier_usage = None;
    meta.synth_usage = None;
    meta.usage = None;
    meta.finder_usd_micro = None;
    meta.verifier_usd_micro = None;
    meta.synth_usd_micro = None;
    meta.usd_ceiling_micro = 0;
    meta.usd_pooled_micro = 0;
    meta.usd_upstream_micro = 0;
    meta.usd_computed_micro = 0;
    meta.usd_estimated_micro = 0;
    meta.counted_face_tokens = None;
    meta.cached_read_tokens = 0;
    meta.tool_calls = u32::MAX;
    let blob = blob_v3(Some(review_v3(vec![])), meta.clone());
    let (gh, store, _dir, _outcome) = finalize_happy("fb5", blob, true, Some("success")).await;
    let (title, summary) = patch_summary(&gh, 7);
    assert_eq!(summary, summary_with_context(title, &spend_block(&meta)));
    assert!(
        summary.contains("| Finder | - | - | - |"),
        "absent legs: {summary}"
    );
    assert!(summary.len() <= SUMMARY_CAP);
    assert_eq!(
        check_fields_of(&load_state(&store)).check_state,
        CheckState::Completed
    );
}

#[tokio::test]
async fn w_f_b6_deadline_and_cancel_carry_footer() {
    // Deadline from queued (finalize path, uniform footer).
    let mut stale = full_meta();
    stale.started_at = Some(now() - Duration::seconds(7_200));
    let footer = spend_block(&stale);
    let blob = blob_v3(Some(review_v3(vec![])), stale);
    let (gh, _store, _dir, _outcome) = finalize_happy("fb6a", blob, true, Some("timed_out")).await;
    let (title, summary) = patch_summary(&gh, 7);
    assert_eq!(title, "Timed out");
    assert_eq!(summary, summary_with_context("Timed out", &footer));

    // Operator-cancel from running (scan path, uniform footer).
    let gh = MockGitHub::start().await;
    mount_pulls_open(&gh).await;
    mount_patch_run(
        &gh,
        7,
        200,
        check_run_json(7, SHA, "completed", Some("cancelled")),
    )
    .await;
    let (client, mut cfg) = mock_client(&gh);
    enable_spend(&mut cfg);
    let meta = full_meta();
    let footer = spend_block(&meta);
    let blob = blob_v3(Some(review_v3(vec![])), meta);
    let (store, _dir) = published_seed(
        "fb6b",
        &intent_fields(CheckState::Running, Some(7)),
        &blob,
        SHA,
    );
    let token = tokio_util::sync::CancellationToken::new();
    token.cancel();
    let ctx = LaneContext::enabled_for_tests_with_token(token);
    run_due_check_lane_pass(&client, &cfg, &store, now(), &ctx).await;
    let (title, summary) = patch_summary(&gh, 7);
    assert_eq!(title, "Cancelled");
    assert_eq!(summary, summary_with_context("Cancelled", &footer));
}

#[tokio::test]
async fn w_f_c1_exact_fit_boundary() {
    let meta = full_meta();
    let footer = spend_block(&meta);
    let pad = sized_body_len_needed(&meta, SIZED_TITLE);
    let review = sized_review(&"x".repeat(pad));
    let joined = render_finding_lines(&review).join("\n\n");
    let blob = blob_v3(Some(review), meta);
    let (gh, _store, _dir, _outcome) = finalize_happy("fc1", blob, true, Some("neutral")).await;
    let (title, summary) = patch_summary(&gh, 7);
    assert_eq!(title, SIZED_TITLE);
    assert_eq!(summary.len(), SUMMARY_CAP, "exact fit accepted as-is");
    assert_eq!(
        summary,
        summary_with_context(title, &format!("{joined}\n\n{footer}"))
    );
    assert!(
        !summary.contains("findings truncated"),
        "no marker at exact fit"
    );
}

#[tokio::test]
async fn w_f_c2_one_byte_over_truncates_findings_only() {
    let meta = full_meta();
    let footer = spend_block(&meta);
    let pad = sized_body_len_needed(&meta, SIZED_TITLE);
    let body = "x".repeat(pad + 1);
    let review = sized_review(&body);
    let joined = render_finding_lines(&review).join("\n\n");
    let blob = blob_v3(Some(review), meta);
    let (gh, _store, _dir, _outcome) = finalize_happy("fc2", blob, true, Some("neutral")).await;
    let (title, summary) = patch_summary(&gh, 7);
    assert_eq!(title, SIZED_TITLE);
    let keep = SUMMARY_CAP
        - title.len()
        - 2
        - REVIEW_V3_CONTEXT.len()
        - 2
        - (2 + footer.len())
        - TRUNC_MARKER.len();
    assert_eq!(
        summary,
        format!(
            "{title}\n\n{REVIEW_V3_CONTEXT}\n\n{}{TRUNC_MARKER}\n\n{footer}",
            &joined[..keep]
        ),
        "overage taken from findings tail only, footer byte-identical"
    );
    assert_eq!(summary.len(), SUMMARY_CAP);
}

#[tokio::test]
async fn w_f_c3_multibyte_units_at_boundary() {
    let meta = full_meta();
    let footer = spend_block(&meta);
    let needed = sized_body_len_needed(&meta, SIZED_TITLE);

    // Exact fit in 2-byte units.
    let body_e = format!("{}{}", "x".repeat(needed % 2), "é".repeat(needed / 2));
    assert_eq!(body_e.len(), needed);
    let blob = blob_v3(Some(sized_review(&body_e)), meta.clone());
    let (gh, _store, _dir, _outcome) = finalize_happy("fc3a", blob, true, Some("neutral")).await;
    let (_title, summary) = patch_summary(&gh, 7);
    assert_eq!(summary.len(), SUMMARY_CAP, "é exact fit");
    assert!(!summary.contains("findings truncated"));
    assert!(summary.ends_with(&footer));

    // Exact fit in 4-byte units, then one byte over.
    let body_r = format!("{}{}", "x".repeat(needed % 4), "🔴".repeat(needed / 4));
    assert_eq!(body_r.len(), needed);
    let body_over = format!("{body_r}x");
    let review = sized_review(&body_over);
    let joined = render_finding_lines(&review).join("\n\n");
    let blob = blob_v3(Some(review), meta);
    let (gh, _store, _dir, _outcome) = finalize_happy("fc3b", blob, true, Some("neutral")).await;
    let (title, summary) = patch_summary(&gh, 7);
    assert!(summary.len() <= SUMMARY_CAP, "🔴 over case within cap");
    let mut keep = SUMMARY_CAP
        - title.len()
        - 2
        - REVIEW_V3_CONTEXT.len()
        - 2
        - (2 + footer.len())
        - TRUNC_MARKER.len();
    while keep > 0 && !joined.is_char_boundary(keep) {
        keep -= 1;
    }
    assert_eq!(
        summary,
        format!(
            "{title}\n\n{REVIEW_V3_CONTEXT}\n\n{kept}{TRUNC_MARKER}\n\n{footer}",
            kept = &joined[..keep]
        ),
        "no char-boundary split, footer intact"
    );
}

#[tokio::test]
async fn w_f_c4_findings_wholly_displaced_by_footer() {
    // Footer sized to leave a zero findings budget beside title +
    // marker (the only case where the summary is exactly
    // title + marker + footer); every model byte counts once.
    // Synthetic seed: the blob validator caps model stamps at
    // 128 bytes, so a cap-sized footer cannot arrive via a
    // persisted row today — the hand-built seed drives the lane
    // pass directly.
    let mut synthetic = full_meta();
    let mut base_meta = synthetic.clone();
    base_meta.finder_model = Some(String::new());
    base_meta.verifier_model = Some(String::new());
    base_meta.synth_model = Some(String::new());
    let base_len = spend_block(&base_meta).len();
    let target_len = SUMMARY_CAP - ONE_WARNING_TITLE.len() - TRUNC_MARKER.len() - 2;
    let model_bytes = target_len - base_len;
    let finder_len = model_bytes / 3;
    let synth_len = model_bytes - 2 * finder_len;
    synthetic.finder_model = Some("x".repeat(finder_len));
    synthetic.verifier_model = Some("y".repeat(finder_len));
    synthetic.synth_model = Some("z".repeat(synth_len));
    let footer = spend_block(&synthetic);
    assert_eq!(footer.len(), target_len, "tuned footer length");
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
    let (store, _dir) = published_seed(
        "fc4",
        &intent_fields(CheckState::Running, Some(7)),
        &blob,
        SHA,
    );
    let seed = LaneSeed {
        derived: Some((CheckOutcome::PassWarnings { findings: 1 }, false)),
        started_at: None,
        finished_at: None,
        finding_lines: render_finding_lines(&one_warning_review("small body")),
        spend_footer: Some(footer.clone()),
        context_block: None,
    };
    let ctx = LaneContext::enabled_for_tests();
    run_lane_pass_after_sticky(
        &client,
        &cfg,
        &store,
        &repository(),
        PR,
        SHA,
        1,
        &seed,
        &ctx,
        now(),
        false,
    )
    .await;
    let (title, summary) = patch_summary(&gh, 7);
    assert_eq!(title, ONE_WARNING_TITLE);
    assert_eq!(summary, format!("{title}{TRUNC_MARKER}\n\n{footer}"));
    assert_eq!(summary.len(), SUMMARY_CAP);
    assert!(
        !summary.contains("small body"),
        "zero finding bytes survive"
    );
    assert!(
        !summary.contains("sized finding"),
        "zero finding bytes survive"
    );
}

#[tokio::test]
async fn w_f_c5_zero_findings_with_footer() {
    let meta = full_meta();
    let blob = blob_v3(Some(review_v3(vec![])), meta.clone());
    let (gh, _store, _dir, _outcome) = finalize_happy("fc5", blob, true, Some("success")).await;
    let (title, summary) = patch_summary(&gh, 7);
    assert_eq!(title, "Pass — 0 findings");
    assert_eq!(summary, summary_with_context(title, &spend_block(&meta)));
    assert!(!summary.contains("findings truncated"));
}

#[tokio::test]
async fn w_f_c6_pathological_footer_dropped_whole() {
    // Synthetic seed: an oversized model stamp makes
    // the rendered footer alone exceed the summary budget.
    let mut synthetic = full_meta();
    synthetic.finder_model = Some("x".repeat(70_000));
    let footer = spend_block(&synthetic);
    let huge_body = format!("{} {}", "é".repeat(4_000), "🔴".repeat(2_000));
    let findings: Vec<Finding> = (0..10)
        .map(|i| finding(Severity::Warning, &format!("huge {i}"), &huge_body))
        .collect();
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
    let (store, _dir) = published_seed(
        "fc6",
        &intent_fields(CheckState::Running, Some(7)),
        &blob,
        SHA,
    );
    let seed = LaneSeed {
        derived: Some((CheckOutcome::PassWarnings { findings: 10 }, false)),
        started_at: None,
        finished_at: None,
        finding_lines: render_finding_lines(&review_v3(findings)),
        spend_footer: Some(footer),
        context_block: None,
    };
    let ctx = LaneContext::enabled_for_tests();
    run_lane_pass_after_sticky(
        &client,
        &cfg,
        &store,
        &repository(),
        PR,
        SHA,
        1,
        &seed,
        &ctx,
        now(),
        false,
    )
    .await;
    let (title, summary) = patch_summary(&gh, 7);
    assert_eq!(title, "Pass with warnings — 10 finding(s)");
    assert!(!summary.contains("Spend & tokens"), "footer dropped whole");
    assert!(!summary.contains("| Stage |"), "no partial footer table");
    assert!(summary.contains(TRUNC_MARKER), "marker preserved");
    assert!(summary.ends_with("check output cap)"), "ends at marker");
    assert!(summary.len() <= SUMMARY_CAP);
    assert_eq!(
        check_fields_of(&load_state(&store)).check_state,
        CheckState::Completed
    );
}

#[tokio::test]
async fn w_f_d1_checks_off_sticky_keeps_spend() {
    let gh = MockGitHub::start().await;
    mount_pulls_open(&gh).await;
    mount_sticky_create(&gh, 99).await;
    let (client, mut cfg) = mock_client(&gh);
    enable_spend(&mut cfg);
    cfg.review.as_mut().expect("spend cfg").checks_enabled = false;
    let meta = full_meta();
    let blob = blob_v3(Some(review_v3(vec![])), meta.clone());
    let state = base_state(1, PublicationState::Pending);
    let (store, _dir) = seed_store("fd1", &state, vec![history_row("run-1", 1, SHA, &blob)]);
    let ctx = resolve_lane_context(&cfg, tokio_util::sync::CancellationToken::new());
    assert!(!ctx.gates_enabled(), "checks_enabled=false disables lane");
    let outcome =
        caduceus::review::finalize_review(&client, &cfg, &store, &due(1, SHA), now(), &ctx)
            .await
            .expect("finalize ok");
    assert_eq!(outcome, FinalizeOutcome::Published);
    assert!(requests_to(&gh, "check-runs").is_empty(), "zero check HTTP");
    let sticky = sticky_body(&gh);
    let block = spend_block(&meta);
    let table_and_summary = block
        .strip_prefix("### 💰 Spend & tokens\n\n")
        .expect("spend heading prefix");
    assert!(
        sticky.contains("<summary>Spend & tokens") && sticky.contains(table_and_summary),
        "sticky surface independent: spend drawer present:\n{sticky}"
    );
}

#[tokio::test]
async fn w_f_d2_fork_and_static_auth_never_reach_footer() {
    // Fork subcase: sticky publishes, lane never reached.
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
    let (client, mut cfg) = mock_client(&gh);
    enable_spend(&mut cfg);
    let meta = full_meta();
    let blob = blob_v3(Some(review_v3(vec![])), meta.clone());
    let state = base_state(1, PublicationState::Pending);
    let (store, _dir) = seed_store("fd2a", &state, vec![history_row("run-1", 1, SHA, &blob)]);
    let ctx = LaneContext::enabled_for_tests();
    let outcome =
        caduceus::review::finalize_review(&client, &cfg, &store, &due(1, SHA), now(), &ctx)
            .await
            .expect("finalize ok");
    assert_eq!(outcome, FinalizeOutcome::Published);
    assert!(
        requests_to(&gh, "check-runs").is_empty(),
        "zero fork check HTTP"
    );
    assert!(
        sticky_body(&gh).contains("Spend & tokens"),
        "sticky unaffected"
    );

    // Static-auth subcase: resolved context disables the lane.
    let gh = MockGitHub::start().await;
    mount_pulls_open(&gh).await;
    mount_sticky_create(&gh, 99).await;
    let (client, mut cfg) = mock_client(&gh);
    enable_spend(&mut cfg);
    let blob = blob_v3(Some(review_v3(vec![])), meta);
    let (store, _dir) = seed_store("fd2b", &state, vec![history_row("run-1", 1, SHA, &blob)]);
    let ctx = resolve_lane_context(&cfg, tokio_util::sync::CancellationToken::new());
    assert!(!ctx.gates_enabled(), "static auth disables lane");
    let outcome =
        caduceus::review::finalize_review(&client, &cfg, &store, &due(1, SHA), now(), &ctx)
            .await
            .expect("finalize ok");
    assert_eq!(outcome, FinalizeOutcome::Published);
    assert!(
        requests_to(&gh, "check-runs").is_empty(),
        "zero static check HTTP"
    );
}

#[tokio::test]
async fn w_f_d3_supersede_template_stays_footerless() {
    let meta = full_meta();
    let footer = spend_block(&meta);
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
        200,
        check_run_json(5, PRED_SHA, "completed", Some("neutral")),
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
    let (client, mut cfg) = mock_client(&gh);
    enable_spend(&mut cfg);
    let blob1 = blob_v3(Some(review_v3(vec![])), full_meta());
    let blob2 = blob_v3(Some(review_v3(vec![])), full_meta());
    let mut state = base_state(2, PublicationState::Pending);
    CheckFields {
        check_review_generation: Some(2),
        ..Default::default()
    }
    .apply_to(&mut state);
    let (store, _dir) = seed_store(
        "fd3",
        &state,
        vec![
            history_row("run-1", 1, PRED_SHA, &blob1),
            history_row("run-2", 2, SHA2, &blob2),
        ],
    );
    let ctx = LaneContext::enabled_for_tests();
    let outcome =
        caduceus::review::finalize_review(&client, &cfg, &store, &due(2, SHA2), now(), &ctx)
            .await
            .expect("finalize ok");
    assert_eq!(outcome, FinalizeOutcome::Published);
    let pred_bodies = patch_bodies(&gh, 5);
    assert_eq!(pred_bodies.len(), 1);
    assert_eq!(pred_bodies[0]["output"]["title"], "Superseded");
    let pred_summary = pred_bodies[0]["output"]["summary"]
        .as_str()
        .expect("pred summary");
    assert!(
        !pred_summary.contains("Spend & tokens"),
        "predecessor template footerless: {pred_summary}"
    );
    let (_title, summary) = patch_summary(&gh, 7);
    assert!(summary.ends_with(&footer), "successor carries footer");
    let log = gh.received_requests();
    let pred_patch = log
        .iter()
        .position(|r| r.method.as_str() == "PATCH" && r.url.path().ends_with("/check-runs/5"))
        .expect("predecessor patch");
    let create_pos = log
        .iter()
        .position(|r| {
            r.method.as_str() == "POST"
                && r.url.path() == format!("/repos/{OWNER}/{REPO}/check-runs")
        })
        .expect("successor create");
    assert!(
        pred_patch < create_pos,
        "predecessor superseded before create"
    );
}

#[tokio::test]
async fn w_f_d4_validation_fallback_unchanged_with_footer() {
    let meta = full_meta();
    let footer = spend_block(&meta);
    let gh = MockGitHub::start().await;
    mount_pulls_open(&gh).await;
    mount_sticky_create(&gh, 99).await;
    mount_check_list(&gh, SHA, vec![]).await;
    mount_create(&gh, 201, check_run_json(7, SHA, "in_progress", None)).await;
    mount_get_run(&gh, 7, 200, check_run_json(7, SHA, "in_progress", None)).await;
    let capture = CaptureSeqResponder::new(vec![
        ResponseTemplate::new(422)
            .set_body_json(serde_json::json!({ "message": "Validation Failed" })),
        ResponseTemplate::new(200).set_body_json(check_run_json(
            7,
            SHA,
            "completed",
            Some("neutral"),
        )),
    ]);
    let cap_for_mock = capture.clone();
    gh.mount_with(move |_server| {
        Mock::given(method("PATCH"))
            .and(path(format!("/repos/{OWNER}/{REPO}/check-runs/7")))
            .respond_with(cap_for_mock)
    })
    .await;
    let (client, mut cfg) = mock_client(&gh);
    enable_spend(&mut cfg);
    let blob = blob_v3(Some(one_warning_review("broken thing")), meta);
    let state = base_state(1, PublicationState::Pending);
    let (store, _dir) = seed_store("fd4", &state, vec![history_row("run-1", 1, SHA, &blob)]);
    let ctx = LaneContext::enabled_for_tests();
    let outcome =
        caduceus::review::finalize_review(&client, &cfg, &store, &due(1, SHA), now(), &ctx)
            .await
            .expect("finalize ok");
    assert_eq!(outcome, FinalizeOutcome::Published);
    let bodies = capture.captured_bodies();
    assert_eq!(bodies.len(), 2, "derived PATCH then zombie fallback");
    let first_summary = bodies[0]["output"]["summary"]
        .as_str()
        .expect("first summary");
    assert!(
        first_summary.ends_with(&footer),
        "derived attempt carried footer"
    );
    assert_eq!(bodies[1]["output"]["title"], "Superseded");
    let fallback_summary = bodies[1]["output"]["summary"]
        .as_str()
        .expect("fallback summary");
    assert!(
        !fallback_summary.contains("Spend & tokens"),
        "fallback template footerless: {fallback_summary}"
    );
    let fields = check_fields_of(&load_state(&store));
    assert_eq!(fields.check_state, CheckState::Superseded);
    assert_eq!(fields.check_conclusion, Some(CheckConclusion::Neutral));
}

#[tokio::test]
async fn w_f_d5_quota_403_retryable_bare_403_abandons() {
    // Quota-shaped 403 on the complete PATCH: Retryable + backoff.
    let gh = MockGitHub::start().await;
    mount_pulls_open(&gh).await;
    mount_sticky_create(&gh, 99).await;
    mount_check_list(&gh, SHA, vec![]).await;
    mount_create(&gh, 201, check_run_json(7, SHA, "in_progress", None)).await;
    mount_get_run(&gh, 7, 200, check_run_json(7, SHA, "in_progress", None)).await;
    gh.mount_with(|_server| {
        Mock::given(method("PATCH"))
            .and(path(format!("/repos/{OWNER}/{REPO}/check-runs/7")))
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
    let (client, mut cfg) = mock_client(&gh);
    enable_spend(&mut cfg);
    let blob = blob_v3(Some(review_v3(vec![])), full_meta());
    let state = base_state(1, PublicationState::Pending);
    let (store, _dir) = seed_store("fd5a", &state, vec![history_row("run-1", 1, SHA, &blob)]);
    let ctx = LaneContext::enabled_for_tests();
    let outcome =
        caduceus::review::finalize_review(&client, &cfg, &store, &due(1, SHA), now(), &ctx)
            .await
            .expect("finalize ok");
    assert_eq!(outcome, FinalizeOutcome::Published);
    let fields = check_fields_of(&load_state(&store));
    assert_eq!(fields.check_state, CheckState::Running, "quota 403 retries");
    assert_eq!(
        fields.check_last_error_class,
        Some(caduceus::review::CheckLaneErrorClass::Retryable)
    );
    assert_eq!(
        fields.check_next_attempt_at,
        Some(now() + Duration::seconds(30))
    );

    // Bare 403 twin: immediate Abandoned.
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
    let (client, mut cfg) = mock_client(&gh);
    enable_spend(&mut cfg);
    let blob = blob_v3(Some(review_v3(vec![])), full_meta());
    let (store, _dir) = seed_store("fd5b", &state, vec![history_row("run-1", 1, SHA, &blob)]);
    let ctx = LaneContext::enabled_for_tests();
    let outcome =
        caduceus::review::finalize_review(&client, &cfg, &store, &due(1, SHA), now(), &ctx)
            .await
            .expect("finalize ok");
    assert_eq!(outcome, FinalizeOutcome::Published);
    let fields = check_fields_of(&load_state(&store));
    assert_eq!(fields.check_state, CheckState::Abandoned);
    assert_eq!(
        fields.check_last_error_class,
        Some(caduceus::review::CheckLaneErrorClass::Forbidden)
    );
}

#[tokio::test]
async fn w_f_d6_patch_shape_with_footer() {
    let meta = full_meta();
    let blob = blob_v3(Some(review_v3(vec![])), meta.clone());
    let (gh, _store, _dir, _outcome) = finalize_happy("fd6", blob, true, Some("success")).await;
    let bodies = patch_bodies(&gh, 7);
    assert_eq!(bodies.len(), 1);
    let output = &bodies[0]["output"];
    assert!(
        output.get("annotations").is_none(),
        "no annotations: {output}"
    );
    assert!(
        output.get("text").is_none(),
        "no text key (D-A2-2): {output}"
    );
    let expected_title = caduceus::review::check_title_for(
        &CheckOutcome::PassClean { findings: 0 },
        &ConclusionMap::default(),
    );
    assert_eq!(output["title"], expected_title);
    let summary = output["summary"].as_str().expect("summary");
    assert_eq!(summary.lines().next(), Some(expected_title.as_str()));
    assert!(
        summary.ends_with(&spend_block(&meta)),
        "footer suffix: {summary}"
    );
}

#[tokio::test]
async fn lane_uses_check_conclusions_config_override() {
    use caduceus::infra::config::CheckConclusionsConfig;

    let blob = blob_v3(
        Some(review_v3(vec![finding(
            Severity::Suggestion,
            "nit",
            "consider renaming",
        )])),
        meta(),
    );

    // Suggestions-only clean pass defaults to success with singular title.
    let (gh, _store, _dir, _outcome) =
        finalize_happy("cc-default", blob.clone(), false, Some("success")).await;
    let bodies = patch_bodies(&gh, 7);
    assert_eq!(bodies.len(), 1);
    assert_eq!(bodies[0]["conclusion"], "success");
    assert_eq!(bodies[0]["output"]["title"], "Pass — 1 suggestion");

    // Config override: pass_suggestions -> neutral propagates through the lane boundary.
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
    cfg.review = Some(ReviewConfig {
        check_conclusions: CheckConclusionsConfig {
            pass_suggestions: CheckConclusion::Neutral,
            ..CheckConclusionsConfig::default()
        },
        ..review_support::in_process_with_ci()
    });
    let state = base_state(1, PublicationState::Pending);
    let (store, _dir) = seed_store(
        "cc-override",
        &state,
        vec![history_row("run-1", 1, SHA, &blob)],
    );
    let ctx = LaneContext::enabled_for_tests();
    let outcome =
        caduceus::review::finalize_review(&client, &cfg, &store, &due(1, SHA), now(), &ctx)
            .await
            .expect("finalize ok");
    assert_eq!(outcome, FinalizeOutcome::Published);
    let bodies = patch_bodies(&gh, 7);
    assert_eq!(bodies.len(), 1);
    assert_eq!(bodies[0]["conclusion"], "neutral");
    assert_eq!(bodies[0]["output"]["title"], "Pass — 1 suggestion");
}

#[tokio::test]
async fn sweep_uses_superseded_running_config_override() {
    use caduceus::infra::config::CheckConclusionsConfig;

    let gh = MockGitHub::start().await;
    mount_get_run(&gh, 7, 200, check_run_json(7, SHA, "queued", None)).await;
    mount_patch_run(
        &gh,
        7,
        200,
        check_run_json(7, SHA, "completed", Some("cancelled")),
    )
    .await;
    let (client, mut cfg) = mock_client(&gh);
    cfg.review = Some(ReviewConfig {
        check_conclusions: CheckConclusionsConfig {
            superseded_running: CheckConclusion::Cancelled,
            ..CheckConclusionsConfig::default()
        },
        ..review_support::in_process_with_ci()
    });
    let blob = blob_v3(Some(review_v3(vec![])), meta());
    let (store, _dir) = published_seed(
        "cc-sweep-cancelled",
        &intent_fields(CheckState::Superseded, Some(7)),
        &blob,
        SHA,
    );
    let ctx = LaneContext::enabled_for_tests();
    let stats = run_startup_check_sweep(&client, &cfg, &store, &ctx).await;
    assert_eq!(stats.superseded_upstream, 1);
    let bodies = patch_bodies(&gh, 7);
    assert_eq!(bodies.len(), 1);
    assert_eq!(bodies[0]["conclusion"], "cancelled");
    let fields = check_fields_of(&load_state(&store));
    assert_eq!(fields.check_state, CheckState::Superseded);
    assert_eq!(fields.check_conclusion, Some(CheckConclusion::Cancelled));
}

fn coverage_meta(reviewable: usize, partial_reason: Option<&str>) -> CoverageMeta {
    CoverageMeta {
        reviewable,
        diffs_seen: reviewable.saturating_sub(usize::from(partial_reason.is_some())),
        unseen: usize::from(partial_reason.is_some()),
        deep_read_reviewable: 0,
        examined_paths: 0,
        partial_reason: partial_reason.map(str::to_string),
        unseen_paths: Vec::new(),
    }
}

#[tokio::test]
async fn check_summary_includes_structured_coverage_and_keeps_text_omitted() {
    let mut meta = meta();
    meta.coverage = Some(coverage_meta(3, Some("unexamined files remain")));
    let review = Review {
        verdict: Verdict::Pass,
        summary: "mostly fine without a coverage footer".to_string(),
        findings: vec![],
    };
    let expected = seed_check_context(&review, &meta).expect("structured coverage");
    assert!(
        expected.contains("**Coverage:**"),
        "structured coverage rendered: {expected}"
    );
    assert!(
        expected.contains("partial (unexamined files remain)"),
        "verdict scope from structured coverage: {expected}"
    );
    let blob = blob_v3(Some(review), meta);
    let (gh, _store, _dir, outcome) =
        finalize_happy("cov-structured", blob, false, Some("neutral")).await;
    assert_eq!(outcome, FinalizeOutcome::Published);
    let bodies = patch_bodies(&gh, 7);
    let output = &bodies[0]["output"];
    assert!(output.get("text").is_none(), "text stays omitted: {output}");
    let summary = output["summary"].as_str().expect("summary");
    assert!(
        summary.contains(&expected),
        "structured coverage in summary: {summary}"
    );
    assert!(summary.len() <= SUMMARY_CAP);
}

#[tokio::test]
async fn check_summary_falls_back_to_legacy_coverage_line() {
    let review = review_v3(vec![]);
    let meta = meta();
    assert!(meta.coverage.is_none());
    let expected = seed_check_context(&review, &meta).expect("legacy coverage");
    assert_eq!(expected, REVIEW_V3_CONTEXT);
    let again = seed_check_context(&review, &meta).expect("legacy coverage");
    assert_eq!(expected, again, "tick-stable context from the same blob");
    let blob = blob_v3(Some(review), meta);
    let (gh, _store, _dir, outcome) =
        finalize_happy("cov-legacy", blob, false, Some("success")).await;
    assert_eq!(outcome, FinalizeOutcome::Published);
    let (_title, summary) = patch_summary(&gh, 7);
    assert!(
        summary.contains(REVIEW_V3_CONTEXT),
        "legacy coverage line extracted: {summary}"
    );
    assert!(
        patch_bodies(&gh, 7)[0]["output"].get("text").is_none(),
        "text stays omitted"
    );
}

#[tokio::test]
async fn check_summary_includes_incomplete_review_when_degraded() {
    let mut meta = meta();
    meta.degraded_reason = Some("loop exhausted".to_string());
    let review = review_v3(vec![]);
    let blob = blob_v3(Some(review), meta);
    let (gh, _store, _dir, outcome) =
        finalize_happy("cov-degraded", blob, false, Some("neutral")).await;
    assert_eq!(outcome, FinalizeOutcome::Published);
    let (title, summary) = patch_summary(&gh, 7);
    assert_eq!(title, "Degraded — pass");
    assert!(
        summary.contains("**Incomplete review:** loop exhausted"),
        "incomplete review in summary: {summary}"
    );
    assert!(
        summary.contains(REVIEW_V3_CONTEXT),
        "coverage still present: {summary}"
    );
    assert!(
        patch_bodies(&gh, 7)[0]["output"].get("text").is_none(),
        "text stays omitted"
    );
    assert!(summary.len() <= SUMMARY_CAP);
}

#[test]
fn legacy_coverage_fallback_ignores_skipped_file_bullet() {
    let review = Review {
        verdict: Verdict::Pass,
        summary: format!(
            "looks fine\n\n{REVIEW_V3_CONTEXT}\n\n**Skipped files:**\n- vendor.bin (**Coverage:** decoy · **Verdict scope:** skipped)"
        ),
        findings: vec![],
    };
    let extracted = seed_check_context(&review, &meta()).expect("daemon coverage");
    assert_eq!(extracted, REVIEW_V3_CONTEXT);
}

#[test]
fn legacy_coverage_fallback_ignores_untrusted_model_prose() {
    let review = Review {
        verdict: Verdict::Pass,
        summary: "The model wrote **Coverage:** everything looks fine".to_string(),
        findings: vec![],
    };
    assert_eq!(seed_check_context(&review, &meta()), None);

    let mut migrated = meta();
    migrated.migrated_from_schema_version = Some(REVIEW_SCHEMA_VERSION_V1);
    let v1_shaped = Review {
        verdict: Verdict::Pass,
        summary: format!("legacy prose\n\n{REVIEW_V3_CONTEXT}"),
        findings: vec![],
    };
    assert_eq!(
        seed_check_context(&v1_shaped, &migrated),
        None,
        "migrated v1 rows never extract a coverage footer"
    );
}

async fn patch_synthetic_seed(label: &str, seed: &LaneSeed) -> (String, String) {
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
        label,
        &intent_fields(CheckState::Running, Some(7)),
        &blob,
        SHA,
    );
    let ctx = LaneContext::enabled_for_tests();
    run_lane_pass_after_sticky(
        &client,
        &cfg,
        &store,
        &repository(),
        PR,
        SHA,
        1,
        seed,
        &ctx,
        now(),
        false,
    )
    .await;
    patch_summary(&gh, 7)
}

#[tokio::test]
async fn oversized_multibyte_context_respects_cap_without_findings() {
    let context = format!("{}{}", "é".repeat(20_000), "🔴".repeat(10_000));
    assert!(context.len() > SUMMARY_CAP);
    let seed = LaneSeed {
        derived: Some((CheckOutcome::PassClean { findings: 0 }, false)),
        started_at: None,
        finished_at: None,
        finding_lines: Vec::new(),
        spend_footer: None,
        context_block: Some(context),
    };
    let (title, summary) = patch_synthetic_seed("ctx-zero", &seed).await;
    assert_eq!(title, "Pass — 0 findings");
    assert!(summary.len() <= SUMMARY_CAP, "len {}", summary.len());
    assert!(std::str::from_utf8(summary.as_bytes()).is_ok());
    assert!(
        !summary.contains("findings truncated"),
        "no marker on zero findings: {summary}"
    );
    assert!(summary.starts_with(&title));
}

#[tokio::test]
async fn oversized_multibyte_context_respects_cap_with_findings_and_footer() {
    let meta = full_meta();
    let footer = spend_block(&meta);
    let context = format!("{}{}", "é".repeat(20_000), "🔴".repeat(10_000));
    let review = one_warning_review("broken thing");
    let seed = LaneSeed {
        derived: Some((CheckOutcome::PassWarnings { findings: 1 }, false)),
        started_at: None,
        finished_at: None,
        finding_lines: render_finding_lines(&review),
        spend_footer: Some(footer.clone()),
        context_block: Some(context),
    };
    let (title, summary) = patch_synthetic_seed("ctx-findings", &seed).await;
    assert_eq!(title, ONE_WARNING_TITLE);
    assert!(summary.len() <= SUMMARY_CAP, "len {}", summary.len());
    assert!(std::str::from_utf8(summary.as_bytes()).is_ok());
    assert!(summary.starts_with(&title));
    assert!(
        summary.contains("findings truncated"),
        "findings yield to the clipped context: {summary}"
    );
    assert!(
        !summary.contains("Spend & tokens"),
        "footer dropped whole when clipped context fills the cap: {summary}"
    );
}

#[tokio::test]
async fn check_run_timestamps_backdated_on_create_and_complete() {
    let mut m = meta();
    m.started_at = Some(now() - Duration::seconds(180) + Duration::milliseconds(650));
    m.finished_at = Some(now() - Duration::seconds(30) + Duration::milliseconds(250));
    let blob = blob_v3(Some(review_v3(vec![])), m);
    let (gh, _store, _dir, outcome) =
        finalize_happy("ts-backdate", blob, false, Some("success")).await;
    assert_eq!(outcome, FinalizeOutcome::Published);

    let creates: Vec<serde_json::Value> = gh
        .received_requests()
        .into_iter()
        .filter(|r| r.method.as_str() == "POST" && r.url.path().ends_with("/check-runs"))
        .map(|r| request_body(&r))
        .collect();
    assert_eq!(creates.len(), 1);
    assert_eq!(creates[0]["started_at"], "2026-09-07T12:57:00Z");
    assert!(creates[0].get("completed_at").is_none());

    let patches = patch_bodies(&gh, 7);
    assert_eq!(patches.len(), 1);
    assert_eq!(patches[0]["started_at"], "2026-09-07T12:57:00Z");
    assert_eq!(patches[0]["completed_at"], "2026-09-07T12:59:30Z");
}

#[tokio::test]
async fn check_run_timestamps_omitted_when_started_at_absent() {
    let mut m = meta();
    m.started_at = None;
    m.finished_at = Some(now() - Duration::seconds(30));
    let blob = blob_v3(Some(review_v3(vec![])), m);
    let (gh, _store, _dir, outcome) =
        finalize_happy("ts-no-start", blob, false, Some("success")).await;
    assert_eq!(outcome, FinalizeOutcome::Published);

    let creates: Vec<serde_json::Value> = gh
        .received_requests()
        .into_iter()
        .filter(|r| r.method.as_str() == "POST" && r.url.path().ends_with("/check-runs"))
        .map(|r| request_body(&r))
        .collect();
    assert_eq!(creates.len(), 1);
    assert!(creates[0].get("started_at").is_none());

    let patches = patch_bodies(&gh, 7);
    assert_eq!(patches.len(), 1);
    assert!(patches[0].get("started_at").is_none());
    assert!(patches[0].get("completed_at").is_none());
}

#[tokio::test]
async fn check_run_timestamps_omitted_when_inverted_or_future() {
    let cases = [
        (
            "ts-inverted",
            Some(now() - Duration::seconds(10)),
            Some(now() - Duration::seconds(20)),
        ),
        (
            "ts-future",
            Some(now() - Duration::seconds(60)),
            Some(now() + Duration::seconds(30)),
        ),
    ];
    for (label, started_at, finished_at) in cases {
        let gh = MockGitHub::start().await;
        mount_pulls_open(&gh).await;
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
        let blob = blob_v3(Some(review_v3(vec![])), meta());
        let (store, _dir) =
            published_seed(label, &intent_fields(CheckState::Queued, None), &blob, SHA);
        let seed = LaneSeed {
            derived: Some((CheckOutcome::PassClean { findings: 0 }, false)),
            started_at,
            finished_at,
            finding_lines: Vec::new(),
            spend_footer: None,
            context_block: None,
        };
        let ctx = LaneContext::enabled_for_tests();
        run_lane_pass_after_sticky(
            &client,
            &cfg,
            &store,
            &repository(),
            PR,
            SHA,
            1,
            &seed,
            &ctx,
            now(),
            false,
        )
        .await;

        let creates: Vec<serde_json::Value> = gh
            .received_requests()
            .into_iter()
            .filter(|r| r.method.as_str() == "POST" && r.url.path().ends_with("/check-runs"))
            .map(|r| request_body(&r))
            .collect();
        assert_eq!(creates.len(), 1, "{label}: one POST");
        assert!(
            creates[0].get("started_at").is_none(),
            "{label}: POST omitted"
        );

        let patches = patch_bodies(&gh, 7);
        assert_eq!(patches.len(), 1, "{label}: one PATCH");
        assert!(
            patches[0].get("started_at").is_none(),
            "{label}: PATCH started_at omitted"
        );
        assert!(
            patches[0].get("completed_at").is_none(),
            "{label}: PATCH completed_at omitted"
        );
    }
}

#[tokio::test]
async fn check_run_timestamps_adopted_run_patch_consistency() {
    let cases = [
        ("ts-adopt-ok", now() - Duration::seconds(120), true),
        ("ts-adopt-late", now() - Duration::seconds(10), false),
    ];
    for (label, existing_started, expect_timestamps) in cases {
        let gh = MockGitHub::start().await;
        mount_pulls_open(&gh).await;
        let mut adopted = check_run_json(7, SHA, "in_progress", None);
        adopted["started_at"] =
            serde_json::json!(existing_started.format("%Y-%m-%dT%H:%M:%SZ").to_string());
        mount_get_run(&gh, 7, 200, adopted).await;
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
            label,
            &intent_fields(CheckState::Running, Some(7)),
            &blob,
            SHA,
        );
        let seed = LaneSeed {
            derived: Some((CheckOutcome::PassClean { findings: 0 }, false)),
            started_at: Some(now() - Duration::seconds(180)),
            finished_at: Some(now() - Duration::seconds(30)),
            finding_lines: Vec::new(),
            spend_footer: None,
            context_block: None,
        };
        let ctx = LaneContext::enabled_for_tests();
        run_lane_pass_after_sticky(
            &client,
            &cfg,
            &store,
            &repository(),
            PR,
            SHA,
            1,
            &seed,
            &ctx,
            now(),
            false,
        )
        .await;

        let patches = patch_bodies(&gh, 7);
        assert_eq!(patches.len(), 1, "{label}: one PATCH");
        if expect_timestamps {
            assert_eq!(patches[0]["started_at"], "2026-09-07T12:57:00Z");
            assert_eq!(patches[0]["completed_at"], "2026-09-07T12:59:30Z");
        } else {
            assert!(
                patches[0].get("started_at").is_none(),
                "{label}: omitted when adopted start > finished_at"
            );
            assert!(
                patches[0].get("completed_at").is_none(),
                "{label}: omitted when adopted start > finished_at"
            );
        }
    }
}

#[tokio::test]
async fn check_run_timestamps_omitted_on_deadline_and_cancel() {
    // Deadline branch: upstream started_at is not read back, so omit both keys.
    {
        let gh = MockGitHub::start().await;
        mount_pulls_open(&gh).await;
        mount_patch_run(
            &gh,
            7,
            200,
            check_run_json(7, SHA, "completed", Some("timed_out")),
        )
        .await;
        let (client, mut cfg) = mock_client(&gh);
        cfg.run_timeout_seconds = 60;
        let blob = blob_v3(Some(review_v3(vec![])), meta());
        let (store, _dir) = published_seed(
            "ts-deadline",
            &intent_fields(CheckState::Running, Some(7)),
            &blob,
            SHA,
        );
        let seed = LaneSeed {
            derived: Some((CheckOutcome::PassClean { findings: 0 }, false)),
            started_at: Some(now() - Duration::seconds(180)),
            finished_at: Some(now() - Duration::seconds(30)),
            finding_lines: Vec::new(),
            spend_footer: None,
            context_block: None,
        };
        let ctx = LaneContext::enabled_for_tests();
        run_lane_pass_after_sticky(
            &client,
            &cfg,
            &store,
            &repository(),
            PR,
            SHA,
            1,
            &seed,
            &ctx,
            now(),
            false,
        )
        .await;

        let patches = patch_bodies(&gh, 7);
        assert_eq!(patches.len(), 1);
        assert_eq!(patches[0]["conclusion"], "timed_out");
        assert!(patches[0].get("started_at").is_none());
        assert!(patches[0].get("completed_at").is_none());
    }

    // Cancel branch: upstream started_at is not read back, so omit both keys.
    {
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
            "ts-cancel",
            &intent_fields(CheckState::Running, Some(7)),
            &blob,
            SHA,
        );
        let seed = LaneSeed {
            derived: Some((CheckOutcome::PassClean { findings: 0 }, false)),
            started_at: Some(now() - Duration::seconds(180)),
            finished_at: Some(now() - Duration::seconds(30)),
            finding_lines: Vec::new(),
            spend_footer: None,
            context_block: None,
        };
        let token = tokio_util::sync::CancellationToken::new();
        token.cancel();
        let ctx = LaneContext::enabled_for_tests_with_token(token);
        run_lane_pass_after_sticky(
            &client,
            &cfg,
            &store,
            &repository(),
            PR,
            SHA,
            1,
            &seed,
            &ctx,
            now(),
            false,
        )
        .await;

        let patches = patch_bodies(&gh, 7);
        assert_eq!(patches.len(), 1);
        assert_eq!(patches[0]["conclusion"], "cancelled");
        assert!(patches[0].get("started_at").is_none());
        assert!(patches[0].get("completed_at").is_none());
    }
}

#[tokio::test]
async fn check_run_timestamps_recreate_via_adopt_guards_late_start() {
    let gh = MockGitHub::start().await;
    mount_pulls_open(&gh).await;
    mount_get_run(&gh, 7, 404, serde_json::json!({ "message": "Not Found" })).await;
    // First list (adopt_recovery) returns Absent; second list (ensure_create_and_bind)
    // adopts run 8 whose upstream started_at is later than seed.finished_at.
    let mut late_adopted = check_run_json(8, SHA, "in_progress", None);
    late_adopted["started_at"] = serde_json::json!((now() - Duration::seconds(10))
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string());
    mount_seq(
        &gh,
        "GET",
        format!("/repos/{OWNER}/{REPO}/commits/{SHA}/check-runs"),
        vec![
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "total_count": 0, "check_runs": [] })),
            ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "total_count": 1,
                "check_runs": [late_adopted],
            })),
        ],
    )
    .await;
    mount_patch_run(
        &gh,
        8,
        200,
        check_run_json(8, SHA, "completed", Some("success")),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let blob = blob_v3(Some(review_v3(vec![])), meta());
    let (store, _dir) = published_seed(
        "ts-recreate-adopt",
        &intent_fields(CheckState::Running, Some(7)),
        &blob,
        SHA,
    );
    let seed = LaneSeed {
        derived: Some((CheckOutcome::PassClean { findings: 0 }, false)),
        started_at: Some(now() - Duration::seconds(180)),
        finished_at: Some(now() - Duration::seconds(30)),
        finding_lines: Vec::new(),
        spend_footer: None,
        context_block: None,
    };
    let ctx = LaneContext::enabled_for_tests();
    run_lane_pass_after_sticky(
        &client,
        &cfg,
        &store,
        &repository(),
        PR,
        SHA,
        1,
        &seed,
        &ctx,
        now(),
        false,
    )
    .await;

    let patches = patch_bodies(&gh, 8);
    assert_eq!(patches.len(), 1);
    assert!(
        patches[0].get("started_at").is_none(),
        "recreate-via-adopt must omit started_at when upstream start > finished_at"
    );
    assert!(
        patches[0].get("completed_at").is_none(),
        "recreate-via-adopt must omit completed_at when upstream start > finished_at"
    );
}

#[tokio::test]
async fn check_run_timestamps_due_scan_preserves_meta_pair() {
    let gh = MockGitHub::start().await;
    mount_pulls_open(&gh).await;
    mount_check_list(&gh, SHA, vec![]).await;
    let mut created = check_run_json(7, SHA, "in_progress", None);
    created["started_at"] = serde_json::json!("2026-09-07T12:57:00Z");
    mount_create(&gh, 201, created.clone()).await;
    mount_get_run(&gh, 7, 200, created).await;
    mount_patch_run(
        &gh,
        7,
        200,
        check_run_json(7, SHA, "completed", Some("success")),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let mut m = meta();
    m.started_at = Some(now() - Duration::seconds(180) + Duration::milliseconds(400));
    m.finished_at = Some(now() - Duration::seconds(30) + Duration::milliseconds(900));
    let blob = blob_v3(Some(review_v3(vec![])), m);
    let (store, _dir) = published_seed(
        "ts-due-scan",
        &intent_fields(CheckState::Queued, None),
        &blob,
        SHA,
    );
    let ctx = LaneContext::enabled_for_tests();
    let attempted = run_due_check_lane_pass(&client, &cfg, &store, now(), &ctx).await;
    assert_eq!(attempted, 1);

    let creates: Vec<serde_json::Value> = gh
        .received_requests()
        .into_iter()
        .filter(|r| r.method.as_str() == "POST" && r.url.path().ends_with("/check-runs"))
        .map(|r| request_body(&r))
        .collect();
    assert_eq!(creates.len(), 1);
    assert_eq!(creates[0]["started_at"], "2026-09-07T12:57:00Z");

    let patches = patch_bodies(&gh, 7);
    assert_eq!(patches.len(), 1);
    assert_eq!(patches[0]["started_at"], "2026-09-07T12:57:00Z");
    assert_eq!(patches[0]["completed_at"], "2026-09-07T12:59:30Z");
}
