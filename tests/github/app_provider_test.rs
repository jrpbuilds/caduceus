//! GitHub App provider: RS256 JWT minting, installation-token
//! exchange + caching, owner→installation resolution caching,
//! fail-closed empty-repo behaviour, and transport-level
//! per-repo routing through `Client`.

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use caduceus::config::{Config, GitHubAppConfig};
use caduceus::error::CaduceusError;
use caduceus::github::{AuthProvider, Client, GitHubAppProvider, HttpCache, MAX_BODY_BYTES};
use caduceus::review::RepositoryId;
use caduceus::worktree::GitRunner;

#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::{tempdir, test_private_key_pem};

const APP_ID: u64 = 1234567;
const INSTALLATION_ID: u64 = 194573525;
const MOCK_TOKEN: &str = "ghs_mock_installation_token_value";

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

fn provider(api_base: &str, pinned: Option<u64>) -> GitHubAppProvider {
    GitHubAppProvider::new(&app_config(pinned), test_private_key_pem(), api_base)
        .expect("provider builds from test key")
}

async fn mock_exchange(server: &MockServer, installation_id: u64, token: &str, expires_at: &str) {
    Mock::given(method("POST"))
        .and(path(format!(
            "/app/installations/{installation_id}/access_tokens"
        )))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
            "token": token,
            "expires_at": expires_at,
        })))
        .mount(server)
        .await;
}

async fn mock_installation(server: &MockServer, owner: &str, repo: &str, installation_id: u64) {
    Mock::given(method("GET"))
        .and(path(format!("/repos/{owner}/{repo}/installation")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": installation_id,
        })))
        .mount(server)
        .await;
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

fn decode_jwt_segment(jwt: &str, index: usize) -> serde_json::Value {
    let segment = jwt.split('.').nth(index).expect("jwt segment exists");
    let bytes = URL_SAFE_NO_PAD
        .decode(segment)
        .expect("jwt segment is base64url");
    serde_json::from_slice(&bytes).expect("jwt segment is json")
}

#[test]
fn invalid_pem_is_rejected_at_construction() {
    let err = GitHubAppProvider::new(&app_config(None), "not a pem", "https://api.github.com")
        .expect_err("garbage PEM must fail");
    assert!(
        err.to_string().contains("RSA PEM"),
        "error names the problem without key material: {err}"
    );
}

#[test]
fn git_username_discriminant_and_redacted_debug() {
    let provider = provider("https://api.github.com", Some(INSTALLATION_ID));
    assert_eq!(provider.git_username(), Some("x-access-token"));
    assert_eq!(provider.cache_discriminant(), format!("app:{APP_ID}"));
    let rendered = format!("{provider:?}");
    assert!(
        !rendered.contains("PRIVATE KEY"),
        "debug leaks PEM: {rendered}"
    );
    assert!(rendered.contains("GitHubAppProvider"));
}

#[tokio::test]
async fn pinned_installation_mints_rs256_jwt_and_exchanges() {
    let server = MockServer::start().await;
    mock_exchange(&server, INSTALLATION_ID, MOCK_TOKEN, "2030-01-01T00:00:00Z").await;
    let provider = provider(&server.uri(), Some(INSTALLATION_ID));

    let token = provider
        .token_for_repo(&repo("octocat", "hello-world"))
        .await
        .expect("pinned exchange yields token");
    assert_eq!(token, MOCK_TOKEN);

    let requests = server.received_requests().await.expect("recorded");
    assert_eq!(requests.len(), 1, "pin short-circuits resolution");
    let auth = requests[0]
        .headers
        .get("authorization")
        .expect("exchange carries JWT")
        .to_str()
        .expect("authorization is text");
    let jwt = auth.strip_prefix("Bearer ").expect("bearer scheme");
    let header = decode_jwt_segment(jwt, 0);
    assert_eq!(header["alg"], "RS256");
    let claims = decode_jwt_segment(jwt, 1);
    assert_eq!(claims["iss"], APP_ID);
    let iat = claims["iat"].as_i64().expect("iat numeric");
    let exp = claims["exp"].as_i64().expect("exp numeric");
    let lifetime = exp - iat;
    assert!(
        (480..=660).contains(&lifetime),
        "jwt lifetime ~10min incl. backdate, got {lifetime}"
    );
}

#[tokio::test]
async fn cached_token_avoids_second_exchange() {
    let server = MockServer::start().await;
    mock_exchange(&server, INSTALLATION_ID, MOCK_TOKEN, "2030-01-01T00:00:00Z").await;
    let provider = provider(&server.uri(), Some(INSTALLATION_ID));

    let first = provider
        .token_for_repo(&repo("octocat", "hello-world"))
        .await;
    let second = provider.token_for_repo(&repo("octocat", "other")).await;
    assert_eq!(first.as_deref(), Some(MOCK_TOKEN));
    assert_eq!(second.as_deref(), Some(MOCK_TOKEN));
    assert_eq!(
        request_count(
            &server,
            &format!("/app/installations/{INSTALLATION_ID}/access_tokens")
        )
        .await,
        1,
        "second resolution served from cache"
    );
}

#[tokio::test]
async fn near_expiry_token_is_re_minted() {
    let server = MockServer::start().await;
    // Already-expired `expires_at` must never be served from cache.
    mock_exchange(&server, INSTALLATION_ID, MOCK_TOKEN, "2020-01-01T00:00:00Z").await;
    let provider = provider(&server.uri(), Some(INSTALLATION_ID));

    for _ in 0..2 {
        let token = provider
            .token_for_repo(&repo("octocat", "hello-world"))
            .await
            .expect("exchange yields token");
        assert_eq!(token, MOCK_TOKEN);
    }
    assert_eq!(
        request_count(
            &server,
            &format!("/app/installations/{INSTALLATION_ID}/access_tokens")
        )
        .await,
        2,
        "expired cache entry re-exchanges"
    );
}

#[tokio::test]
async fn owner_resolution_cached_per_owner_two_owners_two_installations() {
    let server = MockServer::start().await;
    mock_installation(&server, "alice", "widgets", 111).await;
    mock_installation(&server, "alice", "gadgets", 111).await;
    mock_installation(&server, "bob", "things", 222).await;
    mock_exchange(&server, 111, "token-alice", "2030-01-01T00:00:00Z").await;
    mock_exchange(&server, 222, "token-bob", "2030-01-01T00:00:00Z").await;
    let provider = provider(&server.uri(), None);

    assert_eq!(
        provider
            .token_for_repo(&repo("alice", "widgets"))
            .await
            .as_deref(),
        Some("token-alice")
    );
    // Same owner, different repo: installation + token from cache.
    assert_eq!(
        provider
            .token_for_repo(&repo("alice", "gadgets"))
            .await
            .as_deref(),
        Some("token-alice")
    );
    assert_eq!(
        request_count(&server, "/repos/alice/gadgets/installation").await,
        0,
        "owner resolution cached per owner, not per repo"
    );
    assert_eq!(
        provider
            .token_for_repo(&repo("bob", "things"))
            .await
            .as_deref(),
        Some("token-bob")
    );
    assert_eq!(
        request_count(&server, "/app/installations/111/access_tokens").await,
        1
    );
    assert_eq!(
        request_count(&server, "/app/installations/222/access_tokens").await,
        1
    );
}

#[tokio::test]
async fn empty_repo_without_pin_fails_closed() {
    let server = MockServer::start().await;
    let provider = provider(&server.uri(), None);
    let token = provider.token_for_repo(&repo("", "")).await;
    assert_eq!(token, None, "no credential for empty repo without pin");
    assert!(
        server
            .received_requests()
            .await
            .expect("recorded")
            .is_empty(),
        "fail-closed makes no HTTP calls"
    );
}

#[tokio::test]
async fn empty_repo_with_pin_uses_pinned_installation() {
    let server = MockServer::start().await;
    mock_exchange(&server, INSTALLATION_ID, MOCK_TOKEN, "2030-01-01T00:00:00Z").await;
    let provider = provider(&server.uri(), Some(INSTALLATION_ID));
    assert_eq!(
        provider.token_for_repo(&repo("", "")).await.as_deref(),
        Some(MOCK_TOKEN)
    );
}

#[tokio::test]
async fn transport_sends_installation_token_for_repo_urls() {
    let server = MockServer::start().await;
    mock_exchange(&server, INSTALLATION_ID, MOCK_TOKEN, "2030-01-01T00:00:00Z").await;
    Mock::given(method("POST"))
        .and(path("/repos/octocat/hello-world/issues/7/comments"))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": 1})))
        .mount(&server)
        .await;

    // The PEM is read from the environment at client construction
    // (sync), so build inside `with_var` and do async I/O after.
    let state_dir = tempdir("app-provider-transport");
    let mut cfg = Config::test_defaults(&state_dir);
    cfg.api_base = server.uri();
    cfg.github_app = Some(app_config(Some(INSTALLATION_ID)));
    let client = temp_env::with_var(
        "CADUCEUS_GITHUB_APP_PRIVATE_KEY",
        Some(test_private_key_pem()),
        || {
            let cache = HttpCache::open(&state_dir).expect("cache opens");
            Client::with_cache(&cfg, cache).expect("client builds")
        },
    );
    assert_eq!(client.git_username(), Some("x-access-token"));
    let rendered = format!("{client:?}");
    assert!(!rendered.contains(MOCK_TOKEN));

    client
        .post(
            "/repos/octocat/hello-world/issues/7/comments",
            "application/vnd.github+json",
            b"{\"body\":\"hi\"}",
        )
        .await
        .expect("post succeeds");

    let requests = server.received_requests().await.expect("recorded");
    let comment = requests
        .iter()
        .find(|r| r.url.path() == "/repos/octocat/hello-world/issues/7/comments")
        .expect("comment request recorded");
    let auth = comment
        .headers
        .get("authorization")
        .expect("transport attaches Authorization")
        .to_str()
        .expect("authorization is text");
    assert_eq!(auth, format!("Bearer {MOCK_TOKEN}"));
}

#[tokio::test]
async fn transport_without_pin_sends_no_auth_for_non_repo_urls() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/user"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"login": "x"})))
        .mount(&server)
        .await;

    let state_dir = tempdir("app-provider-nonrepo");
    let mut cfg = Config::test_defaults(&state_dir);
    cfg.api_base = server.uri();
    cfg.github_app = Some(app_config(None));
    let client = temp_env::with_var(
        "CADUCEUS_GITHUB_APP_PRIVATE_KEY",
        Some(test_private_key_pem()),
        || {
            let cache = HttpCache::open(&state_dir).expect("cache opens");
            Client::with_cache(&cfg, cache).expect("client builds")
        },
    );
    client
        .get("/user", "application/vnd.github+json")
        .await
        .expect("get succeeds");

    let requests = server.received_requests().await.expect("recorded");
    let user_req = requests
        .iter()
        .find(|r| r.url.path() == "/user")
        .expect("user request recorded");
    assert!(
        !user_req.headers.contains_key("authorization"),
        "empty-repo App resolution fails closed: no Authorization header"
    );
    assert_eq!(
        request_count(
            &server,
            &format!("/app/installations/{INSTALLATION_ID}/access_tokens")
        )
        .await,
        0
    );
}

#[tokio::test]
async fn exchange_failure_yields_none() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!(
            "/app/installations/{INSTALLATION_ID}/access_tokens"
        )))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let provider = provider(&server.uri(), Some(INSTALLATION_ID));
    assert_eq!(
        provider
            .token_for_repo(&repo("octocat", "hello-world"))
            .await,
        None,
        "non-2xx exchange fails closed"
    );
}

#[tokio::test]
async fn installation_resolution_failure_yields_none() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/octocat/hello-world/installation"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    let provider = provider(&server.uri(), None);
    assert_eq!(
        provider
            .token_for_repo(&repo("octocat", "hello-world"))
            .await,
        None,
        "unresolvable installation fails closed"
    );
    assert_eq!(
        request_count(
            &server,
            &format!("/app/installations/{INSTALLATION_ID}/access_tokens")
        )
        .await,
        0,
        "no exchange attempted without a resolved installation"
    );
}

#[tokio::test]
async fn unsafe_repo_segment_fails_closed_without_http() {
    let server = MockServer::start().await;
    let provider = provider(&server.uri(), None);
    for bad in [
        repo("octo?admin=1", "hello-world"),
        repo("octocat", "../hello-world"),
        repo("..", "hello-world"),
        repo("octocat", "a/b"),
    ] {
        assert_eq!(
            provider.token_for_repo(&bad).await,
            None,
            "{bad:?} rejected"
        );
    }
    assert!(
        server
            .received_requests()
            .await
            .expect("recorded")
            .is_empty(),
        "unsafe segments never reach HTTP"
    );
}

#[tokio::test]
async fn transport_without_pin_resolves_installation_from_repo_url() {
    let server = MockServer::start().await;
    mock_installation(&server, "octocat", "hello-world", INSTALLATION_ID).await;
    mock_exchange(&server, INSTALLATION_ID, MOCK_TOKEN, "2030-01-01T00:00:00Z").await;
    Mock::given(method("POST"))
        .and(path("/repos/octocat/hello-world/issues/7/comments"))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": 1})))
        .mount(&server)
        .await;

    let state_dir = tempdir("app-provider-transport-nopin");
    let mut cfg = Config::test_defaults(&state_dir);
    cfg.api_base = server.uri();
    cfg.github_app = Some(app_config(None));
    let client = temp_env::with_var(
        "CADUCEUS_GITHUB_APP_PRIVATE_KEY",
        Some(test_private_key_pem()),
        || {
            let cache = HttpCache::open(&state_dir).expect("cache opens");
            Client::with_cache(&cfg, cache).expect("client builds")
        },
    );

    client
        .post(
            "/repos/octocat/hello-world/issues/7/comments",
            "application/vnd.github+json",
            b"{\"body\":\"hi\"}",
        )
        .await
        .expect("post succeeds");

    assert_eq!(
        request_count(&server, "/repos/octocat/hello-world/installation").await,
        1,
        "installation resolved from the owner/repo in the request URL"
    );
    let requests = server.received_requests().await.expect("recorded");
    let comment = requests
        .iter()
        .find(|r| r.url.path() == "/repos/octocat/hello-world/issues/7/comments")
        .expect("comment request recorded");
    let auth = comment
        .headers
        .get("authorization")
        .expect("transport attaches Authorization")
        .to_str()
        .expect("authorization is text");
    assert_eq!(auth, format!("Bearer {MOCK_TOKEN}"));
}

// Git credential pipe: per-invocation credential-
// helper delivery of the provider-resolved (username, token)
// to git transport.

async fn mock_git_401(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/repo.git/info/refs"))
        .respond_with(
            ResponseTemplate::new(401)
                .insert_header("WWW-Authenticate", "Basic realm=\"git\"")
                .set_body_string("authentication required"),
        )
        .mount(server)
        .await;
}

async fn bare_target(runner: &GitRunner, label: &str) -> std::path::PathBuf {
    let dir = tempdir(label);
    let out = runner
        .run_args(
            "init-bare",
            ["init", "--bare", "-q", &dir.to_string_lossy()],
        )
        .await
        .expect("git init runs");
    assert_eq!(out.status, Some(0), "git init failed: {}", out.stderr);
    dir
}

/// Recorded `Authorization: Basic …` headers (git transport
/// credentials only; the provider's own Bearer JWT exchange
/// traffic to the same mock server is excluded).
async fn recorded_auth_headers(server: &MockServer) -> Vec<String> {
    server
        .received_requests()
        .await
        .expect("recorded requests")
        .iter()
        .filter_map(|r| r.headers.get("authorization"))
        .map(|v| v.to_str().expect("authorization is text").to_string())
        .filter(|v| v.starts_with("Basic "))
        .collect()
}

fn basic_auth(username: &str, token: &str) -> String {
    format!("Basic {}", STANDARD.encode(format!("{username}:{token}")))
}

#[tokio::test]
async fn git_pipe_sends_installation_token_with_app_username() {
    let server = MockServer::start().await;
    mock_exchange(&server, INSTALLATION_ID, MOCK_TOKEN, "2030-01-01T00:00:00Z").await;
    mock_git_401(&server).await;

    mock_installation(&server, "octocat", "hello-world", INSTALLATION_ID).await;
    let state_dir = tempdir("git-pipe-app");
    let mut cfg = Config::test_defaults(&state_dir);
    cfg.api_base = server.uri();
    cfg.github_app = Some(app_config(None));
    let client = temp_env::with_var(
        "CADUCEUS_GITHUB_APP_PRIVATE_KEY",
        Some(test_private_key_pem()),
        || Client::with_config(&cfg).unwrap(),
    );
    let runner = GitRunner::with_client(&cfg, &client);
    assert_eq!(
        client
            .token_for_repo_async(&repo("octocat", "hello-world"))
            .await
            .as_deref(),
        Some(MOCK_TOKEN)
    );
    let dir = bare_target(&runner, "git-pipe-app-repo").await;
    let remote_url = format!("{}/repo.git", server.uri());
    let out = runner
        .run_args_with_repo_credential(
            "test-fetch",
            ["-C", &dir.to_string_lossy(), "fetch", &remote_url],
            &repo("octocat", "hello-world"),
        )
        .await
        .expect("runner returns output");
    assert_eq!(
        request_count(
            &server,
            &format!("/app/installations/{INSTALLATION_ID}/access_tokens")
        )
        .await,
        1
    );
    assert_eq!(
        request_count(&server, "/repos/octocat/hello-world/installation").await,
        1
    );
    // The mock demands auth forever, so the fetch itself fails —
    // but the retry must carry the installation token.
    assert_ne!(out.status, Some(0), "401 fetch must not succeed");
    let auths = recorded_auth_headers(&server).await;
    assert!(
        auths.contains(&basic_auth("x-access-token", MOCK_TOKEN)),
        "git retry carried installation token via credential helper; recorded: {auths:?}"
    );
}

#[tokio::test]
async fn git_pipe_without_app_config_sends_no_credential() {
    let server = MockServer::start().await;
    mock_git_401(&server).await;

    let state_dir = tempdir("git-pipe-plain");
    let mut cfg = Config::test_defaults(&state_dir);
    cfg.api_base = server.uri();
    let runner = GitRunner::new(&cfg);
    let dir = bare_target(&runner, "git-pipe-plain-repo").await;
    let remote_url = format!("{}/repo.git", server.uri());
    let out = runner
        .run_args_with_repo_credential(
            "test-fetch",
            ["-C", &dir.to_string_lossy(), "fetch", &remote_url],
            &repo("octocat", "hello-world"),
        )
        .await
        .expect("runner returns output");
    assert_ne!(out.status, Some(0));
    let auths = recorded_auth_headers(&server).await;
    assert!(
        auths.is_empty(),
        "no credential may be sent without App config or a seeded token: {auths:?}"
    );
}

#[tokio::test]
async fn git_pipe_app_failure_never_falls_back_to_seeded_token() {
    let server = MockServer::start().await;
    // Exchange always fails: under App auth the pipe must stay
    // empty even though a static seeded token also exists.
    Mock::given(method("POST"))
        .and(path(format!(
            "/app/installations/{INSTALLATION_ID}/access_tokens"
        )))
        .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
        .mount(&server)
        .await;
    mock_git_401(&server).await;

    let state_dir = tempdir("git-pipe-denied");
    let mut cfg = Config::test_defaults(&state_dir);
    cfg.api_base = server.uri();
    cfg.github_token = Some("static-seeded-token-value".to_string());
    cfg.github_app = Some(app_config(Some(INSTALLATION_ID)));
    let runner = temp_env::with_var(
        "CADUCEUS_GITHUB_APP_PRIVATE_KEY",
        Some(test_private_key_pem()),
        || GitRunner::new(&cfg),
    );
    let dir = bare_target(&runner, "git-pipe-denied-repo").await;
    let remote_url = format!("{}/repo.git", server.uri());
    let out = runner
        .run_args_with_repo_credential(
            "test-fetch",
            ["-C", &dir.to_string_lossy(), "fetch", &remote_url],
            &repo("octocat", "hello-world"),
        )
        .await
        .expect("runner returns output");
    assert_ne!(out.status, Some(0));
    let auths = recorded_auth_headers(&server).await;
    assert!(
        !auths.contains(&basic_auth("token", "static-seeded-token-value")),
        "seeded static token must never leak under App auth: {auths:?}"
    );
    assert!(
        auths.is_empty(),
        "failed App exchange sends no credential at all: {auths:?}"
    );
}

#[tokio::test]
async fn git_pipe_broken_app_config_never_falls_back_to_seeded_token() {
    let server = MockServer::start().await;
    mock_git_401(&server).await;

    let state_dir = tempdir("git-pipe-broken-app");
    let mut cfg = Config::test_defaults(&state_dir);
    cfg.api_base = server.uri();
    cfg.github_token = Some("static-seeded-token-value".to_string());
    cfg.github_app = Some(app_config(Some(INSTALLATION_ID)));
    // PEM env deliberately unset at construction: the provider
    // cannot be built, and the pipe must deny the credential
    // outright instead of falling back to the seeded static
    // token (the documented no-PAT-fallback contract).
    let runner = temp_env::with_var("CADUCEUS_GITHUB_APP_PRIVATE_KEY", None::<&str>, || {
        GitRunner::new(&cfg)
    });
    let dir = bare_target(&runner, "git-pipe-broken-app-repo").await;
    let remote_url = format!("{}/repo.git", server.uri());
    let out = runner
        .run_args_with_repo_credential(
            "test-fetch",
            ["-C", &dir.to_string_lossy(), "fetch", &remote_url],
            &repo("octocat", "hello-world"),
        )
        .await
        .expect("runner returns output");
    assert_ne!(out.status, Some(0));
    let auths = recorded_auth_headers(&server).await;
    assert!(
        auths.is_empty(),
        "broken App config must deny the credential, never fall back to seeded: {auths:?}"
    );
}

/// An oversize but *valid* exchange-shaped response: pre-fix
/// (unbounded `.json()`) this parses and mints a token, so the
/// pin fails; only the bounded reader rejects it.
fn oversize_exchange_body() -> String {
    format!(
        "{{\"token\":\"{MOCK_TOKEN}\",\"expires_at\":\"2030-01-01T00:00:00Z\",\"pad\":\"{}\"}}",
        "x".repeat(MAX_BODY_BYTES)
    )
}

/// An oversize but *valid* installation-shaped response: pre-fix
/// this resolves the installation (and the exchange mock then
/// mints), so the pin fails; only the bounded reader rejects it.
fn oversize_installation_body() -> String {
    format!(
        "{{\"id\":{INSTALLATION_ID},\"pad\":\"{}\"}}",
        "x".repeat(MAX_BODY_BYTES)
    )
}

#[tokio::test]
async fn oversize_exchange_response_fails_closed() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!(
            "/app/installations/{INSTALLATION_ID}/access_tokens"
        )))
        .respond_with(ResponseTemplate::new(201).set_body_string(oversize_exchange_body()))
        .mount(&server)
        .await;
    let provider = provider(&server.uri(), Some(INSTALLATION_ID));

    assert!(
        provider
            .token_for_repo(&repo("octocat", "hello-world"))
            .await
            .is_none(),
        "oversize token-exchange response must fail closed, never mint a token"
    );
    assert_eq!(
        request_count(
            &server,
            &format!("/app/installations/{INSTALLATION_ID}/access_tokens")
        )
        .await,
        1,
        "the exchange was attempted exactly once"
    );
}

#[tokio::test]
async fn oversize_installation_resolve_response_fails_closed() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/octocat/hello-world/installation"))
        .respond_with(ResponseTemplate::new(200).set_body_string(oversize_installation_body()))
        .mount(&server)
        .await;
    // Mounted so that pre-fix (resolution succeeds) the exchange
    // also succeeds and the pin fails on both assertions below.
    mock_exchange(&server, INSTALLATION_ID, MOCK_TOKEN, "2030-01-01T00:00:00Z").await;
    let provider = provider(&server.uri(), None);

    assert!(
        provider
            .token_for_repo(&repo("octocat", "hello-world"))
            .await
            .is_none(),
        "oversize installation-resolution response must fail closed"
    );
    assert_eq!(
        request_count(
            &server,
            &format!("/app/installations/{INSTALLATION_ID}/access_tokens")
        )
        .await,
        0,
        "no exchange is attempted without a resolved installation"
    );
}

fn app_client(api_base: &str, pinned: Option<u64>, dir_name: &str) -> Client {
    let state_dir = tempdir(dir_name);
    let mut cfg = Config::test_defaults(&state_dir);
    cfg.api_base = api_base.to_string();
    cfg.github_app = Some(app_config(pinned));
    temp_env::with_var(
        "CADUCEUS_GITHUB_APP_PRIVATE_KEY",
        Some(test_private_key_pem()),
        || {
            let cache = HttpCache::open(&state_dir).expect("cache opens");
            Client::with_cache(&cfg, cache).expect("client builds")
        },
    )
}

#[tokio::test]
async fn fractional_expires_at_is_cached() {
    let server = MockServer::start().await;
    mock_exchange(
        &server,
        INSTALLATION_ID,
        MOCK_TOKEN,
        "2030-01-01T00:00:00.123456789+00:00",
    )
    .await;
    let provider = provider(&server.uri(), Some(INSTALLATION_ID));
    for _ in 0..2 {
        assert_eq!(
            provider
                .token_for_repo(&repo("octocat", "hello-world"))
                .await
                .as_deref(),
            Some(MOCK_TOKEN)
        );
    }
    assert_eq!(
        request_count(
            &server,
            &format!("/app/installations/{INSTALLATION_ID}/access_tokens")
        )
        .await,
        1,
        "fractional RFC 3339 expires_at must cache the token"
    );
}

#[tokio::test]
async fn missing_expires_at_uses_fallback_cache_ttl() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!(
            "/app/installations/{INSTALLATION_ID}/access_tokens"
        )))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
            "token": MOCK_TOKEN,
        })))
        .mount(&server)
        .await;
    let provider = provider(&server.uri(), Some(INSTALLATION_ID));
    for _ in 0..2 {
        assert_eq!(
            provider
                .token_for_repo(&repo("octocat", "hello-world"))
                .await
                .as_deref(),
            Some(MOCK_TOKEN)
        );
    }
    assert_eq!(
        request_count(
            &server,
            &format!("/app/installations/{INSTALLATION_ID}/access_tokens")
        )
        .await,
        1,
        "missing expires_at must not remint on every call"
    );
}

#[tokio::test]
async fn unparseable_expires_at_uses_fallback_cache_ttl() {
    let server = MockServer::start().await;
    mock_exchange(&server, INSTALLATION_ID, MOCK_TOKEN, "not-a-timestamp").await;
    let provider = provider(&server.uri(), Some(INSTALLATION_ID));
    for _ in 0..2 {
        assert_eq!(
            provider
                .token_for_repo(&repo("octocat", "hello-world"))
                .await
                .as_deref(),
            Some(MOCK_TOKEN)
        );
    }
    assert_eq!(
        request_count(
            &server,
            &format!("/app/installations/{INSTALLATION_ID}/access_tokens")
        )
        .await,
        1,
        "unparseable expires_at must not remint on every call"
    );
}

#[tokio::test]
async fn exchange_404_evicts_cached_installation_id() {
    let server = MockServer::start().await;
    mock_installation(&server, "octocat", "hello-world", INSTALLATION_ID).await;
    Mock::given(method("POST"))
        .and(path(format!(
            "/app/installations/{INSTALLATION_ID}/access_tokens"
        )))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    let provider = provider(&server.uri(), None);
    assert_eq!(
        provider
            .token_for_repo(&repo("octocat", "hello-world"))
            .await,
        None
    );
    assert_eq!(
        request_count(&server, "/repos/octocat/hello-world/installation").await,
        1
    );

    server.reset().await;
    mock_installation(&server, "octocat", "hello-world", INSTALLATION_ID + 1).await;
    mock_exchange(
        &server,
        INSTALLATION_ID + 1,
        "ghs_reinstalled_token",
        "2030-01-01T00:00:00Z",
    )
    .await;
    assert_eq!(
        provider
            .token_for_repo(&repo("octocat", "hello-world"))
            .await
            .as_deref(),
        Some("ghs_reinstalled_token"),
        "404 exchange must drop the stale owner cache so reinstall recovers"
    );
    assert_eq!(
        request_count(&server, "/repos/octocat/hello-world/installation").await,
        1,
        "installation is resolved again after eviction"
    );
}

#[tokio::test]
async fn rejection_refresh_reresolves_installation() {
    let server = MockServer::start().await;
    mock_installation(&server, "octocat", "hello-world", INSTALLATION_ID).await;
    mock_exchange(&server, INSTALLATION_ID, MOCK_TOKEN, "2030-01-01T00:00:00Z").await;
    let provider = provider(&server.uri(), None);
    assert_eq!(
        provider
            .token_for_repo(&repo("octocat", "hello-world"))
            .await
            .as_deref(),
        Some(MOCK_TOKEN)
    );

    server.reset().await;
    mock_installation(&server, "octocat", "hello-world", INSTALLATION_ID + 7).await;
    mock_exchange(
        &server,
        INSTALLATION_ID + 7,
        "ghs_after_reinstall",
        "2030-01-01T00:00:00Z",
    )
    .await;
    assert_eq!(
        provider
            .token_for_repo_after_rejection(&repo("octocat", "hello-world"), MOCK_TOKEN)
            .await
            .as_deref(),
        Some("ghs_after_reinstall")
    );
    assert_eq!(
        request_count(&server, "/repos/octocat/hello-world/installation").await,
        1,
        "401 refresh drops the owner cache and resolves the installation again"
    );
}

#[tokio::test]
async fn app_token_exchange_429_surfaces_rate_limited() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(format!(
            "/app/installations/{INSTALLATION_ID}/access_tokens"
        )))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("Retry-After", "42")
                .set_body_json(serde_json::json!({ "message": "rate limited" })),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/octocat/hello-world"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({ "id": 1 })))
        .mount(&server)
        .await;
    let client = app_client(&server.uri(), Some(INSTALLATION_ID), "app-exchange-429");
    let err = client
        .get("/repos/octocat/hello-world", "application/vnd.github+json")
        .await
        .expect_err("exchange 429 must surface");
    match err {
        CaduceusError::RateLimited { reset_at, .. } => {
            assert_eq!(reset_at, 42, "Retry-After carried on App token exchange");
        }
        other => panic!("expected RateLimited, got {other:?}"),
    }
}

#[tokio::test]
async fn app_installation_lookup_429_surfaces_rate_limited() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/octocat/hello-world/installation"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("Retry-After", "17")
                .set_body_json(serde_json::json!({ "message": "rate limited" })),
        )
        .mount(&server)
        .await;
    let client = app_client(&server.uri(), None, "app-install-429");
    let err = client
        .get("/repos/octocat/hello-world", "application/vnd.github+json")
        .await
        .expect_err("installation lookup 429 must surface");
    match err {
        CaduceusError::RateLimited { reset_at, .. } => {
            assert_eq!(reset_at, 17);
        }
        other => panic!("expected RateLimited, got {other:?}"),
    }
}

#[tokio::test]
async fn app_slug_lookup_429_surfaces_rate_limited() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/app"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("Retry-After", "9")
                .set_body_json(serde_json::json!({ "message": "rate limited" })),
        )
        .mount(&server)
        .await;
    let provider = provider(&server.uri(), Some(INSTALLATION_ID));
    let err = provider
        .bot_login()
        .await
        .expect_err("GET /app 429 must surface");
    match err {
        CaduceusError::RateLimited { reset_at, .. } => {
            assert_eq!(reset_at, 9);
        }
        other => panic!("expected RateLimited, got {other:?}"),
    }
}

#[tokio::test]
async fn app_discovery_429_surfaces_rate_limited() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/app/installations"))
        .respond_with(
            ResponseTemplate::new(403)
                .insert_header("Retry-After", "25")
                .insert_header("x-ratelimit-remaining", "0")
                .set_body_json(serde_json::json!({ "message": "secondary rate limit" })),
        )
        .mount(&server)
        .await;
    let provider = provider(&server.uri(), None);
    let err = provider
        .accessible_repos(3)
        .await
        .expect_err("discovery 429/secondary limit must surface");
    match err {
        CaduceusError::RateLimited { reset_at, .. } => {
            assert_eq!(reset_at, 25);
        }
        other => panic!("expected RateLimited, got {other:?}"),
    }
}

#[tokio::test]
async fn app_installation_repos_429_surfaces_rate_limited() {
    let server = MockServer::start().await;
    mock_exchange(&server, INSTALLATION_ID, MOCK_TOKEN, "2099-01-01T00:00:00Z").await;
    Mock::given(method("GET"))
        .and(path("/installation/repositories"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("x-ratelimit-remaining", "0")
                .insert_header("Retry-After", "33")
                .set_body_json(serde_json::json!({ "message": "rate limited" })),
        )
        .mount(&server)
        .await;
    let provider = provider(&server.uri(), Some(INSTALLATION_ID));
    let err = provider
        .accessible_repos(3)
        .await
        .expect_err("installation repositories 429 must surface");
    match err {
        CaduceusError::RateLimited { reset_at, .. } => {
            assert_eq!(reset_at, 33);
        }
        other => panic!("expected RateLimited, got {other:?}"),
    }
}
