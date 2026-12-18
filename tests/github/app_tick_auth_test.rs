//! Full production tick-sequence auth pins under `github_app`
//! (fake transport — no live App calls).
//!
//! Round-1 fix (#684) covered repo *discovery* under App auth and
//! pinned `list_pull_requests` in isolation with a hand-built
//! client whose construction always saw the PEM env var. Live
//! activation still failed: the per-repo PR list went out
//! unauthenticated (403 anonymous rate-limit) while doctor
//! passed. Doctor constructs its provider directly in its own
//! process; the tick builds its client via
//! `Client::with_config`, where an App resolution/construction
//! failure degraded to *no auth provider at all* — every
//! transport call anonymous, with only a startup warning.
//!
//! These tests mimic the full tick sequence (discovery → PR
//! list → PR detail) exactly as production wires it, guarded by
//! mocks that answer anonymous-style 403s to any header-less
//! `/repos/...` call, and pin the construction contract: a
//! configured `github_app` that cannot be built must fail client
//! construction loudly, never degrade to an anonymous client.

use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use caduceus::config::{Config, GitHubAppConfig};
use caduceus::github::poll::discover_watched_repos;
use caduceus::github::pr::{fetch_pull_request, list_pull_requests};
use caduceus::github::{Client, HttpCache};

#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::{tempdir, test_private_key_pem};

const APP_ID: u64 = 1234567;
const BARKWAY_INSTALLATION: u64 = 194573525;
const MOCK_TOKEN: &str = "ghs_mock_installation_token_value";

fn app_config(pinned: Option<u64>) -> GitHubAppConfig {
    GitHubAppConfig {
        app_id: APP_ID,
        private_key_path: None,
        private_key_env: Some("CADUCEUS_GITHUB_APP_PRIVATE_KEY".to_string()),
        installation_id: pinned,
    }
}

/// Build a tick-style client: `Config` (test defaults mutated the
/// way a loaded config would look) + `Client::with_cache`, with
/// the PEM env var present at construction unless `pem_env` is
/// `Some(None)` (explicitly unset — the daemon-service shape).
fn build_app_client(
    api_base: &str,
    pinned: Option<u64>,
    dir_name: &str,
    pem_env: Option<Option<&str>>,
) -> (caduceus::infra::error::CaduceusResult<Client>, Config) {
    let state_dir = tempdir(dir_name);
    let mut cfg = Config::test_defaults(&state_dir);
    cfg.api_base = api_base.to_string();
    cfg.github_app = Some(app_config(pinned));
    let pem: Option<&str> = match pem_env {
        Some(Some(pem)) => Some(pem),
        Some(None) => None,
        None => Some(test_private_key_pem()),
    };
    let built = temp_env::with_var("CADUCEUS_GITHUB_APP_PRIVATE_KEY", pem, || {
        let cache = HttpCache::open(&state_dir).expect("cache opens");
        Client::with_cache(&cfg, cache)
    });
    (built, cfg)
}

/// Number of recorded requests whose path equals `path`.
async fn request_count(server: &MockServer, path: &str) -> usize {
    server
        .received_requests()
        .await
        .expect("recorded requests")
        .iter()
        .filter(|r| r.url.path() == path)
        .count()
}

/// The production symptom as a mock: an unauthenticated request
/// to the pulls surface gets GitHub's anonymous rate-limit 403.
async fn mock_anon_rate_limited_pulls(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/repos/Barkway/app/pulls"))
        .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
            "message": "API rate limit exceeded for 203.0.113.7. (But here's the good news: Authenticated requests get a higher rate limit.)",
        })))
        .mount(server)
        .await;
}

/// Authenticated pulls mocks (mounted BEFORE the anon guard so
/// wiremock's earliest-match precedence prefers them; a request
/// without the Bearer token falls through to the 403 guard).
async fn mock_authenticated_pulls_and_detail(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/repos/Barkway/app/pulls"))
        .and(header("authorization", format!("Bearer {MOCK_TOKEN}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/Barkway/app/pulls/7"))
        .and(header("authorization", format!("Bearer {MOCK_TOKEN}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "number": 7,
        })))
        .mount(server)
        .await;
}

async fn mock_exchange(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path(format!(
            "/app/installations/{BARKWAY_INSTALLATION}/access_tokens"
        )))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
            "token": MOCK_TOKEN,
            "expires_at": "2030-01-01T00:00:00Z",
        })))
        .mount(server)
        .await;
}

/// Assert EVERY recorded request carried an Authorization header,
/// and that transport (pulls) calls used the installation token
/// while provider-internal calls used an App JWT (`Bearer eyJ…`).
async fn assert_every_call_authenticated(server: &MockServer) {
    let requests = server.received_requests().await.expect("recorded");
    assert!(!requests.is_empty(), "tick sequence made no calls");
    for req in &requests {
        let auth = req
            .headers
            .get("authorization")
            .expect("every tick-path call carries Authorization")
            .to_str()
            .expect("authorization is text");
        let p = req.url.path();
        if p == "/repos/Barkway/app/pulls" || p == "/repos/Barkway/app/pulls/7" {
            assert_eq!(
                auth,
                format!("Bearer {MOCK_TOKEN}"),
                "transport call to {p} carries the installation token"
            );
        } else {
            assert!(
                auth.starts_with("Bearer eyJ"),
                "provider-internal call to {p} carries an App JWT, got: {auth}"
            );
        }
    }
}

#[tokio::test]
async fn tick_sequence_unpinned_every_call_carries_bearer() {
    let server = MockServer::start().await;
    // Discovery (JWT-scoped listings).
    Mock::given(method("GET"))
        .and(path("/app/installations"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            {"id": BARKWAY_INSTALLATION},
        ])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!(
            "/app/installations/{BARKWAY_INSTALLATION}/repositories"
        )))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "total_count": 1,
            "repositories": [{"full_name": "Barkway/app", "archived": false}],
        })))
        .mount(&server)
        .await;
    // Per-repo resolution + exchange (provider-internal, JWT).
    Mock::given(method("GET"))
        .and(path("/repos/Barkway/app/installation"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": BARKWAY_INSTALLATION,
        })))
        .mount(&server)
        .await;
    mock_exchange(&server).await;
    // Transport list + detail: authenticated mocks first, then the
    // anonymous-403 guard (earliest-mounted match wins).
    mock_authenticated_pulls_and_detail(&server).await;
    mock_anon_rate_limited_pulls(&server).await;

    let (built, cfg) = build_app_client(&server.uri(), None, "app-tick-unpinned", None);
    let client = built.expect("client builds with PEM env present");

    // Full production tick sequence for one repo.
    let repos = discover_watched_repos(&client, &cfg)
        .await
        .expect("discovery succeeds");
    assert_eq!(repos, vec!["Barkway/app".to_string()]);
    let pulls = list_pull_requests(&client, "Barkway", "app")
        .await
        .expect("PR list succeeds authenticated");
    assert!(pulls.is_empty());
    let detail = fetch_pull_request(&client, "Barkway", "app", 7)
        .await
        .expect("PR detail succeeds authenticated");
    assert!(detail.is_some_and(|pr| pr.number == Some(7)));

    assert_every_call_authenticated(&server).await;
    assert_eq!(
        request_count(&server, "/repos/Barkway/app/installation").await,
        1,
        "owner resolution cached across list + detail"
    );
    assert_eq!(
        request_count(
            &server,
            &format!("/app/installations/{BARKWAY_INSTALLATION}/access_tokens")
        )
        .await,
        1,
        "installation token exchanged once and cached"
    );
}

#[tokio::test]
async fn tick_sequence_pinned_every_call_carries_bearer() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!(
            "/app/installations/{BARKWAY_INSTALLATION}/repositories"
        )))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "total_count": 1,
            "repositories": [{"full_name": "Barkway/app", "archived": false}],
        })))
        .mount(&server)
        .await;
    mock_exchange(&server).await;
    mock_authenticated_pulls_and_detail(&server).await;
    mock_anon_rate_limited_pulls(&server).await;

    let (built, cfg) = build_app_client(
        &server.uri(),
        Some(BARKWAY_INSTALLATION),
        "app-tick-pinned",
        None,
    );
    let client = built.expect("client builds with PEM env present");

    let repos = discover_watched_repos(&client, &cfg)
        .await
        .expect("discovery succeeds");
    assert_eq!(repos, vec!["Barkway/app".to_string()]);
    let pulls = list_pull_requests(&client, "Barkway", "app")
        .await
        .expect("PR list succeeds authenticated");
    assert!(pulls.is_empty());
    let detail = fetch_pull_request(&client, "Barkway", "app", 7)
        .await
        .expect("PR detail succeeds authenticated");
    assert!(detail.is_some_and(|pr| pr.number == Some(7)));

    assert_every_call_authenticated(&server).await;
    assert_eq!(
        request_count(&server, "/app/installations").await,
        0,
        "pin short-circuits the installations listing"
    );
    assert_eq!(
        request_count(&server, "/repos/Barkway/app/installation").await,
        0,
        "pin short-circuits owner resolution"
    );
}

#[tokio::test]
async fn broken_app_config_env_absent_fails_construction() {
    let server = MockServer::start().await;
    // The daemon-service shape: github_app configured via env
    // var, but the variable is absent from the process
    // environment at client construction. Pre-fix this built an
    // anonymous client and every tick call went out header-less
    // (the production 403 loop); post-fix construction must fail
    // loudly, naming only the source.
    let (built, _cfg) = build_app_client(&server.uri(), None, "app-tick-broken-env", Some(None));
    let err = built.expect_err(
        "github_app configured but PEM env var absent must fail client construction, \
         never degrade to an anonymous client",
    );
    let message = err.to_string();
    assert!(
        message.contains("CADUCEUS_GITHUB_APP_PRIVATE_KEY"),
        "error names the missing source (never key material): {message}"
    );
}

#[tokio::test]
async fn broken_app_config_missing_key_file_fails_construction() {
    let server = MockServer::start().await;
    let state_dir = tempdir("app-tick-broken-path");
    let mut cfg = Config::test_defaults(&state_dir);
    cfg.api_base = server.uri();
    cfg.github_app = Some(GitHubAppConfig {
        app_id: APP_ID,
        private_key_path: Some(std::path::PathBuf::from(
            "/nonexistent/caduceus-test-app-key.pem",
        )),
        private_key_env: None,
        installation_id: None,
    });
    let cache = HttpCache::open(&state_dir).expect("cache opens");
    let built = Client::with_cache(&cfg, cache);
    let err = built.expect_err(
        "github_app configured with an unreadable key file must fail \
         client construction, never degrade to an anonymous client",
    );
    let message = err.to_string();
    assert!(
        message.contains("/nonexistent/caduceus-test-app-key.pem"),
        "error names the unreadable source path: {message}"
    );
}

#[tokio::test]
async fn static_config_client_still_builds_without_any_token() {
    // Guard against over-strict construction: without a
    // github_app block, client construction keeps the legacy
    // warn-and-continue behaviour even with no token anywhere.
    let state_dir = tempdir("app-tick-static");
    let cfg = Config::test_defaults(&state_dir);
    let built = temp_env::with_var("GITHUB_TOKEN", None::<&str>, || {
        temp_env::with_var("CADUCEUS_GITHUB_TOKEN", None::<&str>, || {
            let cache = HttpCache::open(&state_dir).expect("cache opens");
            Client::with_cache(&cfg, cache)
        })
    });
    built.expect("static-token configs keep building without a token");
}
