//! Transport credential-carriage guards under `github_app`
//! (#689 residual paths; fake transport — no live App calls).
//!
//! Round-3 production facts: client construction succeeds and
//! the key is readable in the daemon's exact environment, yet
//! the per-repo PR list still goes out unauthenticated while
//! `github_app_token_resolution_none` never fires. Two residual
//! paths in `Client` transport can lose carriage silently:
//!
//! 1. A URL containing a `repos` segment that fails
//!    `repo_from_url` parsing resolves against an empty
//!    identity; under an unpinned App provider that is a silent
//!    `None` (the resolution warn is suppressed for empty
//!    identity) and the request leaves anonymous.
//! 2. The hop-0 origin gate: when scheme/host/port don't match
//!    `base_url`, `bearer_for_url` is never called and nothing
//!    logs — the request leaves unauthenticated even with an
//!    App provider configured.
//! 3. A well-formed repo URL whose credential resolution
//!    yields `None` inside the provider (owner/repo not
//!    resolved, or a failed mint/resolve/exchange): the
//!    transport sent the request anonymously.
//!
//! Pins here require every path to fail the request with a
//! typed error under App auth (zero unauthenticated requests
//! recorded), while static/no-auth keeps its quiet path. Also
//! pins the exact production construction (`Client::with_config`)
//! full tick sequence and the unparseable-PEM construction error
//! (#689 acceptance; gen-3 gap from #685).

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

fn app_block(pinned: Option<u64>) -> GitHubAppConfig {
    GitHubAppConfig {
        app_id: APP_ID,
        private_key_path: None,
        private_key_env: Some("CADUCEUS_GITHUB_APP_PRIVATE_KEY".to_string()),
        installation_id: pinned,
    }
}

/// App-auth client via `with_cache` (auth construction identical
/// to `with_config`); PEM env present at construction.
fn app_client(api_base: &str, pinned: Option<u64>, dir_name: &str) -> (Client, Config) {
    let state_dir = tempdir(dir_name);
    let mut cfg = Config::test_defaults(&state_dir);
    cfg.api_base = api_base.to_string();
    cfg.github_app = Some(app_block(pinned));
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

async fn recorded_count(server: &MockServer) -> usize {
    server
        .received_requests()
        .await
        .expect("recorded requests")
        .len()
}

#[tokio::test]
async fn repos_segment_without_repo_identity_fails_without_wire_call() {
    let server = MockServer::start().await;
    // A 200 trap: pre-fix the request leaves unauthenticated and
    // succeeds against this mock; the pin requires a typed
    // refusal and ZERO recorded requests instead.
    Mock::given(method("GET"))
        .and(path("/repos/onlyowner"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .mount(&server)
        .await;

    let (client, _cfg) = app_client(&server.uri(), None, "app-guard-empty-identity");
    let url = client
        .base_url()
        .join("/repos/onlyowner")
        .expect("test url joins");
    let err = client
        .get_url(&url, "application/vnd.github+json")
        .await
        .expect_err("repos-segment URL with no parseable repo must be refused under App auth");
    assert!(
        err.to_string().contains("refusing unauthenticated"),
        "typed refusal names the guard: {err}"
    );
    assert_eq!(
        recorded_count(&server).await,
        0,
        "zero unauthenticated requests may reach the wire"
    );
}

#[tokio::test]
async fn cross_origin_hop0_fails_without_wire_call_under_app() {
    let origin_server = MockServer::start().await;
    let target_server = MockServer::start().await;
    // Authenticated-shape trap on the WRONG origin: pre-fix the
    // gate skips credential insertion and the request leaves
    // unauthenticated (this mock would answer it); post-fix the
    // request must be refused before leaving.
    Mock::given(method("GET"))
        .and(path("/repos/Barkway/app/pulls"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&target_server)
        .await;

    let (client, _cfg) = app_client(&origin_server.uri(), None, "app-guard-cross-origin");
    let url = client
        .base_url()
        .join(&format!("{}/repos/Barkway/app/pulls", target_server.uri()))
        .expect("absolute join parses");
    let err = client
        .get_url(&url, "application/vnd.github+json")
        .await
        .expect_err("cross-origin hop-0 request must be refused under App auth");
    assert!(
        err.to_string().contains("cross-origin"),
        "typed refusal names the guard: {err}"
    );
    assert_eq!(
        recorded_count(&target_server).await,
        0,
        "zero unauthenticated requests may reach the wire"
    );
    assert_eq!(recorded_count(&origin_server).await, 0);
}

#[tokio::test]
async fn cross_origin_hop0_under_static_keeps_quiet_path() {
    let origin_server = MockServer::start().await;
    let target_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/Barkway/app/pulls"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&target_server)
        .await;

    // Static-token client (no github_app block): the historical
    // quiet no-credential path for off-origin hop-0 is preserved.
    let state_dir = tempdir("app-guard-static-cross-origin");
    let mut cfg = Config::test_defaults(&state_dir);
    cfg.api_base = origin_server.uri();
    let client = temp_env::with_var(
        "CADUCEUS_GITHUB_TOKEN",
        Some("test-static-token-value"),
        || {
            let cache = HttpCache::open(&state_dir).expect("cache opens");
            Client::with_cache(&cfg, cache).expect("static client builds")
        },
    );
    let url = client
        .base_url()
        .join(&format!("{}/repos/Barkway/app/pulls", target_server.uri()))
        .expect("absolute join parses");
    client
        .get_url(&url, "application/vnd.github+json")
        .await
        .expect("static cross-origin hop-0 keeps the quiet path");
    let requests = target_server
        .received_requests()
        .await
        .expect("recorded requests");
    assert_eq!(requests.len(), 1);
    assert!(
        !requests[0].headers.contains_key("authorization"),
        "static off-origin request remains credential-free (no leak, no refusal)"
    );
}

#[tokio::test]
async fn parsed_repo_without_credential_fails_without_wire_call() {
    // Provider-`None` branch: the repo URL parses canonically,
    // but the unpinned provider resolves no installation for it
    // (the same `None` a failed mint/resolve/exchange yields —
    // every such provider failure warns, an owner miss does
    // not). The transport must refuse, never send anonymously.
    let server = MockServer::start().await;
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
            "repositories": [{"full_name": "Other/repo", "archived": false}],
        })))
        .mount(&server)
        .await;
    // Trap: an anonymous send would succeed against this mock;
    // refusal must happen before anything reaches the wire.
    Mock::given(method("GET"))
        .and(path("/repos/Barkway/app/pulls"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&server)
        .await;
    let (client, _cfg) = app_client(&server.uri(), None, "app-guard-repo-none");
    // Production shape: tick discovers before it lists.
    let repos = client
        .github_app_accessible_repos(1)
        .await
        .expect("discovery succeeds");
    assert_eq!(repos, Some(vec!["Other/repo".to_string()]));

    let err = list_pull_requests(&client, "Barkway", "app")
        .await
        .expect_err("repo with no resolved credential must be refused under App auth");
    assert!(
        err.to_string()
            .contains("no installation credential resolved"),
        "error names the resolution failure: {err}"
    );
    let requests = server.received_requests().await.expect("recorded requests");
    assert!(
        !requests
            .iter()
            .any(|r| r.url.path() == "/repos/Barkway/app/pulls"),
        "zero unauthenticated wire calls to the PR list endpoint"
    );
}

#[tokio::test]
async fn unparseable_pem_file_fails_with_config_without_http() {
    let server = MockServer::start().await;
    let state_dir = tempdir("app-guard-bad-pem");
    let key_path = state_dir.join("not-a-key.pem");
    std::fs::write(&key_path, "this is not a PEM\n").expect("junk key file writes");
    let mut cfg = Config::test_defaults(&state_dir);
    cfg.api_base = server.uri();
    cfg.github_app = Some(GitHubAppConfig {
        app_id: APP_ID,
        private_key_path: Some(key_path),
        private_key_env: None,
        installation_id: None,
    });
    let err = Client::with_config(&cfg).expect_err("unparseable RSA PEM must fail construction");
    assert!(
        err.to_string().contains("not a valid RSA PEM"),
        "error reports the parse failure: {err}"
    );
    assert_eq!(
        recorded_count(&server).await,
        0,
        "construction failure makes no HTTP call"
    );
}

#[tokio::test]
async fn with_config_tick_sequence_every_call_carries_bearer() {
    // Exact production constructor (`Client::with_config`, as
    // the tick builds it): full escape sequence pinned here so a
    // future constructor divergence cannot re-open round 3.
    let server = MockServer::start().await;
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
    Mock::given(method("GET"))
        .and(path("/repos/Barkway/app/installation"))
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
        .and(path("/repos/Barkway/app/pulls"))
        .and(header("authorization", format!("Bearer {MOCK_TOKEN}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/Barkway/app/pulls/7"))
        .and(header("authorization", format!("Bearer {MOCK_TOKEN}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "number": 7,
        })))
        .mount(&server)
        .await;
    // Anonymous-style guard, mounted last (earliest match wins):
    // a header-less pulls call answers the production 403.
    Mock::given(method("GET"))
        .and(path("/repos/Barkway/app/pulls"))
        .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
            "message": "API rate limit exceeded for 203.0.113.7.",
        })))
        .mount(&server)
        .await;

    let state_dir = tempdir("app-guard-with-config-sequence");
    let mut cfg = Config::test_defaults(&state_dir);
    cfg.api_base = server.uri();
    cfg.github_app = Some(app_block(None));
    let client = temp_env::with_var(
        "CADUCEUS_GITHUB_APP_PRIVATE_KEY",
        Some(test_private_key_pem()),
        || Client::with_config(&cfg).expect("with_config builds"),
    );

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

    let requests = server.received_requests().await.expect("recorded");
    assert!(!requests.is_empty());
    for req in &requests {
        let auth = req
            .headers
            .get("authorization")
            .expect("every tick-path call carries Authorization via with_config");
        let p = req.url.path();
        if p == "/repos/Barkway/app/pulls" || p == "/repos/Barkway/app/pulls/7" {
            assert_eq!(
                auth.to_str().ok(),
                Some(format!("Bearer {MOCK_TOKEN}").as_str()),
                "transport call to {p} carries the installation token"
            );
        } else {
            assert!(
                auth.to_str().is_ok_and(|v| v.starts_with("Bearer eyJ")),
                "provider-internal call to {p} carries an App JWT"
            );
        }
    }
}
