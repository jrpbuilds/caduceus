//! GitHub App repository-discovery regression pins (fake transport —
//! no live App calls).
//!
//! Root cause (live activation failure, 2026-12-18): with
//! `github_app` configured and `watched_repos` empty, discovery
//! called `GET /user/repos` — a non-repository URL. The App
//! provider fail-closed for the empty repo identity (no credential
//! sent), GitHub answered anonymous rate-limit 403s, and the tick
//! aborted at discovery before any PR polling (`repos_polled=0`).
//! Installation tokens cannot use `/user/repos` at all (it is a
//! user-scoped endpoint), so discovery under App auth must list
//! the App's installation repositories via the JWT-scoped
//! `/app/installations/.../repositories` endpoints instead. The
//! first two tests pin that; the third pins that the per-repo PR
//! list path sends the resolved installation token.

use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use caduceus::config::{Config, GitHubAppConfig};
use caduceus::github::poll::discover_watched_repos;
use caduceus::github::pr::list_pull_requests;
use caduceus::github::{Client, HttpCache};

#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::{tempdir, test_private_key_pem};

const APP_ID: u64 = 1234567;
const BARKWAY_INSTALLATION: u64 = 194573525;
const JRPBUILDS_INSTALLATION: u64 = 194642052;
const MOCK_TOKEN: &str = "ghs_mock_installation_token_value";

fn app_config(pinned: Option<u64>) -> GitHubAppConfig {
    GitHubAppConfig {
        app_id: APP_ID,
        private_key_path: None,
        private_key_env: Some("CADUCEUS_GITHUB_APP_PRIVATE_KEY".to_string()),
        installation_id: pinned,
    }
}

/// Build a client whose auth provider is the GitHub App provider
/// (PEM supplied via env at construction, per the sync-build rule).
fn app_client(api_base: &str, pinned: Option<u64>, dir_name: &str) -> (Client, Config) {
    let state_dir = tempdir(dir_name);
    let mut cfg = Config::test_defaults(&state_dir);
    cfg.api_base = api_base.to_string();
    cfg.github_app = Some(app_config(pinned));
    assert!(cfg.watched_repos.is_empty(), "discovery must use the API");
    let client = temp_env::with_var(
        "CADUCEUS_GITHUB_APP_PRIVATE_KEY",
        Some(test_private_key_pem()),
        || {
            let cache = HttpCache::open(&state_dir).expect("cache opens");
            Client::with_cache(&cfg, cache).expect("client builds")
        },
    );
    (client, cfg)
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

async fn mock_installations(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/app/installations"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            {"id": BARKWAY_INSTALLATION},
            {"id": JRPBUILDS_INSTALLATION},
        ])))
        .mount(server)
        .await;
}

async fn mock_installation_repositories(
    server: &MockServer,
    installation_id: u64,
    repos: serde_json::Value,
) {
    Mock::given(method("GET"))
        .and(path(format!(
            "/app/installations/{installation_id}/repositories"
        )))
        .respond_with(ResponseTemplate::new(200).set_body_json(repos))
        .mount(server)
        .await;
}

/// The anonymous-rate-limit failure shape from the live incident:
/// if discovery ever calls `/user/repos` unauthenticated again, this
/// is the 403 it receives (and the tick then aborts at discovery).
async fn mock_user_repos_rate_limited(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/user/repos"))
        .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
            "message": "API rate limit exceeded for 203.0.113.7.",
        })))
        .mount(server)
        .await;
}

#[tokio::test]
async fn discovery_under_app_lists_installation_repos_never_user_repos() {
    let server = MockServer::start().await;
    mock_installations(&server).await;
    mock_installation_repositories(
        &server,
        BARKWAY_INSTALLATION,
        serde_json::json!({
            "total_count": 2,
            "repository_selection": "all",
            "repositories": [
                {"full_name": "Barkway/app", "archived": false},
                {"full_name": "Barkway/old", "archived": true},
            ],
        }),
    )
    .await;
    mock_installation_repositories(
        &server,
        JRPBUILDS_INSTALLATION,
        serde_json::json!({
            "total_count": 1,
            "repository_selection": "all",
            "repositories": [
                {"full_name": "jrpbuilds/caduceus", "archived": false},
            ],
        }),
    )
    .await;
    mock_user_repos_rate_limited(&server).await;

    let (client, cfg) = app_client(&server.uri(), None, "app-discovery-unpinned");

    let repos = discover_watched_repos(&client, &cfg)
        .await
        .expect("App discovery succeeds across both installations");
    assert_eq!(
        repos,
        vec!["Barkway/app".to_string(), "jrpbuilds/caduceus".to_string()],
        "archived repos excluded; both installations listed; stable order"
    );
    assert_eq!(
        request_count(&server, "/user/repos").await,
        0,
        "discovery under App auth must never call the user-scoped endpoint"
    );

    // The installations listing is JWT-scoped: it must carry the
    // freshly minted App JWT, not an installation token or nothing.
    let requests = server.received_requests().await.expect("recorded");
    let listing = requests
        .iter()
        .find(|r| r.url.path() == "/app/installations")
        .expect("installations listing recorded");
    let auth = listing
        .headers
        .get("authorization")
        .expect("JWT listing carries Authorization")
        .to_str()
        .expect("authorization is text");
    let jwt = auth.strip_prefix("Bearer ").expect("bearer scheme");
    assert!(
        jwt.starts_with("eyJ"),
        "installations listing authenticated with an App JWT, got: {jwt}"
    );
}

#[tokio::test]
async fn pinned_discovery_lists_only_the_pinned_installation() {
    let server = MockServer::start().await;
    mock_installation_repositories(
        &server,
        BARKWAY_INSTALLATION,
        serde_json::json!({
            "total_count": 1,
            "repository_selection": "all",
            "repositories": [
                {"full_name": "Barkway/app", "archived": false},
            ],
        }),
    )
    .await;
    mock_user_repos_rate_limited(&server).await;

    let (client, cfg) = app_client(
        &server.uri(),
        Some(BARKWAY_INSTALLATION),
        "app-discovery-pinned",
    );

    let repos = discover_watched_repos(&client, &cfg)
        .await
        .expect("pinned App discovery succeeds");
    assert_eq!(repos, vec!["Barkway/app".to_string()]);
    assert_eq!(
        request_count(&server, "/app/installations").await,
        0,
        "a pinned installation short-circuits the installations listing"
    );
    assert_eq!(request_count(&server, "/user/repos").await, 0);
}

#[tokio::test]
async fn pr_list_sends_installation_token_under_app_provider() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/octocat/hello-world/installation"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": BARKWAY_INSTALLATION,
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!(
            "/app/installations/{BARKWAY_INSTALLATION}/access_tokens"
        )))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
            "token": MOCK_TOKEN,
            "expires_at": "2030-01-01T00:00:00Z",
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/octocat/hello-world/pulls"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&server)
        .await;

    let (client, _cfg) = app_client(&server.uri(), None, "app-pr-list");

    let pulls = list_pull_requests(&client, "octocat", "hello-world")
        .await
        .expect("PR list succeeds");
    assert!(pulls.is_empty());

    let requests = server.received_requests().await.expect("recorded");
    let list_req = requests
        .iter()
        .find(|r| r.url.path() == "/repos/octocat/hello-world/pulls")
        .expect("pulls request recorded");
    let auth = list_req
        .headers
        .get("authorization")
        .expect("PR list carries Authorization under App auth")
        .to_str()
        .expect("authorization is text");
    assert_eq!(
        auth,
        format!("Bearer {MOCK_TOKEN}"),
        "PR list sends the resolved installation token"
    );
}
