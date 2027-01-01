//! C01–C36 wiremock pins for the Check Runs client
//! (`src/github/check_run.rs`).
//!
//! Harnesses are copied per-file (repo precedent): the
//! static-token `client_for` from `ci_status_test.rs` and the
//! pinned-App helpers from `app_401_refresh_test.rs`, each adapted
//! to also return the `Config` the complete-path calls need.
//! Request bodies are asserted as parsed JSON, never raw strings
//! (raw bytes are compared only where byte-identity is the pin).
//!
//! Spike readout 2026-12-21 settled PV-01–PV-08 and PV-10; the
//! pins stand as written and PV tags record the settled cell.
//! PV-01 → C10, PV-04 → C05 (neutral row), PV-06 → C01/C03/C31
//! (create tightened to 201-only), PV-07 → C12–C19/C36,
//! PV-08 → C13/C16/C20, PV-10 → C07/C08. PV-05 settled as an
//! expectation flip only (rerequest does not regress completed
//! runs; see `get_check_run`). PV-09 → C35 remains provisional
//! (real fork probe unrun). PV-02/PV-03 settle no client pin.

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use wiremock::matchers::{header, method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use caduceus::config::{Config, GitHubAppConfig};
use caduceus::github::{
    complete_check_run, create_in_progress, create_or_adopt, get_check_run, list_adopt,
    list_check_runs_for_head, supersede_complete, AdoptOutcome, CheckClientError, CheckConclusion,
    CheckLaneErrorClass, CheckRunOutput, CheckRunTimestamps, Client, CreateOutcome, HttpCache,
    CHECK_RUN_NAME,
};
use chrono::{TimeZone, Utc};

#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::{tempdir, test_private_key_pem};

const OWNER: &str = "octocat";
const REPO: &str = "hello-world";
const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
const SHA2: &str = "89abcdef0123456789abcdef0123456789abcdef";
const STATIC_TOKEN: &str = "ghp_testtoken_value_xyz";
const CREATE_PATH: &str = "/repos/octocat/hello-world/check-runs";

fn list_path() -> String {
    format!("/repos/{OWNER}/{REPO}/commits/{SHA}/check-runs")
}

fn run_path(id: u64) -> String {
    format!("/repos/{OWNER}/{REPO}/check-runs/{id}")
}

fn app_json(id: u64) -> serde_json::Value {
    serde_json::json!({ "id": id, "slug": "caduceus" })
}

fn run_row(
    id: u64,
    status: &str,
    conclusion: Option<&str>,
    app: Option<serde_json::Value>,
) -> serde_json::Value {
    let mut row = serde_json::json!({
        "id": id,
        "name": CHECK_RUN_NAME,
        "head_sha": SHA,
        "status": status,
        "started_at": "2026-12-21T00:00:00Z",
    });
    if let Some(conclusion) = conclusion {
        row["conclusion"] = serde_json::json!(conclusion);
    }
    if let Some(app) = app {
        row["app"] = app;
    }
    row
}

fn own_live(id: u64) -> serde_json::Value {
    run_row(id, "in_progress", None, Some(app_json(999)))
}

fn list_body(rows: Vec<serde_json::Value>) -> serde_json::Value {
    let total = rows.len() as u64;
    serde_json::json!({ "total_count": total, "check_runs": rows })
}

/// Byte-exact string of length `n`: `é` pairs plus one `a` when odd.
fn exact_bytes(n: usize) -> String {
    let mut s = "é".repeat(n / 2);
    if n % 2 == 1 {
        s.push('a');
    }
    assert_eq!(s.len(), n);
    s
}

fn output(title: &str, summary: &str) -> CheckRunOutput {
    CheckRunOutput {
        title: title.to_string(),
        summary: summary.to_string(),
        text: None,
    }
}

// ---------------------------------------------------------------------------
// Harnesses (copied per-file precedent)
// ---------------------------------------------------------------------------

fn client_for(server: &MockServer, state_dir: &Path) -> (Client, Config) {
    let mut cfg = Config::test_defaults(state_dir);
    cfg.api_base = server.uri();
    cfg.github_token = Some(STATIC_TOKEN.to_string());
    let cache = HttpCache::open(state_dir).expect("cache");
    let client = Client::with_cache(&cfg, cache).expect("client");
    (client, cfg)
}

const APP_ID: u64 = 1234567;
const INSTALLATION_ID: u64 = 194573525;
const TOKEN_1: &str = "ghs_token_one";
const TOKEN_2: &str = "ghs_token_two";

fn app_config(pinned: Option<u64>) -> GitHubAppConfig {
    GitHubAppConfig {
        app_id: APP_ID,
        private_key_path: None,
        private_key_env: Some("CADUCEUS_GITHUB_APP_PRIVATE_KEY".to_string()),
        installation_id: pinned,
    }
}

/// Pinned-App client plus its config, built exactly as production
/// builds it — PEM read from the environment at construction.
fn app_client_pair(state_dir: &Path, api_base: &str) -> (Client, Config) {
    let mut cfg = Config::test_defaults(state_dir);
    cfg.api_base = api_base.to_string();
    cfg.github_app = Some(app_config(Some(INSTALLATION_ID)));
    let client = temp_env::with_var(
        "CADUCEUS_GITHUB_APP_PRIVATE_KEY",
        Some(test_private_key_pem()),
        || {
            let cache = HttpCache::open(state_dir).expect("cache opens");
            Client::with_cache(&cfg, cache).expect("client builds")
        },
    );
    (client, cfg)
}

/// Exchange endpoint serving `tokens` in order: each token is
/// minted exactly once before the next takes over.
async fn mock_exchange_sequence(server: &MockServer, tokens: &[&str]) {
    for (index, token) in tokens.iter().enumerate() {
        let mut mock = Mock::given(method("POST"))
            .and(path(format!(
                "/app/installations/{INSTALLATION_ID}/access_tokens"
            )))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
                "token": token,
                "expires_at": "2030-01-01T00:00:00Z",
            })))
            .with_priority(u8::try_from(index + 1).expect("mock sequence fits u8"));
        if index + 1 < tokens.len() {
            mock = mock.up_to_n_times(1);
        }
        mock.mount(server).await;
    }
}

/// Number of recorded requests to the exchange endpoint.
async fn exchange_count(server: &MockServer) -> usize {
    server
        .received_requests()
        .await
        .expect("recorded requests")
        .iter()
        .filter(|r| r.url.path() == format!("/app/installations/{INSTALLATION_ID}/access_tokens"))
        .count()
}

/// Recorded requests to `url_path`, in arrival order.
async fn requests_to(server: &MockServer, url_path: &str) -> Vec<Request> {
    server
        .received_requests()
        .await
        .expect("recorded requests")
        .into_iter()
        .filter(|r| r.url.path() == url_path)
        .collect()
}

fn authorization_of(request: &Request) -> Option<String> {
    request
        .headers
        .get("authorization")
        .map(|v| v.to_str().expect("authorization is text").to_string())
}

fn header_of(request: &Request, name: &str) -> Option<String> {
    request
        .headers
        .get(name)
        .map(|v| v.to_str().expect("header is text").to_string())
}

async fn recorded(server: &MockServer) -> Vec<Request> {
    server.received_requests().await.expect("recorded requests")
}

async fn count_requests(server: &MockServer, method: &str, url_path: &str) -> usize {
    recorded(server)
        .await
        .iter()
        .filter(|r| r.method.as_str() == method && r.url.path() == url_path)
        .count()
}

async fn bodies_json(server: &MockServer, method: &str, url_path: &str) -> Vec<serde_json::Value> {
    recorded(server)
        .await
        .into_iter()
        .filter(|r| r.method.as_str() == method && r.url.path() == url_path)
        .map(|r| serde_json::from_slice(&r.body).expect("request body is JSON"))
        .collect()
}

async fn mount_create(server: &MockServer, status: u16, body: serde_json::Value) {
    Mock::given(method("POST"))
        .and(path(CREATE_PATH))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .mount(server)
        .await;
}

async fn mount_create_raw(server: &MockServer, status: u16, body: &str) {
    Mock::given(method("POST"))
        .and(path(CREATE_PATH))
        .respond_with(ResponseTemplate::new(status).set_body_string(body.to_string()))
        .mount(server)
        .await;
}

async fn mount_patch(server: &MockServer, run: &str, status: u16, body: serde_json::Value) {
    Mock::given(method("PATCH"))
        .and(path(run.to_string()))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .mount(server)
        .await;
}

async fn mount_list(server: &MockServer, status: u16, body: serde_json::Value) {
    Mock::given(method("GET"))
        .and(path(list_path()))
        .and(query_param("filter", "all"))
        .and(query_param("per_page", "100"))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .mount(server)
        .await;
}

fn key_set(value: &serde_json::Value) -> Vec<String> {
    let mut keys: Vec<String> = value
        .as_object()
        .expect("JSON object")
        .keys()
        .cloned()
        .collect();
    keys.sort();
    keys
}

// ---------------------------------------------------------------------------
// C01–C04 create
// ---------------------------------------------------------------------------

/// PV-06 (settled): spike creates answered 201 (13/13) with
/// `started_at` set at create; both are echoed here.
#[tokio::test]
async fn c01_create_happy_pv06() {
    let server = MockServer::start().await;
    let state_dir = tempdir("check-run-client");
    let (client, _cfg) = client_for(&server, &state_dir);
    mount_create(
        &server,
        201,
        run_row(4242, "in_progress", None, Some(app_json(999))),
    )
    .await;

    let detail = create_in_progress(&client, OWNER, REPO, SHA, None)
        .await
        .expect("create succeeds");
    assert_eq!(detail.id, Some(4242));
    assert_eq!(detail.name.as_deref(), Some(CHECK_RUN_NAME));
    assert_eq!(detail.head_sha.as_deref(), Some(SHA));
    assert_eq!(detail.status.as_deref(), Some("in_progress"));
    assert!(detail.started_at.is_some());
    assert_eq!(detail.app_id, Some(999));

    let bodies = bodies_json(&server, "POST", CREATE_PATH).await;
    assert_eq!(bodies.len(), 1);
    assert_eq!(key_set(&bodies[0]), ["head_sha", "name", "status"]);
    assert_eq!(bodies[0]["name"], CHECK_RUN_NAME);
    assert_eq!(bodies[0]["head_sha"], SHA);
    assert_eq!(bodies[0]["status"], "in_progress");
}

#[tokio::test]
async fn c02_unsafe_sha_rejected_pre_http() {
    for sha in ["../etc", &"a".repeat(65), &"g".repeat(40)] {
        let server = MockServer::start().await;
        let state_dir = tempdir("check-run-client");
        let (client, _cfg) = client_for(&server, &state_dir);
        let err = create_in_progress(&client, OWNER, REPO, sha, None)
            .await
            .expect_err("unsafe sha rejected");
        assert!(
            matches!(err, CheckClientError::Validation(_)),
            "sha {sha}: {err:?}"
        );
        assert_eq!(recorded(&server).await.len(), 0, "sha {sha} sent a request");
    }
}

/// PV-06 (settled): all 13 spike creates answered 201, so
/// create accepts 201 only; a 200 is malformed.
#[tokio::test]
async fn c03_create_200_is_malformed_pv06_settled() {
    let server = MockServer::start().await;
    let state_dir = tempdir("check-run-client");
    let (client, _cfg) = client_for(&server, &state_dir);
    mount_create(&server, 200, run_row(4243, "in_progress", None, None)).await;
    let err = create_in_progress(&client, OWNER, REPO, SHA, None)
        .await
        .expect_err("200 create is malformed; 201-only per PV-06");
    assert!(
        matches!(err, CheckClientError::MalformedResponse(_)),
        "{err:?}"
    );
    assert_eq!(err.class(), CheckLaneErrorClass::Transport);
}

#[tokio::test]
async fn c04_create_status_table() {
    let cases: [(u16, CheckLaneErrorClass); 6] = [
        (401, CheckLaneErrorClass::Unauthorized),
        (403, CheckLaneErrorClass::Forbidden),
        (404, CheckLaneErrorClass::NotFound),
        (422, CheckLaneErrorClass::Validation),
        (429, CheckLaneErrorClass::Retryable),
        (500, CheckLaneErrorClass::Retryable),
    ];
    for (status, class) in cases {
        let server = MockServer::start().await;
        let state_dir = tempdir("check-run-client");
        let (client, _cfg) = client_for(&server, &state_dir);
        mount_create_raw(&server, status, "err").await;
        let err = create_in_progress(&client, OWNER, REPO, SHA, None)
            .await
            .expect_err("error status surfaces");
        assert_eq!(err.class(), class, "status {status}");
        assert_eq!(
            count_requests(&server, "POST", CREATE_PATH).await,
            1,
            "status {status}: client must never retry"
        );
        if status == 429 {
            // Drift from the design pin: on this base the transport
            // already types POST 429 as RateLimited (D-RA mirror
            // landed), so the 60s floor surfaces instead of None.
            assert_eq!(err.retry_after(), Some(Duration::from_secs(60)));
        }
    }
}

#[tokio::test]
async fn create_conflict_and_locked_are_retryable() {
    for status in [409_u16, 423] {
        let server = MockServer::start().await;
        let state_dir = tempdir("check-run-client");
        let (client, _cfg) = client_for(&server, &state_dir);
        mount_create_raw(&server, status, "err").await;
        let err = create_in_progress(&client, OWNER, REPO, SHA, None)
            .await
            .expect_err("error status surfaces");
        assert_eq!(
            err.class(),
            CheckLaneErrorClass::Retryable,
            "status {status} must retry instead of abandoning as Validation"
        );
    }
}

// ---------------------------------------------------------------------------
// C05–C10 complete / voice / validation
// ---------------------------------------------------------------------------

/// PV-04 (settled): GitHub accepts `neutral` completions
/// (200 `completed/neutral`), so all five wire values stand.
#[tokio::test]
async fn c05_complete_happy_all_conclusions_pv04() {
    let server = MockServer::start().await;
    let state_dir = tempdir("check-run-client");
    let (client, cfg) = client_for(&server, &state_dir);
    mount_patch(
        &server,
        &run_path(88),
        200,
        run_row(88, "completed", Some("success"), None),
    )
    .await;

    let cases: [(CheckConclusion, &str); 5] = [
        (CheckConclusion::Success, "success"),
        (CheckConclusion::Failure, "failure"),
        (CheckConclusion::Neutral, "neutral"),
        (CheckConclusion::Cancelled, "cancelled"),
        (CheckConclusion::TimedOut, "timed_out"),
    ];
    for (conclusion, wire) in cases {
        let detail = complete_check_run(
            &client,
            &cfg,
            OWNER,
            REPO,
            88,
            conclusion,
            &output("Review passed", "all good"),
            CheckRunTimestamps::default(),
        )
        .await
        .unwrap_or_else(|err| panic!("complete {wire}: {err:?}"));
        assert_eq!(detail.id, Some(88));
    }

    let reqs = requests_to(&server, &run_path(88)).await;
    assert_eq!(reqs.len(), 5);
    for (req, (_conclusion, wire)) in reqs.iter().zip(cases.iter()) {
        let body: serde_json::Value =
            serde_json::from_slice(&req.body).expect("request body is JSON");
        assert_eq!(key_set(&body), ["conclusion", "output", "status"]);
        assert_eq!(body["status"], "completed");
        assert_eq!(body["conclusion"], *wire);
        assert_eq!(key_set(&body["output"]), ["summary", "title"]);
        assert_eq!(body["output"]["title"], "Review passed");
        assert_eq!(body["output"]["summary"], "all good");
        let raw = String::from_utf8(req.body.clone()).expect("body is UTF-8");
        assert!(!raw.contains("annotations"), "annotations leaked: {raw}");
    }
}

#[tokio::test]
async fn c06_complete_with_text() {
    let server = MockServer::start().await;
    let state_dir = tempdir("check-run-client");
    let (client, cfg) = client_for(&server, &state_dir);
    mount_patch(
        &server,
        &run_path(89),
        200,
        run_row(89, "completed", Some("failure"), None),
    )
    .await;
    let mut out = output("Review failed", "see text");
    out.text = Some("full details here".to_string());
    complete_check_run(
        &client,
        &cfg,
        OWNER,
        REPO,
        89,
        CheckConclusion::Failure,
        &out,
        CheckRunTimestamps::default(),
    )
    .await
    .expect("complete succeeds");
    let bodies = bodies_json(&server, "PATCH", &run_path(89)).await;
    assert_eq!(bodies.len(), 1);
    assert_eq!(key_set(&bodies[0]["output"]), ["summary", "text", "title"]);
    assert_eq!(bodies[0]["output"]["text"], "full details here");
}

/// PV-10 (settled): the client gates stay normative where the
/// server is asymmetric — summary over 65,535B is a server 422,
/// text over 65,535B is silently truncated server-side, and
/// title has no server cap ≤1000 chars. Each subcase still
/// rejects pre-HTTP here (the mock would answer 200 if sent).
#[tokio::test]
async fn c07_complete_pre_http_validation() {
    let cases: Vec<CheckRunOutput> = vec![
        output("ok", &exact_bytes(65_536)),
        CheckRunOutput {
            title: "ok".to_string(),
            summary: "fine".to_string(),
            text: Some(exact_bytes(65_536)),
        },
        output(&"t".repeat(256), "fine"),
        output("ok", ""),
    ];
    for out in cases {
        let server = MockServer::start().await;
        let state_dir = tempdir("check-run-client");
        let (client, cfg) = client_for(&server, &state_dir);
        mount_patch(
            &server,
            &run_path(90),
            200,
            run_row(90, "completed", Some("success"), None),
        )
        .await;
        let err = complete_check_run(
            &client,
            &cfg,
            OWNER,
            REPO,
            90,
            CheckConclusion::Success,
            &out,
            CheckRunTimestamps::default(),
        )
        .await
        .expect_err("invalid output rejected");
        assert!(
            matches!(err, CheckClientError::Validation(_)),
            "{err:?} (title chars {}, summary {} bytes)",
            out.title.chars().count(),
            out.summary.len()
        );
        assert_eq!(
            recorded(&server).await.len(),
            0,
            "request sent despite rejection"
        );
    }
}

/// PV-10 (settled): per-field caps proven — summary and text at
/// 65,535B each are accepted together server-side. The 255-`é`
/// title also proves byte-not-char counting and that the PrTitle
/// 256-byte channel is not reused.
#[tokio::test]
async fn c08_boundary_sizes_accepted_pv10() {
    let server = MockServer::start().await;
    let state_dir = tempdir("check-run-client");
    let (client, cfg) = client_for(&server, &state_dir);
    mount_patch(
        &server,
        &run_path(91),
        200,
        run_row(91, "completed", Some("success"), None),
    )
    .await;
    let out = CheckRunOutput {
        title: "é".repeat(255),
        summary: exact_bytes(65_535),
        text: Some(exact_bytes(65_535)),
    };
    complete_check_run(
        &client,
        &cfg,
        OWNER,
        REPO,
        91,
        CheckConclusion::Success,
        &out,
        CheckRunTimestamps::default(),
    )
    .await
    .expect("boundary sizes accepted");
    let bodies = bodies_json(&server, "PATCH", &run_path(91)).await;
    assert_eq!(bodies.len(), 1);
    let sent = &bodies[0]["output"];
    assert_eq!(sent["summary"].as_str().expect("summary").len(), 65_535);
    assert_eq!(sent["text"].as_str().expect("text").len(), 65_535);
    assert_eq!(sent["title"].as_str().expect("title").chars().count(), 255);
}

#[tokio::test]
async fn c09_voice_gate_pre_http() {
    let cases: Vec<CheckRunOutput> = vec![
        output("ok title", "contains secretword here"),
        CheckRunOutput {
            title: "ok title".to_string(),
            summary: "fine".to_string(),
            text: Some("secretword in text".to_string()),
        },
        output("secretword verdict", "fine"),
    ];
    for out in cases {
        let server = MockServer::start().await;
        let state_dir = tempdir("check-run-client");
        let (client, mut cfg) = client_for(&server, &state_dir);
        cfg.comment_forbidden_strings = vec!["secretword".to_string()];
        mount_patch(
            &server,
            &run_path(92),
            200,
            run_row(92, "completed", Some("success"), None),
        )
        .await;
        let err = complete_check_run(
            &client,
            &cfg,
            OWNER,
            REPO,
            92,
            CheckConclusion::Success,
            &out,
            CheckRunTimestamps::default(),
        )
        .await
        .expect_err("forbidden term rejected");
        assert!(matches!(err, CheckClientError::Validation(_)), "{err:?}");
        assert_eq!(
            recorded(&server).await.len(),
            0,
            "request sent despite rejection"
        );
    }
}

/// PV-01 (settled): re-PATCHing a completed run answers 200 and
/// flips the conclusion (`completed_at` unchanged). Callers need
/// not GET-first for GitHub reasons.
#[tokio::test]
async fn c10_complete_twice_pv01() {
    let server = MockServer::start().await;
    let state_dir = tempdir("check-run-client");
    let (client, cfg) = client_for(&server, &state_dir);
    Mock::given(method("PATCH"))
        .and(path(run_path(66)))
        .respond_with(ResponseTemplate::new(200).set_body_json(run_row(
            66,
            "completed",
            Some("success"),
            None,
        )))
        .with_priority(1)
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path(run_path(66)))
        .respond_with(ResponseTemplate::new(200).set_body_json(run_row(
            66,
            "completed",
            Some("failure"),
            None,
        )))
        .with_priority(2)
        .mount(&server)
        .await;

    complete_check_run(
        &client,
        &cfg,
        OWNER,
        REPO,
        66,
        CheckConclusion::Success,
        &output("t", "s"),
        CheckRunTimestamps::default(),
    )
    .await
    .expect("first complete succeeds");
    let second = complete_check_run(
        &client,
        &cfg,
        OWNER,
        REPO,
        66,
        CheckConclusion::Failure,
        &output("t2", "s2"),
        CheckRunTimestamps::default(),
    )
    .await
    .expect("second complete succeeds (PV-01 settled)");
    assert_eq!(second.conclusion.as_deref(), Some("failure"));
}

#[tokio::test]
async fn c11_get_check_run() {
    let server = MockServer::start().await;
    let state_dir = tempdir("check-run-client");
    let (client, _cfg) = client_for(&server, &state_dir);
    Mock::given(method("GET"))
        .and(path(run_path(101)))
        .respond_with(ResponseTemplate::new(200).set_body_json(run_row(
            101,
            "completed",
            Some("neutral"),
            Some(app_json(7)),
        )))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(run_path(999)))
        .respond_with(ResponseTemplate::new(404).set_body_string("Not Found"))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(run_path(500)))
        .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
        .mount(&server)
        .await;

    let detail = get_check_run(&client, OWNER, REPO, 101)
        .await
        .expect("get succeeds")
        .expect("run present");
    assert_eq!(detail.id, Some(101));
    assert_eq!(detail.conclusion.as_deref(), Some("neutral"));
    assert_eq!(detail.app_id, Some(7));
    assert!(detail.started_at.is_some());

    let missing = get_check_run(&client, OWNER, REPO, 999)
        .await
        .expect("404 maps to Ok");
    assert!(missing.is_none());

    let err = get_check_run(&client, OWNER, REPO, 500)
        .await
        .expect_err("500 surfaces");
    assert_eq!(err.class(), CheckLaneErrorClass::Retryable);
}

// ---------------------------------------------------------------------------
// C12–C22 list / adopt
// ---------------------------------------------------------------------------

/// PV-07 (settled): list query semantics (`filter=all` +
/// client-side filtering) validated. `status`/`filter` are
/// honoured server-side too, but correctness here never depends
/// on server predicates.
#[tokio::test]
async fn c12_create_or_adopt_absent_creates_pv07() {
    let server = MockServer::start().await;
    let state_dir = tempdir("check-run-client");
    let (client, _cfg) = client_for(&server, &state_dir);
    mount_list(&server, 200, list_body(vec![])).await;
    mount_create(&server, 201, run_row(4242, "in_progress", None, None)).await;

    let outcome = create_or_adopt(&client, OWNER, REPO, SHA, Some(999), None)
        .await
        .expect("create-or-adopt succeeds");
    match outcome {
        CreateOutcome::Created(detail) => assert_eq!(detail.id, Some(4242)),
        CreateOutcome::Adopted(detail) => panic!("expected Created, got Adopted {detail:?}"),
    }
    let reqs = recorded(&server).await;
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].method.as_str(), "GET", "list first");
    assert_eq!(reqs[1].method.as_str(), "POST", "then create");
}

/// PV-07/PV-08 (settled): adoption keys on name+sha+status plus
/// `app.id`; list rows carry the app object server-side.
#[tokio::test]
async fn c13_create_or_adopt_present_adopts_pv07_pv08() {
    let server = MockServer::start().await;
    let state_dir = tempdir("check-run-client");
    let (client, _cfg) = client_for(&server, &state_dir);
    mount_list(&server, 200, list_body(vec![own_live(7)])).await;

    let outcome = create_or_adopt(&client, OWNER, REPO, SHA, Some(999), None)
        .await
        .expect("adopt succeeds");
    match outcome {
        CreateOutcome::Adopted(detail) => assert_eq!(detail.id, Some(7)),
        CreateOutcome::Created(detail) => panic!("expected Adopted, got Created {detail:?}"),
    }
    assert_eq!(count_requests(&server, "POST", CREATE_PATH).await, 0);
}

#[tokio::test]
async fn c14_bare_create_issues_no_get() {
    let server = MockServer::start().await;
    let state_dir = tempdir("check-run-client");
    let (client, _cfg) = client_for(&server, &state_dir);
    mount_create(&server, 201, run_row(4244, "in_progress", None, None)).await;
    create_in_progress(&client, OWNER, REPO, SHA, None)
        .await
        .expect("bare create succeeds");
    let reqs = recorded(&server).await;
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].method.as_str(), "POST");
}

/// PV-07 (settled 2026-12-21): recovery composes list-first adoption, so
/// a POST that 500s after creating upstream adopts on the next
/// call without a second POST.
#[tokio::test]
async fn c15_post_500_then_adopt_pv07() {
    let server = MockServer::start().await;
    let state_dir = tempdir("check-run-client");
    let (client, _cfg) = client_for(&server, &state_dir);
    Mock::given(method("GET"))
        .and(path(list_path()))
        .and(query_param("filter", "all"))
        .and(query_param("per_page", "100"))
        .respond_with(ResponseTemplate::new(200).set_body_json(list_body(vec![])))
        .with_priority(1)
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(list_path()))
        .and(query_param("filter", "all"))
        .and(query_param("per_page", "100"))
        .respond_with(ResponseTemplate::new(200).set_body_json(list_body(vec![own_live(9)])))
        .with_priority(2)
        .mount(&server)
        .await;
    mount_create_raw(&server, 500, "boom").await;

    let err = create_or_adopt(&client, OWNER, REPO, SHA, Some(999), None)
        .await
        .expect_err("first call fails at the POST");
    assert_eq!(err.class(), CheckLaneErrorClass::Retryable);

    let outcome = create_or_adopt(&client, OWNER, REPO, SHA, Some(999), None)
        .await
        .expect("second call adopts");
    match outcome {
        CreateOutcome::Adopted(detail) => assert_eq!(detail.id, Some(9)),
        CreateOutcome::Created(detail) => panic!("expected Adopted, got Created {detail:?}"),
    }
    assert_eq!(
        count_requests(&server, "POST", CREATE_PATH).await,
        1,
        "exactly one POST across both calls"
    );
}

/// PV-07/PV-08 (settled 2026-12-21): the filter keeps only own-app,
/// own-name, own-sha, queued/in-progress rows.
#[tokio::test]
async fn c16_adopt_filter_mix_pv07_pv08() {
    let server = MockServer::start().await;
    let state_dir = tempdir("check-run-client");
    let (client, _cfg) = client_for(&server, &state_dir);
    let rows = vec![
        run_row(31, "in_progress", None, Some(app_json(111))),
        run_row(32, "completed", Some("success"), Some(app_json(999))),
        own_live(11),
        run_row(33, "weird", None, Some(app_json(999))),
    ];
    mount_list(&server, 200, list_body(rows)).await;

    let outcome = list_adopt(&client, OWNER, REPO, SHA, Some(999))
        .await
        .expect("list-adopt succeeds");
    match outcome {
        AdoptOutcome::Adopted(detail) => {
            assert_eq!(detail.id, Some(11));
            assert_eq!(detail.app_id, Some(999));
            assert_eq!(detail.app_slug.as_deref(), Some("caduceus"));
        }
        other => panic!("expected Adopted(11), got {other:?}"),
    }
}

/// PV-07 (settled 2026-12-21): Link pagination carries the credential to
/// numeric-URL pages via the identity hint.
#[tokio::test]
async fn c17_adopt_pagination_keeps_auth_pv07() {
    let server = MockServer::start().await;
    let state_dir = tempdir("check-run-client");
    let (client, _cfg) = client_for(&server, &state_dir);
    let page2_path = format!("/repositories/12345/commits/{SHA}/check-runs");
    let page2_url = format!(
        "{}{page2_path}?filter=all&per_page=100&page=2",
        server.uri()
    );
    Mock::given(method("GET"))
        .and(path(list_path()))
        .and(query_param("filter", "all"))
        .and(query_param("per_page", "100"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(list_body(vec![run_row(
                    41,
                    "completed",
                    Some("failure"),
                    Some(app_json(999)),
                )]))
                .insert_header("link", format!("<{page2_url}>; rel=\"next\"")),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(page2_path.clone()))
        .and(query_param("page", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(list_body(vec![own_live(21)])))
        .mount(&server)
        .await;

    let outcome = list_adopt(&client, OWNER, REPO, SHA, Some(999))
        .await
        .expect("paginated adopt succeeds");
    match outcome {
        AdoptOutcome::Adopted(detail) => assert_eq!(detail.id, Some(21)),
        other => panic!("expected Adopted(21), got {other:?}"),
    }
    let page2_reqs = requests_to(&server, &page2_path).await;
    assert_eq!(page2_reqs.len(), 1);
    assert_eq!(
        authorization_of(&page2_reqs[0]).as_deref(),
        Some(format!("Bearer {STATIC_TOKEN}").as_str()),
        "page 2 must carry the credential"
    );
}

/// PV-07 (settled 2026-12-21): multiple candidates surface sorted by id.
#[tokio::test]
async fn c18_adopt_ambiguous_sorted_pv07() {
    let server = MockServer::start().await;
    let state_dir = tempdir("check-run-client");
    let (client, _cfg) = client_for(&server, &state_dir);
    mount_list(&server, 200, list_body(vec![own_live(8), own_live(3)])).await;
    let outcome = list_adopt(&client, OWNER, REPO, SHA, Some(999))
        .await
        .expect("list-adopt succeeds");
    match outcome {
        AdoptOutcome::Ambiguous(rows) => {
            let ids: Vec<Option<u64>> = rows.iter().map(|r| r.id).collect();
            assert_eq!(ids, [Some(3), Some(8)]);
        }
        other => panic!("expected Ambiguous, got {other:?}"),
    }
}

/// PV-07 (settled 2026-12-21): a completed-only own run is Absent, so
/// create-or-adopt POSTs a fresh run.
#[tokio::test]
async fn c19_adopt_completed_only_is_absent_pv07() {
    let done = || run_row(51, "completed", Some("failure"), Some(app_json(999)));
    {
        let server = MockServer::start().await;
        let state_dir = tempdir("check-run-client");
        let (client, _cfg) = client_for(&server, &state_dir);
        mount_list(&server, 200, list_body(vec![done()])).await;
        let outcome = list_adopt(&client, OWNER, REPO, SHA, Some(999))
            .await
            .expect("list-adopt succeeds");
        assert!(matches!(outcome, AdoptOutcome::Absent), "{outcome:?}");
    }
    {
        let server = MockServer::start().await;
        let state_dir = tempdir("check-run-client");
        let (client, _cfg) = client_for(&server, &state_dir);
        mount_list(&server, 200, list_body(vec![done()])).await;
        mount_create(&server, 201, run_row(77, "in_progress", None, None)).await;
        let outcome = create_or_adopt(&client, OWNER, REPO, SHA, Some(999), None)
            .await
            .expect("fresh create succeeds");
        match outcome {
            CreateOutcome::Created(detail) => assert_eq!(detail.id, Some(77)),
            CreateOutcome::Adopted(detail) => {
                panic!("expected Created, got Adopted {detail:?}")
            }
        }
        assert_eq!(count_requests(&server, "POST", CREATE_PATH).await, 1);
    }
}

/// PV-08 (settled): list rows carry `app.id`/`app.slug`. With
/// `own_app_id = Some`, other-app and app-less rows are excluded;
/// with `None`, name+sha+status alone decide.
#[tokio::test]
async fn c20_app_id_filter_pv08() {
    // A: other-app row only, Some(6214891) → Absent.
    {
        let server = MockServer::start().await;
        let state_dir = tempdir("check-run-client");
        let (client, _cfg) = client_for(&server, &state_dir);
        mount_list(
            &server,
            200,
            list_body(vec![run_row(5, "in_progress", None, Some(app_json(999)))]),
        )
        .await;
        let outcome = list_adopt(&client, OWNER, REPO, SHA, Some(6_214_891))
            .await
            .expect("list-adopt succeeds");
        assert!(matches!(outcome, AdoptOutcome::Absent), "{outcome:?}");
    }
    // B: app-less row → Some excludes, None adopts.
    {
        let server = MockServer::start().await;
        let state_dir = tempdir("check-run-client");
        let (client, _cfg) = client_for(&server, &state_dir);
        mount_list(
            &server,
            200,
            list_body(vec![run_row(6, "in_progress", None, None)]),
        )
        .await;
        let some_outcome = list_adopt(&client, OWNER, REPO, SHA, Some(6_214_891))
            .await
            .expect("list-adopt succeeds");
        assert!(
            matches!(some_outcome, AdoptOutcome::Absent),
            "{some_outcome:?}"
        );
        let none_outcome = list_adopt(&client, OWNER, REPO, SHA, None)
            .await
            .expect("list-adopt succeeds");
        match none_outcome {
            AdoptOutcome::Adopted(detail) => assert_eq!(detail.id, Some(6)),
            other => panic!("expected Adopted(6), got {other:?}"),
        }
    }
    // C: other-app row with None → adopted on name+sha+status.
    {
        let server = MockServer::start().await;
        let state_dir = tempdir("check-run-client");
        let (client, _cfg) = client_for(&server, &state_dir);
        mount_list(
            &server,
            200,
            list_body(vec![run_row(5, "in_progress", None, Some(app_json(999)))]),
        )
        .await;
        let outcome = list_adopt(&client, OWNER, REPO, SHA, None)
            .await
            .expect("list-adopt succeeds");
        match outcome {
            AdoptOutcome::Adopted(detail) => assert_eq!(detail.id, Some(5)),
            other => panic!("expected Adopted(5), got {other:?}"),
        }
    }
}

#[tokio::test]
async fn c21_list_error_mapping() {
    // 500 → Retryable.
    {
        let server = MockServer::start().await;
        let state_dir = tempdir("check-run-client");
        let (client, _cfg) = client_for(&server, &state_dir);
        mount_list(&server, 500, serde_json::json!({ "message": "boom" })).await;
        let err = list_check_runs_for_head(&client, OWNER, REPO, SHA)
            .await
            .expect_err("500 surfaces");
        assert_eq!(err.class(), CheckLaneErrorClass::Retryable);
    }
    // 403 (plain, no rate-limit shape) → Forbidden.
    {
        let server = MockServer::start().await;
        let state_dir = tempdir("check-run-client");
        let (client, _cfg) = client_for(&server, &state_dir);
        Mock::given(method("GET"))
            .and(path(list_path()))
            .respond_with(ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;
        let err = list_check_runs_for_head(&client, OWNER, REPO, SHA)
            .await
            .expect_err("403 surfaces");
        assert_eq!(err.class(), CheckLaneErrorClass::Forbidden);
    }
    // 429 with x-ratelimit-reset ≈ now+30 → Retryable + window.
    {
        let server = MockServer::start().await;
        let state_dir = tempdir("check-run-client");
        let (client, _cfg) = client_for(&server, &state_dir);
        let reset = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock after epoch")
            .as_secs()
            + 30;
        Mock::given(method("GET"))
            .and(path(list_path()))
            .respond_with(
                ResponseTemplate::new(429)
                    .insert_header("x-ratelimit-reset", reset.to_string())
                    .insert_header("x-ratelimit-limit", "5000")
                    .set_body_string("API rate limit exceeded"),
            )
            .mount(&server)
            .await;
        let err = list_check_runs_for_head(&client, OWNER, REPO, SHA)
            .await
            .expect_err("429 surfaces");
        assert_eq!(err.class(), CheckLaneErrorClass::Retryable);
        let retry_after = err.retry_after().expect("typed rate limit carries a delay");
        assert!(
            retry_after >= Duration::from_secs(25) && retry_after <= Duration::from_secs(30),
            "retry_after {retry_after:?} outside [25s, 30s]"
        );
    }
}

#[tokio::test]
async fn c22_list_page_cap_is_error_not_truncation() {
    let server = MockServer::start().await;
    let state_dir = tempdir("check-run-client");
    let (client, _cfg) = client_for(&server, &state_dir);
    let numeric = |page: u64| {
        format!(
            "{}/repositories/999/commits/{SHA}/check-runs?filter=all&per_page=100&page={page}",
            server.uri()
        )
    };
    Mock::given(method("GET"))
        .and(path(list_path()))
        .and(query_param("filter", "all"))
        .and(query_param("per_page", "100"))
        .and(query_param_is_missing("page"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(list_body(vec![]))
                .insert_header("link", format!("<{}>; rel=\"next\"", numeric(2))),
        )
        .mount(&server)
        .await;
    for page in 2..=21u64 {
        let mut template = ResponseTemplate::new(200).set_body_json(list_body(vec![]));
        if page < 21 {
            template =
                template.insert_header("link", format!("<{}>; rel=\"next\"", numeric(page + 1)));
        }
        Mock::given(method("GET"))
            .and(path(format!("/repositories/999/commits/{SHA}/check-runs")))
            .and(query_param("page", page.to_string()))
            .respond_with(template)
            .mount(&server)
            .await;
    }

    let err = list_check_runs_for_head(&client, OWNER, REPO, SHA)
        .await
        .expect_err("page cap errors");
    assert_eq!(err.class(), CheckLaneErrorClass::Transport);
    assert!(
        err.to_string().contains("page cap"),
        "message names the cap: {err}"
    );
    let gets = recorded(&server)
        .await
        .iter()
        .filter(|r| r.method.as_str() == "GET")
        .count();
    assert_eq!(gets, 20, "exactly the capped page count was fetched");
}

// ---------------------------------------------------------------------------
// C23–C28 App-auth transport behaviour
// ---------------------------------------------------------------------------

#[tokio::test]
async fn c23_app_post_401_refreshes_once() {
    let server = MockServer::start().await;
    let state_dir = tempdir("check-run-client");
    let (client, _cfg) = app_client_pair(&state_dir, &server.uri());
    mock_exchange_sequence(&server, &[TOKEN_1, TOKEN_2]).await;
    Mock::given(method("POST"))
        .and(path(CREATE_PATH))
        .and(header("authorization", format!("Bearer {TOKEN_1}")))
        .respond_with(ResponseTemplate::new(401).set_body_string("Bad credentials"))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(CREATE_PATH))
        .and(header("authorization", format!("Bearer {TOKEN_2}")))
        .respond_with(ResponseTemplate::new(201).set_body_json(run_row(
            4242,
            "in_progress",
            None,
            None,
        )))
        .mount(&server)
        .await;

    let detail = create_in_progress(&client, OWNER, REPO, SHA, None)
        .await
        .expect("refresh-replay succeeds");
    assert_eq!(detail.id, Some(4242));
    assert_eq!(exchange_count(&server).await, 2);
    let posts = requests_to(&server, CREATE_PATH).await;
    assert_eq!(posts.len(), 2);
    assert_eq!(posts[0].body, posts[1].body, "replayed body byte-identical");
    assert_eq!(
        authorization_of(&posts[0]).as_deref(),
        Some(format!("Bearer {TOKEN_1}").as_str())
    );
    assert_eq!(
        authorization_of(&posts[1]).as_deref(),
        Some(format!("Bearer {TOKEN_2}").as_str())
    );
}

#[tokio::test]
async fn c24_app_second_401_is_terminal() {
    let server = MockServer::start().await;
    let state_dir = tempdir("check-run-client");
    let (client, _cfg) = app_client_pair(&state_dir, &server.uri());
    mock_exchange_sequence(&server, &[TOKEN_1, TOKEN_2]).await;
    Mock::given(method("POST"))
        .and(path(CREATE_PATH))
        .and(header("authorization", format!("Bearer {TOKEN_1}")))
        .respond_with(ResponseTemplate::new(401).set_body_string("Bad credentials"))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(CREATE_PATH))
        .and(header("authorization", format!("Bearer {TOKEN_2}")))
        .respond_with(ResponseTemplate::new(401).set_body_string("Bad credentials"))
        .mount(&server)
        .await;

    let err = create_in_progress(&client, OWNER, REPO, SHA, None)
        .await
        .expect_err("second 401 surfaces");
    assert_eq!(err.class(), CheckLaneErrorClass::Unauthorized);
    assert_eq!(
        count_requests(&server, "POST", CREATE_PATH).await,
        2,
        "no loop"
    );
    assert_eq!(exchange_count(&server).await, 2);
}

#[tokio::test]
async fn c25_static_401_has_no_refresh() {
    let server = MockServer::start().await;
    let state_dir = tempdir("check-run-client");
    let (client, _cfg) = client_for(&server, &state_dir);
    mount_create_raw(&server, 401, "Bad credentials").await;
    let err = create_in_progress(&client, OWNER, REPO, SHA, None)
        .await
        .expect_err("static 401 surfaces immediately");
    assert_eq!(err.class(), CheckLaneErrorClass::Unauthorized);
    assert_eq!(count_requests(&server, "POST", CREATE_PATH).await, 1);
    let exchanges = recorded(&server)
        .await
        .iter()
        .filter(|r| r.url.path().contains("access_tokens"))
        .count();
    assert_eq!(exchanges, 0);
}

#[tokio::test]
async fn c26_app_patch_401_refreshes_once() {
    let server = MockServer::start().await;
    let state_dir = tempdir("check-run-client");
    let (client, cfg) = app_client_pair(&state_dir, &server.uri());
    mock_exchange_sequence(&server, &[TOKEN_1, TOKEN_2]).await;
    Mock::given(method("PATCH"))
        .and(path(run_path(93)))
        .and(header("authorization", format!("Bearer {TOKEN_1}")))
        .respond_with(ResponseTemplate::new(401).set_body_string("Bad credentials"))
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path(run_path(93)))
        .and(header("authorization", format!("Bearer {TOKEN_2}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(run_row(
            93,
            "completed",
            Some("success"),
            None,
        )))
        .mount(&server)
        .await;

    complete_check_run(
        &client,
        &cfg,
        OWNER,
        REPO,
        93,
        CheckConclusion::Success,
        &output("t", "s"),
        CheckRunTimestamps::default(),
    )
    .await
    .expect("refresh-replay completes");
    assert_eq!(exchange_count(&server).await, 2);
    let patches = requests_to(&server, &run_path(93)).await;
    assert_eq!(patches.len(), 2);
    assert_eq!(
        patches[0].body, patches[1].body,
        "replayed body byte-identical"
    );
}

#[tokio::test]
async fn c27_app_get_list_401_refreshes_and_drops_etag() {
    let server = MockServer::start().await;
    let state_dir = tempdir("check-run-client");
    let (client, _cfg) = app_client_pair(&state_dir, &server.uri());
    mock_exchange_sequence(&server, &[TOKEN_1, TOKEN_2]).await;
    Mock::given(method("GET"))
        .and(path(list_path()))
        .and(query_param("filter", "all"))
        .and(header("authorization", format!("Bearer {TOKEN_1}")))
        .respond_with(ResponseTemplate::new(401).set_body_string("Bad credentials"))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(list_path()))
        .and(query_param("filter", "all"))
        .and(header("authorization", format!("Bearer {TOKEN_2}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(list_body(vec![])))
        .mount(&server)
        .await;

    let outcome = list_adopt(&client, OWNER, REPO, SHA, Some(999))
        .await
        .expect("refresh-replay lists");
    assert!(matches!(outcome, AdoptOutcome::Absent), "{outcome:?}");
    assert_eq!(exchange_count(&server).await, 2);
    let gets = requests_to(&server, &list_path()).await;
    assert_eq!(gets.len(), 2);
    assert!(
        header_of(&gets[1], "if-none-match").is_none(),
        "replay must not reuse the pre-refresh conditional entry"
    );
}

#[tokio::test]
async fn c28_app_mint_reused_across_create_and_complete() {
    let server = MockServer::start().await;
    let state_dir = tempdir("check-run-client");
    let (client, cfg) = app_client_pair(&state_dir, &server.uri());
    mock_exchange_sequence(&server, &[TOKEN_1]).await;
    mount_create(&server, 201, run_row(94, "in_progress", None, None)).await;
    mount_patch(
        &server,
        &run_path(94),
        200,
        run_row(94, "completed", Some("success"), None),
    )
    .await;

    create_in_progress(&client, OWNER, REPO, SHA, None)
        .await
        .expect("create succeeds");
    complete_check_run(
        &client,
        &cfg,
        OWNER,
        REPO,
        94,
        CheckConclusion::Success,
        &output("t", "s"),
        CheckRunTimestamps::default(),
    )
    .await
    .expect("complete succeeds");

    assert_eq!(
        exchange_count(&server).await,
        1,
        "one mint across the sequence"
    );
    let reqs = recorded(&server).await;
    let checks_calls: Vec<&Request> = reqs
        .iter()
        .filter(|r| r.url.path() == CREATE_PATH || r.url.path() == run_path(94))
        .collect();
    assert_eq!(checks_calls.len(), 2);
    for req in checks_calls {
        assert_eq!(
            authorization_of(req).as_deref(),
            Some(format!("Bearer {TOKEN_1}").as_str()),
            "installation token reused, never the JWT"
        );
    }
}

// ---------------------------------------------------------------------------
// C29–C36 supersede / errors / malformed / headers / fork surface
// ---------------------------------------------------------------------------

#[tokio::test]
async fn c29_supersede_template() {
    // With successor.
    {
        let server = MockServer::start().await;
        let state_dir = tempdir("check-run-client");
        let (client, cfg) = client_for(&server, &state_dir);
        mount_patch(
            &server,
            &run_path(55),
            200,
            run_row(55, "completed", Some("neutral"), None),
        )
        .await;
        supersede_complete(
            &client,
            &cfg,
            OWNER,
            REPO,
            55,
            Some(SHA2),
            CheckConclusion::Neutral,
        )
        .await
        .expect("supersede completes");
        let bodies = bodies_json(&server, "PATCH", &run_path(55)).await;
        assert_eq!(bodies.len(), 1);
        assert_eq!(bodies[0]["conclusion"], "neutral");
        assert_eq!(bodies[0]["output"]["title"], "Superseded");
        let summary = bodies[0]["output"]["summary"].as_str().expect("summary");
        assert!(summary.contains(SHA2), "summary names successor: {summary}");
        assert!(bodies[0]["output"].get("text").is_none(), "no text key");
    }
    // Orphan sweep (no successor recorded).
    {
        let server = MockServer::start().await;
        let state_dir = tempdir("check-run-client");
        let (client, cfg) = client_for(&server, &state_dir);
        mount_patch(
            &server,
            &run_path(56),
            200,
            run_row(56, "completed", Some("neutral"), None),
        )
        .await;
        supersede_complete(
            &client,
            &cfg,
            OWNER,
            REPO,
            56,
            None,
            CheckConclusion::Neutral,
        )
        .await
        .expect("supersede completes");
        let bodies = bodies_json(&server, "PATCH", &run_path(56)).await;
        assert_eq!(bodies.len(), 1);
        let summary = bodies[0]["output"]["summary"].as_str().expect("summary");
        assert!(
            summary.contains("no successor recorded"),
            "orphan wording: {summary}"
        );
        assert!(bodies[0]["output"].get("text").is_none(), "no text key");
    }
}

#[tokio::test]
async fn c30_complete_error_mapping() {
    let cases: [(u16, CheckLaneErrorClass); 3] = [
        (404, CheckLaneErrorClass::NotFound),
        (422, CheckLaneErrorClass::Validation),
        (500, CheckLaneErrorClass::Retryable),
    ];
    for (status, class) in cases {
        let server = MockServer::start().await;
        let state_dir = tempdir("check-run-client");
        let (client, cfg) = client_for(&server, &state_dir);
        mount_patch(
            &server,
            &run_path(95),
            status,
            serde_json::json!({ "message": "err" }),
        )
        .await;
        let err = complete_check_run(
            &client,
            &cfg,
            OWNER,
            REPO,
            95,
            CheckConclusion::Failure,
            &output("t", "s"),
            CheckRunTimestamps::default(),
        )
        .await
        .expect_err("error surfaces");
        assert_eq!(err.class(), class, "status {status}");
    }
}

/// PV-06 (settled): create accepts 201 only (and still requires
/// a body carrying `id`); complete demands exactly 200.
/// Non-JSON and id-less 2xx bodies are malformed either way.
#[tokio::test]
async fn c31_malformed_success_responses_pv06() {
    // 201 with no id.
    {
        let server = MockServer::start().await;
        let state_dir = tempdir("check-run-client");
        let (client, _cfg) = client_for(&server, &state_dir);
        mount_create(&server, 201, serde_json::json!({})).await;
        let err = create_in_progress(&client, OWNER, REPO, SHA, None)
            .await
            .expect_err("id-less 201 is malformed");
        assert!(
            matches!(err, CheckClientError::MalformedResponse(_)),
            "{err:?}"
        );
        assert_eq!(err.class(), CheckLaneErrorClass::Transport);
    }
    // 201 with non-JSON body.
    {
        let server = MockServer::start().await;
        let state_dir = tempdir("check-run-client");
        let (client, _cfg) = client_for(&server, &state_dir);
        mount_create_raw(&server, 201, "not json").await;
        let err = create_in_progress(&client, OWNER, REPO, SHA, None)
            .await
            .expect_err("non-JSON 201 is malformed");
        assert!(
            matches!(err, CheckClientError::MalformedResponse(_)),
            "{err:?}"
        );
        assert_eq!(err.class(), CheckLaneErrorClass::Transport);
    }
    // PATCH answering 201 (valid detail) — complete demands 200.
    {
        let server = MockServer::start().await;
        let state_dir = tempdir("check-run-client");
        let (client, cfg) = client_for(&server, &state_dir);
        mount_patch(
            &server,
            &run_path(96),
            201,
            run_row(96, "completed", Some("success"), None),
        )
        .await;
        let err = complete_check_run(
            &client,
            &cfg,
            OWNER,
            REPO,
            96,
            CheckConclusion::Success,
            &output("t", "s"),
            CheckRunTimestamps::default(),
        )
        .await
        .expect_err("201 on complete is malformed");
        assert!(
            matches!(err, CheckClientError::MalformedResponse(_)),
            "{err:?}"
        );
        assert_eq!(err.class(), CheckLaneErrorClass::Transport);
    }
}

#[tokio::test]
async fn c32_unknown_status_row_is_ignored() {
    let server = MockServer::start().await;
    let state_dir = tempdir("check-run-client");
    let (client, _cfg) = client_for(&server, &state_dir);
    mount_list(
        &server,
        200,
        list_body(vec![run_row(61, "weird", None, Some(app_json(999)))]),
    )
    .await;
    let outcome = list_adopt(&client, OWNER, REPO, SHA, Some(999))
        .await
        .expect("unknown status is not malformed");
    assert!(matches!(outcome, AdoptOutcome::Absent), "{outcome:?}");
}

/// D-RA pin: a PATCH 429 carrying `Retry-After` surfaces the
/// server delay. On this base the transport already types it
/// (the mirror landed before this branch); if the scoped-method
/// fallback is ever taken instead, this flips to `None`.
#[tokio::test]
async fn c33_patch_429_honours_retry_after() {
    let server = MockServer::start().await;
    let state_dir = tempdir("check-run-client");
    let (client, cfg) = client_for(&server, &state_dir);
    Mock::given(method("PATCH"))
        .and(path(run_path(97)))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "30")
                .insert_header("x-ratelimit-limit", "5000")
                .set_body_string("API rate limit exceeded"),
        )
        .mount(&server)
        .await;
    let err = complete_check_run(
        &client,
        &cfg,
        OWNER,
        REPO,
        97,
        CheckConclusion::Failure,
        &output("t", "s"),
        CheckRunTimestamps::default(),
    )
    .await
    .expect_err("429 surfaces");
    assert_eq!(err.class(), CheckLaneErrorClass::Retryable);
    assert_eq!(err.retry_after(), Some(Duration::from_secs(30)));
}

#[tokio::test]
async fn c34_every_request_carries_canonical_headers() {
    let server = MockServer::start().await;
    let state_dir = tempdir("check-run-client");
    let (client, cfg) = client_for(&server, &state_dir);
    mount_create(&server, 201, run_row(98, "in_progress", None, None)).await;
    mount_list(&server, 200, list_body(vec![])).await;
    mount_patch(
        &server,
        &run_path(98),
        200,
        run_row(98, "completed", Some("success"), None),
    )
    .await;

    create_in_progress(&client, OWNER, REPO, SHA, None)
        .await
        .expect("create succeeds");
    list_check_runs_for_head(&client, OWNER, REPO, SHA)
        .await
        .expect("list succeeds");
    complete_check_run(
        &client,
        &cfg,
        OWNER,
        REPO,
        98,
        CheckConclusion::Success,
        &output("t", "s"),
        CheckRunTimestamps::default(),
    )
    .await
    .expect("complete succeeds");

    let reqs = recorded(&server).await;
    assert_eq!(reqs.len(), 3);
    for req in &reqs {
        let ua = header_of(req, "user-agent").expect("user-agent present");
        assert!(ua.starts_with("caduceus/"), "UA {ua}");
        assert_eq!(
            header_of(req, "accept").as_deref(),
            Some("application/vnd.github+json")
        );
        assert_eq!(
            header_of(req, "x-github-api-version").as_deref(),
            Some("2022-11-28")
        );
        let auth = authorization_of(req).expect("authorization present");
        assert!(auth.starts_with("Bearer "), "authorization shape: {auth}");
    }
}

/// PV-09 (still provisional: real fork probe unrun): the client
/// surfaces the fork-head outcome faithfully either way (422 →
/// Validation, 201 → Ok); the fork-gate decision itself is
/// separate wiring.
#[tokio::test]
async fn c35_fork_sha_surface_pv09() {
    {
        let server = MockServer::start().await;
        let state_dir = tempdir("check-run-client");
        let (client, _cfg) = client_for(&server, &state_dir);
        mount_create_raw(&server, 422, "Validation Failed").await;
        let err = create_in_progress(&client, OWNER, REPO, SHA, None)
            .await
            .expect_err("422 surfaces");
        assert_eq!(err.class(), CheckLaneErrorClass::Validation);
    }
    {
        let server = MockServer::start().await;
        let state_dir = tempdir("check-run-client");
        let (client, _cfg) = client_for(&server, &state_dir);
        mount_create(&server, 201, run_row(71, "in_progress", None, None)).await;
        let detail = create_in_progress(&client, OWNER, REPO, SHA, None)
            .await
            .expect("201 surfaces as Ok");
        assert_eq!(detail.id, Some(71));
    }
}

/// PV-07 (settled 2026-12-21): ambiguous adoption stops create-or-adopt
/// before any POST.
#[tokio::test]
async fn c36_create_or_adopt_ambiguous_posts_nothing_pv07() {
    let server = MockServer::start().await;
    let state_dir = tempdir("check-run-client");
    let (client, _cfg) = client_for(&server, &state_dir);
    mount_list(&server, 200, list_body(vec![own_live(8), own_live(3)])).await;
    let err = create_or_adopt(&client, OWNER, REPO, SHA, Some(999), None)
        .await
        .expect_err("ambiguous surfaces as error");
    match &err {
        CheckClientError::Ambiguous(rows) => {
            let ids: Vec<Option<u64>> = rows.iter().map(|r| r.id).collect();
            assert_eq!(ids, [Some(3), Some(8)]);
        }
        other => panic!("expected Ambiguous, got {other:?}"),
    }
    assert_eq!(err.class(), CheckLaneErrorClass::Transport);
    assert_eq!(count_requests(&server, "POST", CREATE_PATH).await, 0);
}

/// Fix (5) pin: a successful page reporting
/// `x-ratelimit-remaining: 0` is the final GitHub response, not an
/// error — the body must still parse. Only 403/429 surface the
/// typed rate-limit error (via the transport).
#[tokio::test]
async fn list_200_with_remaining_zero_still_parses_page() {
    let server = MockServer::start().await;
    let state_dir = tempdir("check-run-client");
    let (client, _cfg) = client_for(&server, &state_dir);
    Mock::given(method("GET"))
        .and(path(list_path()))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(list_body(vec![own_live(11), own_live(12)]))
                .insert_header("x-ratelimit-limit", "5000")
                .insert_header("x-ratelimit-remaining", "0")
                .insert_header("x-ratelimit-reset", "0"),
        )
        .mount(&server)
        .await;
    let rows = list_check_runs_for_head(&client, OWNER, REPO, SHA)
        .await
        .expect("200 page parses even when remaining reports 0");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].id, Some(11));
    assert_eq!(rows[1].id, Some(12));
}

#[tokio::test]
async fn list_403_with_remaining_zero_surfaces_rate_limited() {
    let server = MockServer::start().await;
    let state_dir = tempdir("check-run-client");
    let (client, _cfg) = client_for(&server, &state_dir);
    let reset = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after epoch")
        .as_secs()
        + 30;
    Mock::given(method("GET"))
        .and(path(list_path()))
        .respond_with(
            ResponseTemplate::new(403)
                .set_body_string("API rate limit exceeded")
                .insert_header("x-ratelimit-limit", "5000")
                .insert_header("x-ratelimit-remaining", "0")
                .insert_header("x-ratelimit-reset", reset.to_string()),
        )
        .mount(&server)
        .await;
    let err = list_check_runs_for_head(&client, OWNER, REPO, SHA)
        .await
        .expect_err("403 primary limit surfaces");
    assert_eq!(err.class(), CheckLaneErrorClass::Retryable);
    assert!(
        err.retry_after().is_some(),
        "typed rate limit carries a delay: {err:?}"
    );
}

#[tokio::test]
async fn timestamps_create_and_complete_format_utc_seconds() {
    let server = MockServer::start().await;
    let state_dir = tempdir("check-run-client");
    let (client, cfg) = client_for(&server, &state_dir);
    mount_create(&server, 201, run_row(120, "in_progress", None, None)).await;
    mount_patch(
        &server,
        &run_path(120),
        200,
        run_row(120, "completed", Some("success"), None),
    )
    .await;

    let started =
        Utc.with_ymd_and_hms(2026, 9, 7, 12, 0, 0).unwrap() + chrono::Duration::milliseconds(789);
    let completed =
        Utc.with_ymd_and_hms(2026, 9, 7, 12, 4, 12).unwrap() + chrono::Duration::milliseconds(456);

    create_in_progress(&client, OWNER, REPO, SHA, Some(started))
        .await
        .expect("create succeeds");
    complete_check_run(
        &client,
        &cfg,
        OWNER,
        REPO,
        120,
        CheckConclusion::Success,
        &output("Passed", "all good"),
        CheckRunTimestamps {
            started_at: Some(started),
            completed_at: Some(completed),
        },
    )
    .await
    .expect("complete succeeds");

    let creates = bodies_json(&server, "POST", CREATE_PATH).await;
    assert_eq!(creates.len(), 1);
    assert_eq!(
        key_set(&creates[0]),
        ["head_sha", "name", "started_at", "status"]
    );
    assert_eq!(creates[0]["started_at"], "2026-09-07T12:00:00Z");

    let patches = bodies_json(&server, "PATCH", &run_path(120)).await;
    assert_eq!(patches.len(), 1);
    assert_eq!(
        key_set(&patches[0]),
        [
            "completed_at",
            "conclusion",
            "output",
            "started_at",
            "status"
        ]
    );
    assert_eq!(patches[0]["started_at"], "2026-09-07T12:00:00Z");
    assert_eq!(patches[0]["completed_at"], "2026-09-07T12:04:12Z");
}

#[tokio::test]
async fn timestamps_invalid_pairs_omit_keys() {
    let server = MockServer::start().await;
    let state_dir = tempdir("check-run-client");
    let (client, cfg) = client_for(&server, &state_dir);
    mount_patch(
        &server,
        &run_path(121),
        200,
        run_row(121, "completed", Some("success"), None),
    )
    .await;

    let t1 = Utc.with_ymd_and_hms(2026, 9, 7, 12, 0, 0).unwrap();
    let t2 = Utc.with_ymd_and_hms(2026, 9, 7, 12, 5, 0).unwrap();
    let cases = [
        CheckRunTimestamps {
            started_at: None,
            completed_at: Some(t2),
        },
        CheckRunTimestamps {
            started_at: Some(t2),
            completed_at: Some(t1),
        },
    ];
    for ts in cases {
        complete_check_run(
            &client,
            &cfg,
            OWNER,
            REPO,
            121,
            CheckConclusion::Success,
            &output("Passed", "all good"),
            ts,
        )
        .await
        .expect("complete succeeds");
    }

    let patches = bodies_json(&server, "PATCH", &run_path(121)).await;
    assert_eq!(patches.len(), 2);
    for body in &patches {
        assert_eq!(key_set(body), ["conclusion", "output", "status"]);
    }
}

#[tokio::test]
async fn timestamps_start_only_omits_completed_at() {
    let server = MockServer::start().await;
    let state_dir = tempdir("check-run-client");
    let (client, cfg) = client_for(&server, &state_dir);
    mount_patch(
        &server,
        &run_path(122),
        200,
        run_row(122, "completed", Some("success"), None),
    )
    .await;
    let started = Utc.with_ymd_and_hms(2026, 9, 7, 12, 0, 0).unwrap();
    complete_check_run(
        &client,
        &cfg,
        OWNER,
        REPO,
        122,
        CheckConclusion::Success,
        &output("Passed", "all good"),
        CheckRunTimestamps {
            started_at: Some(started),
            completed_at: None,
        },
    )
    .await
    .expect("complete succeeds");

    let patches = bodies_json(&server, "PATCH", &run_path(122)).await;
    assert_eq!(patches.len(), 1);
    assert_eq!(
        key_set(&patches[0]),
        ["conclusion", "output", "started_at", "status"]
    );
    assert_eq!(patches[0]["started_at"], "2026-09-07T12:00:00Z");
}

#[test]
fn timestamps_sanitize_guards_future_skew_and_adopted_start() {
    let now =
        Utc.with_ymd_and_hms(2026, 9, 7, 12, 10, 0).unwrap() + chrono::Duration::milliseconds(100);
    let t0 =
        Utc.with_ymd_and_hms(2026, 9, 7, 12, 0, 0).unwrap() + chrono::Duration::milliseconds(900);
    let t_same_sec_now =
        Utc.with_ymd_and_hms(2026, 9, 7, 12, 10, 0).unwrap() + chrono::Duration::milliseconds(900);
    let t_future = Utc.with_ymd_and_hms(2026, 9, 7, 12, 10, 1).unwrap();

    // Same-second subsecond end is not treated as future skew after truncation.
    assert_eq!(
        CheckRunTimestamps::sanitize(Some(t0), Some(t_same_sec_now), now),
        CheckRunTimestamps {
            started_at: Some(Utc.with_ymd_and_hms(2026, 9, 7, 12, 0, 0).unwrap()),
            completed_at: Some(Utc.with_ymd_and_hms(2026, 9, 7, 12, 10, 0).unwrap()),
        }
    );
    assert_eq!(
        CheckRunTimestamps::sanitize(Some(t_future), None, now),
        CheckRunTimestamps::default()
    );
    assert_eq!(
        CheckRunTimestamps::sanitize(Some(t0), Some(t_future), now),
        CheckRunTimestamps::default()
    );

    let pair = CheckRunTimestamps {
        started_at: Some(Utc.with_ymd_and_hms(2026, 9, 7, 12, 0, 0).unwrap()),
        completed_at: Some(Utc.with_ymd_and_hms(2026, 9, 7, 12, 5, 0).unwrap()),
    };
    assert_eq!(
        pair.for_existing_start(Some(Utc.with_ymd_and_hms(2026, 9, 7, 12, 2, 0).unwrap())),
        pair
    );
    assert_eq!(
        pair.for_existing_start(Some(Utc.with_ymd_and_hms(2026, 9, 7, 12, 5, 1).unwrap())),
        CheckRunTimestamps::default()
    );
}
