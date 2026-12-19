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

use caduceus::config::{Config, GitHubAppConfig, DEFAULT_TICKET_LABEL_CODE};
use caduceus::github::poll::{discover_watched_repos, poll_code};
use caduceus::github::pr::{fetch_pull_request, list_pull_requests};
use caduceus::github::{fetch_ci_rollup, CiRollup, Client, HttpCache};
use caduceus::issue::{fetch_issue_detail, IssueKey};
use caduceus::review::sticky_comment::{
    find_sticky_comment_by_marker, marker_for_generation, MarkerTarget,
};
use caduceus::review::RepositoryId;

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
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600))
            .expect("chmod key fixture to 0600");
    }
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

// ---------------------------------------------------------------------------
// CAD-152 pagination carriage (F1 hint + F7 numeric refusal).
//
// GitHub serializes `Link: rel="next"` for `/repos/{owner}/{repo}/…`
// lists under `/repositories/{id}/…`, which names no owner/repo.
// Page ≥2 must still carry the installation credential (via the
// caller-supplied fallback hint), and an unhinted numeric request
// under App auth must be refused before it leaves the process —
// never sent unauthenticated into the anonymous rate-limit loop.
// ---------------------------------------------------------------------------

const NUMERIC_REPO_ID: u64 = 1298625952;
const ACCEPT: &str = "application/vnd.github+json";

async fn mount_barkway_app(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/repos/Barkway/app/installation"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": BARKWAY_INSTALLATION,
        })))
        .mount(server)
        .await;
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

fn numeric_link(server_uri: &str, suffix: &str) -> String {
    format!("<{server_uri}/repositories/{NUMERIC_REPO_ID}{suffix}>; rel=\"next\"")
}

async fn assert_numeric_requests_carried(server: &MockServer, expected: usize) {
    let requests = server.received_requests().await.expect("recorded requests");
    let numeric: Vec<_> = requests
        .iter()
        .filter(|r| r.url.path().starts_with("/repositories/"))
        .collect();
    assert_eq!(numeric.len(), expected, "numeric-path request count");
    for req in numeric {
        assert_eq!(
            req.headers
                .get("authorization")
                .and_then(|v| v.to_str().ok()),
            Some(format!("Bearer {MOCK_TOKEN}").as_str()),
            "page ≥2 request to {} must carry the installation token",
            req.url.path()
        );
    }
}

#[tokio::test]
async fn pagination_page2_numeric_link_carries_unpinned_app() {
    // Ruth pin (1) + pr.rs site: unpinned App, page-1 Link in
    // numeric form, page 2 must carry and the list must complete.
    let server = MockServer::start().await;
    mount_barkway_app(&server).await;
    Mock::given(method("GET"))
        .and(path("/repos/Barkway/app/pulls"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header(
                    "link",
                    numeric_link(
                        &server.uri(),
                        "/pulls?state=all&per_page=100&sort=updated&page=2",
                    ),
                )
                .set_body_json(serde_json::json!([
                    {"number": 1, "title": "one", "state": "open"},
                ])),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/repositories/{NUMERIC_REPO_ID}/pulls")))
        .and(header("authorization", format!("Bearer {MOCK_TOKEN}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            {"number": 2, "title": "two", "state": "open"},
        ])))
        .mount(&server)
        .await;

    let (client, _cfg) = app_client(&server.uri(), None, "app-guard-page2");
    let pulls = list_pull_requests(&client, "Barkway", "app")
        .await
        .expect("paginated PR list completes authenticated");
    assert_eq!(pulls.len(), 2);
    assert_numeric_requests_carried(&server, 1).await;
}

#[tokio::test]
async fn pagination_page2_after_304_revalidation_still_carries() {
    // Ruth pin (2): second list revalidates page 1 (304, stored
    // numeric Link reinjected) — page 2 must still carry.
    let server = MockServer::start().await;
    mount_barkway_app(&server).await;
    Mock::given(method("GET"))
        .and(path("/repos/Barkway/app/pulls"))
        .and(header("if-none-match", "\"v1\""))
        .respond_with(ResponseTemplate::new(304))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/Barkway/app/pulls"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("etag", "\"v1\"")
                .insert_header(
                    "link",
                    numeric_link(
                        &server.uri(),
                        "/pulls?state=all&per_page=100&sort=updated&page=2",
                    ),
                )
                .set_body_json(serde_json::json!([
                    {"number": 1, "title": "one", "state": "open"},
                ])),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/repositories/{NUMERIC_REPO_ID}/pulls")))
        .and(header("authorization", format!("Bearer {MOCK_TOKEN}")))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("etag", "\"v2\"")
                .set_body_json(serde_json::json!([
                    {"number": 2, "title": "two", "state": "open"},
                ])),
        )
        .mount(&server)
        .await;

    let (client, _cfg) = app_client(&server.uri(), None, "app-guard-page2-304");
    for _ in 0..2 {
        let pulls = list_pull_requests(&client, "Barkway", "app")
            .await
            .expect("paginated PR list completes authenticated (both ticks)");
        assert_eq!(pulls.len(), 2);
    }
    assert_numeric_requests_carried(&server, 2).await;
}

#[tokio::test]
async fn hint_is_fallback_only_url_identity_wins() {
    // Ruth pin (3): a conflicting hint must not override the
    // identity parsed from the URL. Only Barkway/app resolution
    // mocks exist; if the hint (Other/repo) won, resolution would
    // 404 and the request would refuse instead of carrying.
    let server = MockServer::start().await;
    mount_barkway_app(&server).await;
    Mock::given(method("GET"))
        .and(path("/repos/Barkway/app/pulls"))
        .and(header("authorization", format!("Bearer {MOCK_TOKEN}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&server)
        .await;

    let (client, _cfg) = app_client(&server.uri(), None, "app-guard-hint-precedence");
    let url = client
        .base_url()
        .join("/repos/Barkway/app/pulls")
        .expect("test url joins");
    let hint = RepositoryId {
        owner: "Other".to_string(),
        repo: "repo".to_string(),
    };
    client
        .get_url_with_identity(&url, ACCEPT, Some(&hint))
        .await
        .expect("parseable URL identity wins over conflicting hint");
    let requests = server.received_requests().await.expect("recorded requests");
    assert!(
        !requests.iter().any(|r| r.url.path().contains("Other")),
        "hint identity must never be consulted when the URL parses"
    );
}

#[tokio::test]
async fn numeric_path_without_hint_refused_under_app_no_wire() {
    // Ruth pin (4) / F7: plain get_url on a numeric path under
    // unpinned App auth → typed refusal, zero wire calls (not
    // even provider resolution traffic).
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/repositories/{NUMERIC_REPO_ID}/pulls")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&server)
        .await;

    let (client, _cfg) = app_client(&server.uri(), None, "app-guard-numeric-refusal");
    let url = client
        .base_url()
        .join(&format!("/repositories/{NUMERIC_REPO_ID}/pulls"))
        .expect("test url joins");
    let err = client
        .get_url(&url, ACCEPT)
        .await
        .expect_err("numeric path with no hint must be refused under App auth");
    assert!(
        err.to_string().contains("numeric-repository"),
        "typed refusal names the numeric path: {err}"
    );
    assert_eq!(
        recorded_count(&server).await,
        0,
        "refusal happens before anything reaches the wire"
    );
}

#[tokio::test]
async fn search_repositories_path_not_refused_under_app() {
    // Grok pin: /search/repositories is a terminal-`repositories`
    // endpoint (no following segment) — F7 must not fire; the
    // quiet no-credential path is preserved.
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/search/repositories"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "total_count": 0, "items": [],
        })))
        .mount(&server)
        .await;

    let (client, _cfg) = app_client(&server.uri(), None, "app-guard-search-repos");
    let url = client
        .base_url()
        .join("/search/repositories?q=app")
        .expect("test url joins");
    client
        .get_url(&url, ACCEPT)
        .await
        .expect("search endpoint keeps the quiet path under App auth");
    let requests = server.received_requests().await.expect("recorded requests");
    assert_eq!(requests.len(), 1);
    assert!(
        !requests[0].headers.contains_key("authorization"),
        "search request carries no credential (no identity exists to resolve)"
    );
}

#[tokio::test]
async fn transfer_redirect_hop1_numeric_not_refused_under_app() {
    // Hop-0-only pin (Ruth A5 / Grok): a 301 to a numeric path is
    // the repository-transfer shape. Redirect hops send no
    // credential and must NOT trip the F7 refusal — transfer
    // detection (Skip(Transferred)) depends on it.
    let server = MockServer::start().await;
    mount_barkway_app(&server).await;
    Mock::given(method("GET"))
        .and(path("/repos/Barkway/app"))
        .respond_with(
            ResponseTemplate::new(301)
                .insert_header("location", format!("/repositories/{NUMERIC_REPO_ID}")),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/repositories/{NUMERIC_REPO_ID}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "full_name": "Barkway/app",
        })))
        .mount(&server)
        .await;

    let (client, _cfg) = app_client(&server.uri(), None, "app-guard-transfer-hop1");
    let response = client
        .get("/repos/Barkway/app", ACCEPT)
        .await
        .expect("transfer redirect must not be refused at hop 1");
    assert_eq!(response.status, 200);
    assert!(
        response
            .final_url
            .ends_with(&format!("/repositories/{NUMERIC_REPO_ID}")),
        "final URL is the numeric transfer target: {}",
        response.final_url
    );
    let requests = server.received_requests().await.expect("recorded requests");
    let hop1 = requests
        .iter()
        .find(|r| r.url.path() == format!("/repositories/{NUMERIC_REPO_ID}"))
        .expect("hop-1 request recorded");
    assert!(
        !hop1.headers.contains_key("authorization"),
        "redirect hops send no credential (pinned pre-existing behavior)"
    );
}

#[tokio::test]
async fn static_pagination_page2_carries() {
    // Ruth pin (6) static half: static provider ignores identity;
    // page 2 carries exactly as before the fix.
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/Barkway/app/pulls"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header(
                    "link",
                    numeric_link(
                        &server.uri(),
                        "/pulls?state=all&per_page=100&sort=updated&page=2",
                    ),
                )
                .set_body_json(serde_json::json!([
                    {"number": 1, "title": "one", "state": "open"},
                ])),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/repositories/{NUMERIC_REPO_ID}/pulls")))
        .and(header("authorization", "Bearer test-static-token-value"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            {"number": 2, "title": "two", "state": "open"},
        ])))
        .mount(&server)
        .await;

    let state_dir = tempdir("app-guard-static-page2");
    let mut cfg = Config::test_defaults(&state_dir);
    cfg.api_base = server.uri();
    cfg.github_token = Some("test-static-token-value".to_string());
    let cache = HttpCache::open(&state_dir).expect("cache opens");
    let client = Client::with_cache(&cfg, cache).expect("static client builds");

    let pulls = list_pull_requests(&client, "Barkway", "app")
        .await
        .expect("static paginated PR list completes");
    assert_eq!(pulls.len(), 2);
}

#[tokio::test]
async fn pinned_pagination_page2_carries() {
    // Ruth pin (6) pinned half: a pinned installation answers the
    // empty identity, so numeric page 2 carries even before F1 —
    // regression pin that the hint path does not disturb it.
    let server = MockServer::start().await;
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
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header(
                    "link",
                    numeric_link(
                        &server.uri(),
                        "/pulls?state=all&per_page=100&sort=updated&page=2",
                    ),
                )
                .set_body_json(serde_json::json!([
                    {"number": 1, "title": "one", "state": "open"},
                ])),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/repositories/{NUMERIC_REPO_ID}/pulls")))
        .and(header("authorization", format!("Bearer {MOCK_TOKEN}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            {"number": 2, "title": "two", "state": "open"},
        ])))
        .mount(&server)
        .await;

    let (client, _cfg) = app_client(
        &server.uri(),
        Some(BARKWAY_INSTALLATION),
        "app-guard-pinned-page2",
    );
    let pulls = list_pull_requests(&client, "Barkway", "app")
        .await
        .expect("pinned paginated PR list completes");
    assert_eq!(pulls.len(), 2);
    assert_numeric_requests_carried(&server, 1).await;
}

#[tokio::test]
async fn cross_origin_hinted_request_refused_no_wire() {
    // B3 pin: the hint is consumed inside attach_bearer AFTER
    // the same-origin gate — a hinted cross-origin request is
    // refused under App auth and never reaches the wire.
    let origin_server = MockServer::start().await;
    let target_server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&target_server)
        .await;

    let (client, _cfg) = app_client(&origin_server.uri(), None, "app-guard-hint-cross");
    let url = client
        .base_url()
        .join(&format!(
            "{}/repositories/{NUMERIC_REPO_ID}/pulls",
            target_server.uri()
        ))
        .expect("absolute join parses");
    let hint = RepositoryId {
        owner: "Barkway".to_string(),
        repo: "app".to_string(),
    };
    let err = client
        .get_url_with_identity(&url, ACCEPT, Some(&hint))
        .await
        .expect_err("hinted cross-origin request must be refused under App auth");
    assert!(
        err.to_string().contains("cross-origin"),
        "typed refusal names the origin guard: {err}"
    );
    assert_eq!(recorded_count(&target_server).await, 0);
    assert_eq!(recorded_count(&origin_server).await, 0);
}

#[tokio::test]
async fn poll_label_page2_numeric_link_carries() {
    // poll.rs site: labeled-issue poll page 2 (numeric Link,
    // labels param preserved verbatim) carries.
    let server = MockServer::start().await;
    mount_barkway_app(&server).await;
    let label = DEFAULT_TICKET_LABEL_CODE;
    let issue = |n: u64| {
        serde_json::json!({
            "number": n,
            "title": format!("issue {n}"),
            "labels": [{"name": label}],
            "updated_at": "2026-01-01T00:00:00Z",
        })
    };
    Mock::given(method("GET"))
        .and(path("/repos/Barkway/app/issues"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header(
                    "link",
                    numeric_link(
                        &server.uri(),
                        &format!(
                            "/issues?state=open&labels={label}&per_page=100&sort=updated&direction=desc&page=2"
                        ),
                    ),
                )
                .set_body_json(serde_json::json!([issue(1)])),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/repositories/{NUMERIC_REPO_ID}/issues")))
        .and(header("authorization", format!("Bearer {MOCK_TOKEN}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([issue(2)])))
        .mount(&server)
        .await;

    let (client, cfg) = app_client(&server.uri(), None, "app-guard-poll-page2");
    let outcome = poll_code(&client, &cfg, &["Barkway/app".to_string()])
        .await
        .expect("labeled poll completes across numeric page 2");
    assert_eq!(outcome.summaries.len(), 2);
    assert_numeric_requests_carried(&server, 1).await;
}

#[tokio::test]
async fn issue_detail_comments_synthetic_and_events_page2_carry() {
    // issue.rs sites + Ruth pin (5): comments Link WITHOUT
    // `page=` exercises the synthetic next-page branch (numeric
    // path preserved, page=N appended) — still carries via hint.
    // Events Link carries `page=2` verbatim — also carries.
    let server = MockServer::start().await;
    mount_barkway_app(&server).await;
    let comment = |body: &str, at: &str| {
        serde_json::json!({
            "body": body,
            "user": {"login": "octocat"},
            "created_at": at,
        })
    };
    let event = |at: &str| {
        serde_json::json!({
            "event": "labeled",
            "actor": {"login": "octocat"},
            "created_at": at,
            "label": {"name": "autofix"},
        })
    };
    Mock::given(method("GET"))
        .and(path("/repos/Barkway/app/issues/7"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "number": 7, "title": "T", "body": "B", "labels": [], "state": "open",
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/Barkway/app/issues/7/comments"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("link", numeric_link(&server.uri(), "/issues/7/comments"))
                .set_body_json(serde_json::json!([comment("c1", "2026-01-01T00:00:00Z")])),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!(
            "/repositories/{NUMERIC_REPO_ID}/issues/7/comments"
        )))
        .and(header("authorization", format!("Bearer {MOCK_TOKEN}")))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!([comment("c2", "2026-01-02T00:00:00Z")])),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/Barkway/app/issues/7/events"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header(
                    "link",
                    numeric_link(&server.uri(), "/issues/7/events?page=2"),
                )
                .set_body_json(serde_json::json!([event("2026-01-01T00:00:00Z")])),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!(
            "/repositories/{NUMERIC_REPO_ID}/issues/7/events"
        )))
        .and(header("authorization", format!("Bearer {MOCK_TOKEN}")))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!([event("2026-01-02T00:00:00Z")])),
        )
        .mount(&server)
        .await;

    let (client, _cfg) = app_client(&server.uri(), None, "app-guard-issue-page2");
    let key = IssueKey {
        owner: "Barkway".to_string(),
        repo: "app".to_string(),
        number: 7,
    };
    let detail = fetch_issue_detail(&client, &key, &[])
        .await
        .expect("issue detail completes across numeric page 2s");
    assert_eq!(detail.comments.len(), 2);
    assert_eq!(detail.events.len(), 2);
    assert_numeric_requests_carried(&server, 2).await;
}

#[tokio::test]
async fn ci_check_runs_page2_numeric_link_carries() {
    // ci_status.rs site: check-runs page 2 (numeric form) carries;
    // the failure on page 2 must surface in the rollup, proving
    // the page was actually read authenticated.
    let server = MockServer::start().await;
    mount_barkway_app(&server).await;
    let sha = "0123456789abcdef0123456789abcdef01234567";
    Mock::given(method("GET"))
        .and(path(format!("/repos/Barkway/app/commits/{sha}/status")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/repos/Barkway/app/commits/{sha}/check-runs")))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header(
                    "link",
                    numeric_link(
                        &server.uri(),
                        &format!("/commits/{sha}/check-runs?filter=latest&per_page=100&page=2"),
                    ),
                )
                .set_body_json(serde_json::json!({
                    "total_count": 2,
                    "check_runs": [{"status": "completed", "conclusion": "success"}],
                })),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!(
            "/repositories/{NUMERIC_REPO_ID}/commits/{sha}/check-runs"
        )))
        .and(header("authorization", format!("Bearer {MOCK_TOKEN}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "total_count": 2,
            "check_runs": [{"status": "completed", "conclusion": "failure"}],
        })))
        .mount(&server)
        .await;

    let (client, _cfg) = app_client(&server.uri(), None, "app-guard-ci-page2");
    let rollup = fetch_ci_rollup(&client, "Barkway", "app", sha)
        .await
        .expect("CI rollup completes across numeric page 2");
    assert_eq!(rollup, CiRollup::Failure);
    assert_numeric_requests_carried(&server, 1).await;
}

#[tokio::test]
async fn sticky_marker_search_page2_numeric_link_carries() {
    // sticky_comment.rs site: marker on page 2 (numeric form) is
    // found — proving the scan read page 2 authenticated.
    let server = MockServer::start().await;
    mount_barkway_app(&server).await;
    Mock::given(method("GET"))
        .and(path("/repos/Barkway/app/issues/7/comments"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header(
                    "link",
                    numeric_link(&server.uri(), "/issues/7/comments?per_page=100&page=2"),
                )
                .set_body_json(serde_json::json!([
                    {"id": 1, "body": "plain comment"},
                ])),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!(
            "/repositories/{NUMERIC_REPO_ID}/issues/7/comments"
        )))
        .and(header("authorization", format!("Bearer {MOCK_TOKEN}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            {"id": 9, "body": marker_for_generation(2)},
        ])))
        .mount(&server)
        .await;

    let (client, _cfg) = app_client(&server.uri(), None, "app-guard-sticky-page2");
    let found =
        find_sticky_comment_by_marker(&client, "Barkway", "app", 7, MarkerTarget::Generation(2))
            .await
            .expect("marker search completes across numeric page 2");
    assert_eq!(found, Some(9));
    assert_numeric_requests_carried(&server, 1).await;
}
