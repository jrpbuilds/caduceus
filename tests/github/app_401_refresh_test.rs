//! S3.1a/S3.1b (R29): 401 refresh-retry-once for App-authenticated
//! GET/PATCH/DELETE (S3.1a) and POST (S3.1b) at the transport
//! level. On 401 the cached installation token is invalidated,
//! re-minted, and the request retried exactly once; a second 401
//! surfaces as an error. POST replays only on 401 (refused
//! before processing, so no duplicate create); 5xx is never
//! retried. Pins: 401→refresh→success per method, second-401
//! error, conditional-GET replay never reuses the pre-refresh
//! entry, redirect hops carry no credential, PAT path unchanged.

use std::path::Path;
use std::time::Duration;

use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use caduceus::config::{Config, GitHubAppConfig};
use caduceus::error::CaduceusError;
use caduceus::github::{Client, GitHubAppProvider, HttpCache};
use caduceus::review::RepositoryId;

#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::{tempdir, test_private_key_pem};

const APP_ID: u64 = 1234567;
const INSTALLATION_ID: u64 = 194573525;
const TOKEN_1: &str = "ghs_token_one";
const TOKEN_2: &str = "ghs_token_two";
const ACCEPT: &str = "application/vnd.github+json";
const REPO_PATH: &str = "/repos/octocat/hello-world";

fn repo(owner: &str, name: &str) -> RepositoryId {
    RepositoryId {
        owner: owner.to_string(),
        repo: name.to_string(),
    }
}

fn app_config(pinned: Option<u64>) -> GitHubAppConfig {
    GitHubAppConfig {
        app_id: APP_ID,
        private_key_path: None,
        private_key_env: Some("CADUCEUS_GITHUB_APP_PRIVATE_KEY".to_string()),
        installation_id: pinned,
    }
}

/// App-authenticated client (pinned installation) against the
/// mock server, built exactly as production builds it — PEM read
/// from the environment at construction.
fn app_client(state_dir: &Path, api_base: &str) -> Client {
    let mut cfg = Config::test_defaults(state_dir);
    cfg.api_base = api_base.to_string();
    cfg.github_app = Some(app_config(Some(INSTALLATION_ID)));
    temp_env::with_var(
        "CADUCEUS_GITHUB_APP_PRIVATE_KEY",
        Some(test_private_key_pem()),
        || {
            let cache = HttpCache::open(state_dir).expect("cache opens");
            Client::with_cache(&cfg, cache).expect("client builds")
        },
    )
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
async fn requests_to(server: &MockServer, url_path: &str) -> Vec<wiremock::Request> {
    server
        .received_requests()
        .await
        .expect("recorded requests")
        .into_iter()
        .filter(|r| r.url.path() == url_path)
        .collect()
}

fn authorization_of(request: &wiremock::Request) -> Option<String> {
    request
        .headers
        .get("authorization")
        .map(|v| v.to_str().expect("authorization is text").to_string())
}

#[tokio::test]
async fn get_401_refreshes_token_and_retries_once() {
    let server = MockServer::start().await;
    mock_exchange_sequence(&server, &[TOKEN_1, TOKEN_2]).await;
    Mock::given(method("GET"))
        .and(path(REPO_PATH))
        .and(header("authorization", format!("Bearer {TOKEN_1}")))
        .respond_with(ResponseTemplate::new(401).set_body_string("Bad credentials"))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(REPO_PATH))
        .and(header("authorization", format!("Bearer {TOKEN_2}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": 42})))
        .mount(&server)
        .await;

    let state_dir = tempdir("app-401-refresh-get");
    let client = app_client(&state_dir, &server.uri());
    let response = client
        .get(REPO_PATH, ACCEPT)
        .await
        .expect("401 refresh retry succeeds");
    assert_eq!(response.status, 200);
    assert!(String::from_utf8_lossy(&response.body).contains("42"));

    let hits = requests_to(&server, REPO_PATH).await;
    assert_eq!(hits.len(), 2, "exactly one retry");
    assert_eq!(
        authorization_of(&hits[0]).as_deref(),
        Some(format!("Bearer {TOKEN_1}").as_str())
    );
    assert_eq!(
        authorization_of(&hits[1]).as_deref(),
        Some(format!("Bearer {TOKEN_2}").as_str())
    );
    assert_eq!(
        exchange_count(&server).await,
        2,
        "initial mint + refresh mint"
    );
}

#[tokio::test]
async fn patch_401_refreshes_token_and_retries_once() {
    let server = MockServer::start().await;
    mock_exchange_sequence(&server, &[TOKEN_1, TOKEN_2]).await;
    let issue_path = format!("{REPO_PATH}/issues/7");
    Mock::given(method("PATCH"))
        .and(path(issue_path.as_str()))
        .and(header("authorization", format!("Bearer {TOKEN_1}")))
        .respond_with(ResponseTemplate::new(401).set_body_string("Bad credentials"))
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path(issue_path.as_str()))
        .and(header("authorization", format!("Bearer {TOKEN_2}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": 7})))
        .mount(&server)
        .await;

    let state_dir = tempdir("app-401-refresh-patch");
    let client = app_client(&state_dir, &server.uri());
    let response = client
        .patch(&issue_path, ACCEPT, b"{\"title\":\"new\"}")
        .await
        .expect("401 refresh retry succeeds");
    assert_eq!(response.status, 200);

    let hits = requests_to(&server, &issue_path).await;
    assert_eq!(hits.len(), 2, "exactly one retry");
    assert_eq!(
        authorization_of(&hits[1]).as_deref(),
        Some(format!("Bearer {TOKEN_2}").as_str())
    );
    assert_eq!(
        exchange_count(&server).await,
        2,
        "initial mint + refresh mint"
    );
}

#[tokio::test]
async fn delete_401_refreshes_token_and_retries_once() {
    let server = MockServer::start().await;
    mock_exchange_sequence(&server, &[TOKEN_1, TOKEN_2]).await;
    let label_path = format!("{REPO_PATH}/issues/7/labels/bug");
    Mock::given(method("DELETE"))
        .and(path(label_path.as_str()))
        .and(header("authorization", format!("Bearer {TOKEN_1}")))
        .respond_with(ResponseTemplate::new(401).set_body_string("Bad credentials"))
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path(label_path.as_str()))
        .and(header("authorization", format!("Bearer {TOKEN_2}")))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;

    let state_dir = tempdir("app-401-refresh-delete");
    let client = app_client(&state_dir, &server.uri());
    let response = client
        .delete(&label_path, ACCEPT)
        .await
        .expect("401 refresh retry succeeds");
    assert_eq!(response.status, 204);

    let hits = requests_to(&server, &label_path).await;
    assert_eq!(hits.len(), 2, "exactly one retry");
    assert_eq!(
        authorization_of(&hits[1]).as_deref(),
        Some(format!("Bearer {TOKEN_2}").as_str())
    );
    assert_eq!(
        exchange_count(&server).await,
        2,
        "initial mint + refresh mint"
    );
}

#[tokio::test]
async fn second_401_surfaces_error_without_looping() {
    let server = MockServer::start().await;
    mock_exchange_sequence(&server, &[TOKEN_1, TOKEN_2]).await;
    Mock::given(method("GET"))
        .and(path(REPO_PATH))
        .respond_with(ResponseTemplate::new(401).set_body_string("Bad credentials"))
        .mount(&server)
        .await;

    let state_dir = tempdir("app-401-refresh-twice");
    let client = app_client(&state_dir, &server.uri());
    let err = client
        .get(REPO_PATH, ACCEPT)
        .await
        .expect_err("second 401 must surface");
    match err {
        CaduceusError::GitHubApi { status: 401, .. } => {}
        other => panic!("expected GitHubApi 401, got {other:?}"),
    }
    assert_eq!(
        requests_to(&server, REPO_PATH).await.len(),
        2,
        "one initial attempt + one retry, never a loop"
    );
    assert_eq!(
        exchange_count(&server).await,
        2,
        "initial mint + one refresh mint"
    );
}

#[tokio::test]
async fn refresh_mint_failure_surfaces_original_401() {
    let server = MockServer::start().await;
    // First mint succeeds; the refresh mint is refused — the
    // mint endpoint itself is never R29-retried.
    Mock::given(method("POST"))
        .and(path(format!(
            "/app/installations/{INSTALLATION_ID}/access_tokens"
        )))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
            "token": TOKEN_1,
            "expires_at": "2030-01-01T00:00:00Z",
        })))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!(
            "/app/installations/{INSTALLATION_ID}/access_tokens"
        )))
        .respond_with(ResponseTemplate::new(401).set_body_string("Bad credentials"))
        .with_priority(2)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(REPO_PATH))
        .respond_with(ResponseTemplate::new(401).set_body_string("Bad credentials"))
        .mount(&server)
        .await;

    let state_dir = tempdir("app-401-refresh-mint-fails");
    let client = app_client(&state_dir, &server.uri());
    let err = client
        .get(REPO_PATH, ACCEPT)
        .await
        .expect_err("failed refresh surfaces the original 401");
    match err {
        CaduceusError::GitHubApi { status: 401, .. } => {}
        other => panic!("expected GitHubApi 401, got {other:?}"),
    }
    assert_eq!(
        requests_to(&server, REPO_PATH).await.len(),
        1,
        "no retry without a fresh credential"
    );
    assert_eq!(
        exchange_count(&server).await,
        2,
        "initial mint + one failed refresh"
    );
}

#[tokio::test]
async fn conditional_get_retry_drops_pre_refresh_cache_entry() {
    let server = MockServer::start().await;
    mock_exchange_sequence(&server, &[TOKEN_1]).await;
    let list_path = format!("{REPO_PATH}/issues");
    Mock::given(method("GET"))
        .and(path(list_path.as_str()))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!([{"id": 1}]))
                .insert_header("ETag", "\"v1\""),
        )
        .mount(&server)
        .await;

    let state_dir = tempdir("app-401-refresh-conditional");
    let client = app_client(&state_dir, &server.uri());
    let first = client
        .get(&list_path, ACCEPT)
        .await
        .expect("first GET seeds the conditional cache");
    assert!(String::from_utf8_lossy(&first.body).contains("\"id\":1"));

    // Phase 2: the cached token is now refused. The conditional
    // replay must NOT resend the pre-refresh ETag.
    server.reset().await;
    mock_exchange_sequence(&server, &[TOKEN_2]).await;
    Mock::given(method("GET"))
        .and(path(list_path.as_str()))
        .and(header("authorization", format!("Bearer {TOKEN_1}")))
        .respond_with(ResponseTemplate::new(401).set_body_string("Bad credentials"))
        .mount(&server)
        .await;
    // The replay deliberately carries no ETag: with no valid
    // ETag nothing overwrites the cache entry, so a stale v1
    // entry would survive unless the refresh invalidated it.
    Mock::given(method("GET"))
        .and(path(list_path.as_str()))
        .and(header("authorization", format!("Bearer {TOKEN_2}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([{"id": 2}])))
        .mount(&server)
        .await;

    let second = client
        .get(&list_path, ACCEPT)
        .await
        .expect("refresh retry refetches unconditionally");
    assert!(
        !second.from_cache,
        "retry serves the fresh body, not the cache"
    );
    assert!(String::from_utf8_lossy(&second.body).contains("\"id\":2"));

    let hits = requests_to(&server, &list_path).await;
    assert_eq!(hits.len(), 2, "conditional attempt + one retry");
    assert_eq!(
        hits[0]
            .headers
            .get("if-none-match")
            .map(|v| v.to_str().expect("etag is text")),
        Some("\"v1\""),
        "first attempt revalidates conditionally"
    );
    assert!(
        !hits[1].headers.contains_key("if-none-match"),
        "retry must not replay against the pre-refresh cache entry"
    );
    assert_eq!(
        authorization_of(&hits[1]).as_deref(),
        Some(format!("Bearer {TOKEN_2}").as_str())
    );

    // Phase 3: the pre-refresh entry must be gone for good. The
    // phase-2 replay carried no ETag, so nothing overwrote the
    // cache — without invalidation the stale v1 entry would
    // resurface here as a conditional request.
    server.reset().await;
    Mock::given(method("GET"))
        .and(path(list_path.as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([{"id": 3}])))
        .mount(&server)
        .await;
    let third = client
        .get(&list_path, ACCEPT)
        .await
        .expect("third GET refetches unconditionally");
    assert!(!third.from_cache);
    assert!(String::from_utf8_lossy(&third.body).contains("\"id\":3"));
    let third_hits = requests_to(&server, &list_path).await;
    assert_eq!(third_hits.len(), 1);
    assert!(
        !third_hits[0].headers.contains_key("if-none-match"),
        "stale pre-refresh entry must not resurface as a conditional request"
    );
}

#[tokio::test]
async fn refresh_mint_echoing_rejected_token_does_not_retry() {
    let server = MockServer::start().await;
    // The exchange re-issues the identical token value on the
    // refresh mint: the lane must refuse to replay with it.
    mock_exchange_sequence(&server, &[TOKEN_1, TOKEN_1]).await;
    Mock::given(method("GET"))
        .and(path(REPO_PATH))
        .respond_with(ResponseTemplate::new(401).set_body_string("Bad credentials"))
        .mount(&server)
        .await;

    let state_dir = tempdir("app-401-refresh-echo");
    let client = app_client(&state_dir, &server.uri());
    let err = client
        .get(REPO_PATH, ACCEPT)
        .await
        .expect_err("echoed rejected token must not be replayed");
    match err {
        CaduceusError::GitHubApi { status: 401, .. } => {}
        other => panic!("expected GitHubApi 401, got {other:?}"),
    }
    assert_eq!(
        requests_to(&server, REPO_PATH).await.len(),
        1,
        "no replay carrying the rejected token"
    );
    assert_eq!(
        exchange_count(&server).await,
        2,
        "initial mint + echoing refresh mint"
    );
}

#[tokio::test]
async fn redirect_hop_carries_no_credential() {
    let server = MockServer::start().await;
    mock_exchange_sequence(&server, &[TOKEN_1]).await;
    Mock::given(method("GET"))
        .and(path(REPO_PATH))
        .respond_with(ResponseTemplate::new(301).insert_header("Location", "/redirected-target"))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/redirected-target"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": 9})))
        .mount(&server)
        .await;

    let state_dir = tempdir("app-401-refresh-redirect");
    let client = app_client(&state_dir, &server.uri());
    let response = client
        .get(REPO_PATH, ACCEPT)
        .await
        .expect("same-origin redirect is followed");
    assert_eq!(response.status, 200);

    let hop1 = requests_to(&server, "/redirected-target").await;
    assert_eq!(hop1.len(), 1);
    assert!(
        authorization_of(&hop1[0]).is_none(),
        "hop-0-only attach: redirect hop carries no credential"
    );
    let hop0 = requests_to(&server, REPO_PATH).await;
    assert_eq!(
        authorization_of(&hop0[0]).as_deref(),
        Some(format!("Bearer {TOKEN_1}").as_str())
    );
    assert_eq!(
        exchange_count(&server).await,
        1,
        "no refresh on the happy path"
    );
}

#[tokio::test]
async fn post_401_refreshes_token_and_retries_once() {
    // S3.1b: a 401 on POST refused the credential before the
    // create was processed, so the identical body replays
    // exactly once under the refreshed token — no duplicate
    // create is possible from the refused first attempt.
    let server = MockServer::start().await;
    mock_exchange_sequence(&server, &[TOKEN_1, TOKEN_2]).await;
    let comments_path = format!("{REPO_PATH}/issues/7/comments");
    Mock::given(method("POST"))
        .and(path(comments_path.as_str()))
        .and(header("authorization", format!("Bearer {TOKEN_1}")))
        .respond_with(ResponseTemplate::new(401).set_body_string("Bad credentials"))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(comments_path.as_str()))
        .and(header("authorization", format!("Bearer {TOKEN_2}")))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": 99})))
        .mount(&server)
        .await;

    let state_dir = tempdir("app-401-refresh-post");
    let client = app_client(&state_dir, &server.uri());
    let response = client
        .post(&comments_path, ACCEPT, b"{\"body\":\"hi\"}")
        .await
        .expect("401 refresh retry succeeds");
    assert_eq!(response.status, 201);

    let hits = requests_to(&server, &comments_path).await;
    assert_eq!(hits.len(), 2, "exactly one retry");
    assert_eq!(
        authorization_of(&hits[0]).as_deref(),
        Some(format!("Bearer {TOKEN_1}").as_str())
    );
    assert_eq!(
        authorization_of(&hits[1]).as_deref(),
        Some(format!("Bearer {TOKEN_2}").as_str())
    );
    assert_eq!(
        hits[0].body, hits[1].body,
        "replay carries the identical body bytes"
    );
    assert!(
        String::from_utf8_lossy(&hits[1].body).contains("\"hi\""),
        "replayed body is the original create payload"
    );
    assert_eq!(
        exchange_count(&server).await,
        2,
        "initial mint + refresh mint (cache invalidated before replay)"
    );
}

#[tokio::test]
async fn post_5xx_is_never_retried() {
    // S3.1b boundary: only 401 replays. A 5xx may mean the
    // create was processed, so the POST is never resent.
    let server = MockServer::start().await;
    mock_exchange_sequence(&server, &[TOKEN_1, TOKEN_2]).await;
    let comments_path = format!("{REPO_PATH}/issues/7/comments");
    Mock::given(method("POST"))
        .and(path(comments_path.as_str()))
        .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
        .mount(&server)
        .await;

    let state_dir = tempdir("app-401-refresh-post-5xx");
    let client = app_client(&state_dir, &server.uri());
    let err = client
        .post(&comments_path, ACCEPT, b"{\"body\":\"hi\"}")
        .await
        .expect_err("POST 5xx surfaces without retry");
    match err {
        CaduceusError::GitHubApi { status: 500, .. } => {}
        other => panic!("expected GitHubApi 500, got {other:?}"),
    }
    assert_eq!(
        requests_to(&server, &comments_path).await.len(),
        1,
        "non-401 POST failures are never replayed (no double-send)"
    );
    assert_eq!(exchange_count(&server).await, 1, "no refresh mint on 5xx");
}

#[tokio::test]
async fn post_timeout_is_never_retried() {
    // S3.1b boundary (timeout leg): a request that times out
    // may already have been processed server-side, so the
    // POST is never resent — the transport error surfaces
    // after exactly one attempt.
    let server = MockServer::start().await;
    mock_exchange_sequence(&server, &[TOKEN_1, TOKEN_2]).await;
    let comments_path = format!("{REPO_PATH}/issues/7/comments");
    Mock::given(method("POST"))
        .and(path(comments_path.as_str()))
        .respond_with(
            ResponseTemplate::new(201)
                .set_body_json(serde_json::json!({"id": 99}))
                .set_delay(Duration::from_secs(5)),
        )
        .mount(&server)
        .await;

    let state_dir = tempdir("app-401-refresh-post-timeout");
    let mut cfg = Config::test_defaults(&state_dir);
    cfg.api_base = server.uri();
    cfg.http_timeout_seconds = 1;
    cfg.github_app = Some(app_config(Some(INSTALLATION_ID)));
    let client = temp_env::with_var(
        "CADUCEUS_GITHUB_APP_PRIVATE_KEY",
        Some(test_private_key_pem()),
        || {
            let cache = HttpCache::open(&state_dir).expect("cache opens");
            Client::with_cache(&cfg, cache).expect("client builds")
        },
    );
    let err = client
        .post(&comments_path, ACCEPT, b"{\"body\":\"hi\"}")
        .await
        .expect_err("POST timeout surfaces without retry");
    assert!(
        matches!(err, CaduceusError::Http(_)),
        "timeout is a transport error, not an HTTP status: {err:?}"
    );
    // reqwest's top-level Display omits the inner cause; walk
    // the source chain so the timeout wording is visible.
    let mut surface = err.to_string();
    let mut cause = std::error::Error::source(&err);
    while let Some(source) = cause {
        surface.push_str(": ");
        surface.push_str(&source.to_string());
        cause = std::error::Error::source(source);
    }
    assert!(
        surface.contains("timed out"),
        "error surface names the timeout: {surface}"
    );
    assert_eq!(
        requests_to(&server, &comments_path).await.len(),
        1,
        "timed-out POST is never replayed (no double-send)"
    );
    assert_eq!(
        exchange_count(&server).await,
        1,
        "no refresh mint on timeout"
    );
}

#[tokio::test]
async fn post_second_401_surfaces_error_without_looping() {
    let server = MockServer::start().await;
    mock_exchange_sequence(&server, &[TOKEN_1, TOKEN_2]).await;
    let comments_path = format!("{REPO_PATH}/issues/7/comments");
    Mock::given(method("POST"))
        .and(path(comments_path.as_str()))
        .respond_with(ResponseTemplate::new(401).set_body_string("Bad credentials"))
        .mount(&server)
        .await;

    let state_dir = tempdir("app-401-refresh-post-twice");
    let client = app_client(&state_dir, &server.uri());
    let err = client
        .post(&comments_path, ACCEPT, b"{\"body\":\"hi\"}")
        .await
        .expect_err("second POST 401 must surface");
    match err {
        CaduceusError::GitHubApi { status: 401, .. } => {}
        other => panic!("expected GitHubApi 401, got {other:?}"),
    }
    assert_eq!(
        requests_to(&server, &comments_path).await.len(),
        2,
        "one initial attempt + one retry, never a loop"
    );
    assert_eq!(
        exchange_count(&server).await,
        2,
        "initial mint + one refresh mint"
    );
}

#[tokio::test]
async fn post_refresh_mint_echoing_rejected_token_does_not_retry() {
    // Echo-token pin (S3.1b): a refresh mint re-issuing the
    // identical token value must not replay the POST under
    // the rejected credential.
    let server = MockServer::start().await;
    mock_exchange_sequence(&server, &[TOKEN_1, TOKEN_1]).await;
    let comments_path = format!("{REPO_PATH}/issues/7/comments");
    Mock::given(method("POST"))
        .and(path(comments_path.as_str()))
        .respond_with(ResponseTemplate::new(401).set_body_string("Bad credentials"))
        .mount(&server)
        .await;

    let state_dir = tempdir("app-401-refresh-post-echo");
    let client = app_client(&state_dir, &server.uri());
    let err = client
        .post(&comments_path, ACCEPT, b"{\"body\":\"hi\"}")
        .await
        .expect_err("echoed rejected token must not be replayed");
    match err {
        CaduceusError::GitHubApi { status: 401, .. } => {}
        other => panic!("expected GitHubApi 401, got {other:?}"),
    }
    assert_eq!(
        requests_to(&server, &comments_path).await.len(),
        1,
        "no replay carrying the rejected token"
    );
    assert_eq!(
        exchange_count(&server).await,
        2,
        "initial mint + echoing refresh mint"
    );
}

#[tokio::test]
async fn pat_401_is_not_retried() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(REPO_PATH))
        .respond_with(ResponseTemplate::new(401).set_body_string("Bad credentials"))
        .mount(&server)
        .await;
    let issue_path = format!("{REPO_PATH}/issues/7");
    Mock::given(method("PATCH"))
        .and(path(issue_path.as_str()))
        .respond_with(ResponseTemplate::new(401).set_body_string("Bad credentials"))
        .mount(&server)
        .await;
    let comments_path = format!("{REPO_PATH}/issues/7/comments");
    Mock::given(method("POST"))
        .and(path(comments_path.as_str()))
        .respond_with(ResponseTemplate::new(401).set_body_string("Bad credentials"))
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().expect("tempdir");
    let mut cfg = Config::test_defaults(dir.path());
    cfg.api_base = server.uri();
    cfg.github_token = Some("pat-token-value".to_string());
    let cache = HttpCache::open(dir.path()).expect("cache opens");
    let client = Client::with_cache(&cfg, cache).expect("client builds");

    let err = client
        .get(REPO_PATH, ACCEPT)
        .await
        .expect_err("PAT 401 surfaces unchanged");
    match err {
        CaduceusError::GitHubApi { status: 401, .. } => {}
        other => panic!("expected GitHubApi 401, got {other:?}"),
    }
    let err = client
        .patch(&issue_path, ACCEPT, b"{\"title\":\"x\"}")
        .await
        .expect_err("PAT PATCH 401 surfaces unchanged");
    match err {
        CaduceusError::GitHubApi { status: 401, .. } => {}
        other => panic!("expected GitHubApi 401, got {other:?}"),
    }

    let get_hits = requests_to(&server, REPO_PATH).await;
    assert_eq!(get_hits.len(), 1, "no PAT retry on GET");
    assert_eq!(
        authorization_of(&get_hits[0]).as_deref(),
        Some("Bearer pat-token-value"),
        "the single attempt carries the PAT"
    );
    assert_eq!(
        requests_to(&server, &issue_path).await.len(),
        1,
        "no PAT retry on PATCH"
    );

    // S3.1b: the PAT path is equally unchanged for POST — a
    // static credential has nothing to rotate.
    let err = client
        .post(&comments_path, ACCEPT, b"{\"body\":\"hi\"}")
        .await
        .expect_err("PAT POST 401 surfaces unchanged");
    match err {
        CaduceusError::GitHubApi { status: 401, .. } => {}
        other => panic!("expected GitHubApi 401, got {other:?}"),
    }
    assert_eq!(
        requests_to(&server, &comments_path).await.len(),
        1,
        "no PAT retry on POST"
    );
}

#[tokio::test]
async fn rejection_of_current_token_remints_but_stale_rejection_does_not() {
    let server = MockServer::start().await;
    mock_exchange_sequence(&server, &[TOKEN_1, TOKEN_2]).await;
    let provider = GitHubAppProvider::new(
        &app_config(Some(INSTALLATION_ID)),
        test_private_key_pem(),
        &server.uri(),
    )
    .expect("provider builds from test key");

    let minted = provider
        .token_for_repo(&repo("octocat", "hello-world"))
        .await
        .expect("initial mint");
    assert_eq!(minted, TOKEN_1);

    // A rejection naming some other (already-rotated) token
    // returns the still-cached current token without minting.
    let after_stale = provider
        .token_for_repo_after_rejection(&repo("octocat", "hello-world"), "ghs_already_rotated")
        .await
        .expect("cached current token served");
    assert_eq!(after_stale, TOKEN_1);
    assert_eq!(exchange_count(&server).await, 1, "no needless re-mint");

    // Rejecting the token actually cached evicts and re-mints.
    let after_current = provider
        .token_for_repo_after_rejection(&repo("octocat", "hello-world"), TOKEN_1)
        .await
        .expect("re-mint after eviction");
    assert_eq!(after_current, TOKEN_2);
    assert_eq!(exchange_count(&server).await, 2);
}
