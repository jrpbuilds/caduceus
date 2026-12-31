//! App JWTs enumerate installations. Each installation token scopes its own
//! repository listing, including all same-origin pagination requests.

use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use caduceus::config::{Config, GitHubAppConfig};
use caduceus::github::poll::discover_watched_repos;
use caduceus::github::pr::list_pull_requests;
use caduceus::github::{Client, HttpCache, MAX_BODY_BYTES};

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

async fn mock_exchange(server: &MockServer, id: u64) -> String {
    let token = format!("{MOCK_TOKEN}_{id}");
    Mock::given(method("POST"))
        .and(path(format!("/app/installations/{id}/access_tokens")))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({"token": token})))
        .mount(server)
        .await;
    format!("Bearer {token}")
}

async fn mock_installation_repositories(
    server: &MockServer,
    installation_id: u64,
    repos: serde_json::Value,
) {
    let auth = mock_exchange(server, installation_id).await;
    Mock::given(method("GET"))
        .and(path("/installation/repositories"))
        .and(query_param("per_page", "100"))
        .and(header("authorization", auth))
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
            "total_count": 3,
            "repository_selection": "all",
            "repositories": [
                {"full_name": "Barkway/app", "archived": false},
                {"full_name": "Barkway/old", "archived": true},
                {"full_name": "Barkway/disabled", "disabled": true},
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
        "archived and disabled repos excluded; both installations listed; stable order"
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
        .and(query_param("state", "open"))
        .and(query_param("per_page", "100"))
        .and(query_param("sort", "created"))
        .and(query_param("direction", "asc"))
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

#[tokio::test]
async fn discovery_follows_same_origin_pagination() {
    let server = MockServer::start().await;
    mock_installations(&server).await;
    // Page 1 carries a same-origin rel="next" Link; page 2 is
    // matched by query and mounted first (wiremock prefers the
    // earliest-mounted matching mock; page 1's request carries no
    // `page` param so it falls through to the path-only mock).
    let auth = mock_exchange(&server, BARKWAY_INSTALLATION).await;
    let page2 = format!("{}/installation/repositories?page=2", server.uri());
    Mock::given(method("GET"))
        .and(path("/installation/repositories"))
        .and(header("authorization", auth.clone()))
        .and(query_param("page", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "total_count": 2,
            "repositories": [{"full_name": "Barkway/two", "archived": false}],
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/installation/repositories"))
        .and(header("authorization", auth))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({
                    "total_count": 2,
                    "repositories": [{"full_name": "Barkway/one", "archived": false}],
                }))
                .insert_header("link", format!("<{page2}>; rel=\"next\"")),
        )
        .mount(&server)
        .await;
    mock_installation_repositories(
        &server,
        JRPBUILDS_INSTALLATION,
        serde_json::json!({"total_count": 0, "repositories": []}),
    )
    .await;

    let (client, cfg) = app_client(&server.uri(), None, "app-discovery-paginated");

    let repos = discover_watched_repos(&client, &cfg)
        .await
        .expect("paginated App discovery succeeds");
    assert_eq!(
        repos,
        vec!["Barkway/one".to_string(), "Barkway/two".to_string()],
        "both pages aggregated"
    );
    assert_eq!(
        request_count(&server, "/installation/repositories").await,
        3,
        "second page fetched via the Link URL"
    );
}

#[tokio::test]
async fn repository_discovery_refreshes_a_rejected_token_once() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!(
            "/app/installations/{BARKWAY_INSTALLATION}/access_tokens"
        )))
        .respond_with(
            ResponseTemplate::new(201).set_body_json(serde_json::json!({"token":"expired"})),
        )
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/installation/repositories"))
        .and(header("authorization", "Bearer expired"))
        .respond_with(ResponseTemplate::new(401))
        .expect(1)
        .mount(&server)
        .await;
    mock_installation_repositories(
        &server,
        BARKWAY_INSTALLATION,
        serde_json::json!({"repositories":[{"full_name":"owner/repo"}]}),
    )
    .await;
    let (client, cfg) = app_client(
        &server.uri(),
        Some(BARKWAY_INSTALLATION),
        "app-discovery-refresh",
    );
    assert_eq!(
        discover_watched_repos(&client, &cfg).await.unwrap(),
        ["owner/repo"]
    );
    assert_eq!(
        request_count(&server, "/installation/repositories").await,
        2
    );
}

#[tokio::test]
async fn discovery_rejects_cross_origin_pagination() {
    let server = MockServer::start().await;
    // A compromised/misconfigured api_base could point the "next"
    // page off-origin; the App JWT must never follow it there.
    Mock::given(method("GET"))
        .and(path("/app/installations"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!([{"id": BARKWAY_INSTALLATION}]))
                .insert_header(
                    "link",
                    "<https://evil.example/app/installations?page=2>; rel=\"next\"",
                ),
        )
        .mount(&server)
        .await;

    let (client, cfg) = app_client(&server.uri(), None, "app-discovery-cross-origin");

    let err = discover_watched_repos(&client, &cfg)
        .await
        .expect_err("cross-origin pagination must be refused before following");
    assert!(
        err.to_string().contains("cross-origin"),
        "error names the refusal: {err}"
    );
    assert_eq!(
        request_count(&server, "/app/installations").await,
        1,
        "only the first (same-origin) page was fetched"
    );
}

#[tokio::test]
async fn discovery_rejects_unparseable_next_link() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/app/installations"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!([{"id": BARKWAY_INSTALLATION}]))
                .insert_header("link", "<not a url>; rel=\"next\""),
        )
        .mount(&server)
        .await;

    let (client, cfg) = app_client(&server.uri(), None, "app-discovery-bad-next");
    let err = discover_watched_repos(&client, &cfg)
        .await
        .expect_err("unparseable rel=next must fail closed");
    assert!(
        err.to_string().contains("unparseable"),
        "error names the unparseable Link: {err}"
    );
}

#[tokio::test]
async fn discovery_shares_page_budget_across_installations_and_repositories() {
    let server = MockServer::start().await;
    mock_installations(&server).await;
    let auth = mock_exchange(&server, BARKWAY_INSTALLATION).await;
    let repos_path = "/installation/repositories";
    let page2 = format!("{}{repos_path}?page=2", server.uri());
    Mock::given(method("GET"))
        .and(path(repos_path))
        .and(header("authorization", auth.clone()))
        .and(query_param("page", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "total_count": 2,
            "repositories": [{"full_name": "Barkway/two", "archived": false}],
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(repos_path))
        .and(header("authorization", auth))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({
                    "total_count": 2,
                    "repositories": [{"full_name": "Barkway/one", "archived": false}],
                }))
                .insert_header("link", format!("<{page2}>; rel=\"next\"")),
        )
        .mount(&server)
        .await;
    mock_installation_repositories(
        &server,
        JRPBUILDS_INSTALLATION,
        serde_json::json!({"total_count": 0, "repositories": []}),
    )
    .await;

    let (client, mut cfg) = app_client(&server.uri(), None, "app-discovery-shared-budget");
    // One installations page + one repositories page consume the
    // budget; the repositories next page must not get a fresh cap.
    cfg.discovery_max_pages = 2;

    let err = discover_watched_repos(&client, &cfg)
        .await
        .expect_err("shared budget is exhausted before repositories page 2");
    assert!(
        err.to_string().contains("exceeded 2 pages"),
        "error names the shared budget: {err}"
    );
    assert_eq!(
        request_count(&server, repos_path).await,
        1,
        "the over-budget repositories page is never fetched"
    );
}

#[tokio::test]
async fn discovery_honours_configured_page_budget() {
    let server = MockServer::start().await;
    let page2 = format!("{}/app/installations?page=2", server.uri());
    Mock::given(method("GET"))
        .and(path("/app/installations"))
        .and(query_param("page", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            {"id": JRPBUILDS_INSTALLATION}
        ])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/app/installations"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!([{"id": BARKWAY_INSTALLATION}]))
                .insert_header("link", format!("<{page2}>; rel=\"next\"")),
        )
        .mount(&server)
        .await;

    let (client, mut cfg) = app_client(&server.uri(), None, "app-discovery-page-budget");
    cfg.discovery_max_pages = 1;

    let err = discover_watched_repos(&client, &cfg)
        .await
        .expect_err("a second page exceeds the configured budget of 1");
    assert!(
        err.to_string().contains("exceeded 1 pages"),
        "error names the configured budget: {err}"
    );
    assert_eq!(
        request_count(&server, "/app/installations").await,
        1,
        "the over-budget page is never fetched (no silent truncation)"
    );
}

#[tokio::test]
async fn oversize_discovery_response_fails_closed_without_body_content() {
    let server = MockServer::start().await;
    // Past the shared transport cap but valid JSON (pre-fix this
    // parses and discovery proceeds, so the pin fails), with a
    // canary tail that must never surface in the error.
    let oversize = format!(
        "[{{\"id\":{BARKWAY_INSTALLATION},\"pad\":\"{}oversize-tail-canary\"}}]",
        "x".repeat(MAX_BODY_BYTES)
    );
    Mock::given(method("GET"))
        .and(path("/app/installations"))
        .respond_with(ResponseTemplate::new(200).set_body_string(oversize))
        .mount(&server)
        .await;
    let (client, cfg) = app_client(&server.uri(), None, "app-discovery-oversize");

    let err = discover_watched_repos(&client, &cfg)
        .await
        .expect_err("oversize discovery page must fail closed");
    let message = err.to_string();
    assert!(
        message.contains("/app/installations"),
        "error names the path: {message}"
    );
    assert!(
        message.contains("exceeds"),
        "error names the bound, got: {message}"
    );
    assert!(
        !message.contains("oversize-tail-canary"),
        "error must never carry body content: {message}"
    );
}

#[tokio::test]
async fn discovery_ttl_reuses_app_listing_until_cleared() {
    let server = MockServer::start().await;
    mock_installations(&server).await;
    mock_installation_repositories(
        &server,
        BARKWAY_INSTALLATION,
        serde_json::json!({
            "repositories": [{"full_name": "Barkway/app", "archived": false}],
        }),
    )
    .await;
    mock_installation_repositories(
        &server,
        JRPBUILDS_INSTALLATION,
        serde_json::json!({
            "repositories": [{"full_name": "jrpbuilds/caduceus", "archived": false}],
        }),
    )
    .await;
    let (client, cfg) = app_client(&server.uri(), None, "app-discovery-ttl");
    let first = discover_watched_repos(&client, &cfg).await.unwrap();
    let after_first = server.received_requests().await.unwrap().len();
    let second = discover_watched_repos(&client, &cfg).await.unwrap();
    assert_eq!(second, first);
    assert_eq!(
        server.received_requests().await.unwrap().len(),
        after_first,
        "repeat App discovery within TTL issues no HTTP"
    );
    client.clear_discovery_cache();
    let third = discover_watched_repos(&client, &cfg).await.unwrap();
    assert_eq!(third, first);
    assert!(
        server.received_requests().await.unwrap().len() > after_first,
        "clear_discovery_cache forces App rediscovery"
    );
}

#[tokio::test]
async fn app_discovery_replays_304_and_isolates_installation_cache_keys() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/app/installations"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("etag", "\"inst-list\"")
                .set_body_json(serde_json::json!([
                    {"id": BARKWAY_INSTALLATION},
                    {"id": JRPBUILDS_INSTALLATION},
                ])),
        )
        .mount(&server)
        .await;
    let barkway_auth = mock_exchange(&server, BARKWAY_INSTALLATION).await;
    let jrp_auth = mock_exchange(&server, JRPBUILDS_INSTALLATION).await;
    Mock::given(method("GET"))
        .and(path("/installation/repositories"))
        .and(header("authorization", barkway_auth.clone()))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("etag", "\"barkway-repos\"")
                .set_body_json(serde_json::json!({
                    "repositories": [{"full_name": "Barkway/app", "archived": false}],
                })),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/installation/repositories"))
        .and(header("authorization", jrp_auth.clone()))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("etag", "\"jrp-repos\"")
                .set_body_json(serde_json::json!({
                    "repositories": [{"full_name": "jrpbuilds/caduceus", "archived": false}],
                })),
        )
        .mount(&server)
        .await;

    let (client, cfg) = app_client(&server.uri(), None, "app-discovery-etag");
    let first = discover_watched_repos(&client, &cfg).await.unwrap();
    assert_eq!(
        first,
        vec!["Barkway/app".to_string(), "jrpbuilds/caduceus".to_string()]
    );

    client.clear_discovery_cache();
    server.reset().await;
    Mock::given(method("GET"))
        .and(path("/app/installations"))
        .and(header("if-none-match", "\"inst-list\""))
        .respond_with(ResponseTemplate::new(304))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!(
            "/app/installations/{BARKWAY_INSTALLATION}/access_tokens"
        )))
        .respond_with(ResponseTemplate::new(201).set_body_json(
            serde_json::json!({"token": format!("{MOCK_TOKEN}_{BARKWAY_INSTALLATION}")}),
        ))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!(
            "/app/installations/{JRPBUILDS_INSTALLATION}/access_tokens"
        )))
        .respond_with(ResponseTemplate::new(201).set_body_json(
            serde_json::json!({"token": format!("{MOCK_TOKEN}_{JRPBUILDS_INSTALLATION}")}),
        ))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/installation/repositories"))
        .and(header("authorization", barkway_auth))
        .and(header("if-none-match", "\"barkway-repos\""))
        .respond_with(ResponseTemplate::new(304))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/installation/repositories"))
        .and(header("authorization", jrp_auth))
        .and(header("if-none-match", "\"jrp-repos\""))
        .respond_with(ResponseTemplate::new(304))
        .mount(&server)
        .await;

    let second = discover_watched_repos(&client, &cfg)
        .await
        .expect("304 replay");
    assert_eq!(second, first, "304 replay keeps each installation's body");
}

#[tokio::test]
async fn discovery_401_invalidates_cache_so_retry_304_cannot_replay() {
    let server = MockServer::start().await;
    let auth = mock_exchange(&server, BARKWAY_INSTALLATION).await;
    Mock::given(method("GET"))
        .and(path("/installation/repositories"))
        .and(header("authorization", auth.clone()))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("etag", "\"repos-v1\"")
                .set_body_json(serde_json::json!({
                    "repositories": [{"full_name": "Barkway/app", "archived": false}],
                })),
        )
        .mount(&server)
        .await;
    let (client, cfg) = app_client(
        &server.uri(),
        Some(BARKWAY_INSTALLATION),
        "app-discovery-401-invalidate",
    );
    assert_eq!(
        discover_watched_repos(&client, &cfg).await.unwrap(),
        ["Barkway/app"]
    );

    client.clear_discovery_cache();
    server.reset().await;
    Mock::given(method("GET"))
        .and(path("/installation/repositories"))
        .and(header("authorization", auth.clone()))
        .respond_with(ResponseTemplate::new(401))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!(
            "/app/installations/{BARKWAY_INSTALLATION}/access_tokens"
        )))
        .respond_with(
            ResponseTemplate::new(201).set_body_json(serde_json::json!({"token": "fresh"})),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/installation/repositories"))
        .and(header("authorization", "Bearer fresh"))
        .respond_with(ResponseTemplate::new(304))
        .mount(&server)
        .await;

    let err = discover_watched_repos(&client, &cfg)
        .await
        .expect_err("401 retry must not replay the invalidated cache on 304");
    let message = err.to_string();
    assert!(
        message.contains("304"),
        "unexpected 304 after invalidation must fail closed: {message}"
    );
}

#[tokio::test]
async fn discovery_304_prefers_fresh_link_header() {
    let server = MockServer::start().await;
    let auth = mock_exchange(&server, BARKWAY_INSTALLATION).await;
    let page2 = format!("{}/installation/repositories?page=2", server.uri());
    Mock::given(method("GET"))
        .and(path("/installation/repositories"))
        .and(header("authorization", auth.clone()))
        .and(query_param("page", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "repositories": [{"full_name": "Barkway/old", "archived": false}],
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/installation/repositories"))
        .and(header("authorization", auth.clone()))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("etag", "\"page1\"")
                .insert_header("link", format!("<{page2}>; rel=\"next\""))
                .set_body_json(serde_json::json!({
                    "repositories": [{"full_name": "Barkway/one", "archived": false}],
                })),
        )
        .mount(&server)
        .await;
    let (client, cfg) = app_client(
        &server.uri(),
        Some(BARKWAY_INSTALLATION),
        "app-discovery-304-link",
    );
    let first = discover_watched_repos(&client, &cfg).await.unwrap();
    assert_eq!(
        first,
        vec!["Barkway/old".to_string(), "Barkway/one".to_string()]
    );

    client.clear_discovery_cache();
    server.reset().await;
    Mock::given(method("POST"))
        .and(path(format!(
            "/app/installations/{BARKWAY_INSTALLATION}/access_tokens"
        )))
        .respond_with(ResponseTemplate::new(201).set_body_json(
            serde_json::json!({"token": format!("{MOCK_TOKEN}_{BARKWAY_INSTALLATION}")}),
        ))
        .mount(&server)
        .await;
    let page3 = format!("{}/installation/repositories?page=3", server.uri());
    Mock::given(method("GET"))
        .and(path("/installation/repositories"))
        .and(query_param("page", "3"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "repositories": [{"full_name": "Barkway/new", "archived": false}],
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/installation/repositories"))
        .and(header("if-none-match", "\"page1\""))
        .respond_with(
            ResponseTemplate::new(304).insert_header("link", format!("<{page3}>; rel=\"next\"")),
        )
        .mount(&server)
        .await;

    let second = discover_watched_repos(&client, &cfg)
        .await
        .expect("304 with fresh Link");
    assert_eq!(
        second,
        vec!["Barkway/new".to_string(), "Barkway/one".to_string()],
        "fresh 304 Link must win over the cached next URL"
    );
}

#[tokio::test]
async fn jwt_discovery_quota_does_not_mask_installation_exhaustion() {
    let server = MockServer::start().await;
    let reset = (chrono::Utc::now().timestamp() + 600).to_string();
    Mock::given(method("GET"))
        .and(path("/app/installations"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-ratelimit-remaining", "4999")
                .insert_header("x-ratelimit-limit", "5000")
                .insert_header("x-ratelimit-reset", reset.clone())
                .set_body_json(serde_json::json!([{"id": BARKWAY_INSTALLATION}])),
        )
        .mount(&server)
        .await;
    mock_installation_repositories(
        &server,
        BARKWAY_INSTALLATION,
        serde_json::json!({
            "repositories": [{"full_name": "Barkway/app", "archived": false}],
        }),
    )
    .await;
    let (client, cfg) = app_client(&server.uri(), None, "app-jwt-mask");
    discover_watched_repos(&client, &cfg)
        .await
        .expect("discovery");

    Mock::given(method("GET"))
        .and(path("/repos/Barkway/app/installation"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"id": BARKWAY_INSTALLATION})),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/Barkway/app/pulls"))
        .respond_with(
            ResponseTemplate::new(403)
                .insert_header("x-ratelimit-remaining", "0")
                .insert_header("x-ratelimit-limit", "5000")
                .insert_header("x-ratelimit-reset", reset)
                .set_body_string("API rate limit exceeded"),
        )
        .mount(&server)
        .await;
    let err = client
        .get(
            "/repos/Barkway/app/pulls?state=open",
            caduceus::github::ACCEPT_VALUE,
        )
        .await
        .expect_err("installation exhausted");
    assert!(
        matches!(err, caduceus::error::CaduceusError::RateLimited { .. }),
        "got {err:?}"
    );
    let observed = client.last_rate_limit().expect("tick observation");
    assert_eq!(
        observed.remaining, 0,
        "JWT remaining:4999 must not mask installation exhaustion"
    );
}
