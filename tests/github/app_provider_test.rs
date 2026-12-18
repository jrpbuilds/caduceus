//! GitHub App provider: RS256 JWT minting, installation-token
//! exchange + caching, owner→installation resolution caching,
//! fail-closed empty-repo behaviour, and transport-level
//! per-repo routing through `Client`.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use caduceus::config::{Config, GitHubAppConfig};
use caduceus::github::{AuthProvider, Client, GitHubAppProvider, HttpCache};
use caduceus::review::RepositoryId;

#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::tempdir;

const APP_ID: u64 = 1234567;
const INSTALLATION_ID: u64 = 194573525;
const MOCK_TOKEN: &str = "ghs_mock_installation_token_value";

/// Throwaway RSA key generated fresh for this test process.
/// Never committed: no key material lives in the tree.
fn test_private_key_pem() -> &'static str {
    static KEY: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    KEY.get_or_init(|| {
        use rsa::pkcs8::{EncodePrivateKey, LineEnding};
        let mut rng = getrandom::SysRng;
        rsa::PrivateKey::new(&mut rng, 2048)
            .expect("test key generates")
            .to_pkcs8_pem(LineEnding::LF)
            .expect("test key encodes as PEM")
            .to_string()
    })
}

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
