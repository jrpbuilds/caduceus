use super::*;
use crate::github::HttpCache;
use crate::infra::config::GitHubAppConfig;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const MOCK_TOKEN: &str = "ghs_mock_installation_token_value";

fn test_pem() -> String {
    use rsa::pkcs8::{EncodePrivateKey, LineEnding};
    let mut rng = getrandom::SysRng;
    rsa::PrivateKey::new(&mut rng, 2048)
        .expect("test key generates")
        .to_pkcs8_pem(LineEnding::LF)
        .expect("test key encodes as PEM")
        .to_string()
}

#[tokio::test]
async fn list_pr_comments_page2_numeric_link_carries() {
    // CAD-152: the rerun comment scan paginates via numeric
    // `/repositories/{id}/…` Link URLs; page 2 must carry the
    // installation credential via the threaded hint.
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/Barkway/app/installation"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": 194573525,
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/app/installations/194573525/access_tokens"))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
            "token": MOCK_TOKEN,
            "expires_at": "2030-01-01T00:00:00Z",
        })))
        .mount(&server)
        .await;
    let comment = |body: &str| {
        serde_json::json!({
            "body": body,
            "user": {"login": "octocat"},
            "created_at": "2026-01-01T00:00:00Z",
        })
    };
    Mock::given(method("GET"))
        .and(path("/repos/Barkway/app/issues/7/comments"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header(
                    "link",
                    format!(
                        "<{}/repositories/1298625952/issues/7/comments?per_page=100&page=2>; rel=\"next\"",
                        server.uri()
                    ),
                )
                .set_body_json(serde_json::json!([comment("first")])),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repositories/1298625952/issues/7/comments"))
        .and(header("authorization", format!("Bearer {MOCK_TOKEN}")))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!([comment("second")])),
        )
        .mount(&server)
        .await;

    let state_dir =
        std::env::temp_dir().join(format!("caduceus-rerun-page2-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&state_dir);
    std::fs::create_dir_all(&state_dir).expect("state dir");
    let mut cfg = Config::test_defaults(&state_dir);
    cfg.api_base = server.uri();
    cfg.github_app = Some(GitHubAppConfig {
        app_id: 1234567,
        private_key_path: None,
        private_key_env: Some("CADUCEUS_GITHUB_APP_PRIVATE_KEY".to_string()),
        installation_id: None,
    });
    let client = temp_env::with_var("CADUCEUS_GITHUB_APP_PRIVATE_KEY", Some(test_pem()), || {
        let cache = HttpCache::open(&state_dir).expect("cache opens");
        Client::with_cache(&cfg, cache).expect("client builds")
    });

    let comments = list_pr_comments(&client, "Barkway", "app", 7)
        .await
        .expect("rerun comment scan completes across numeric page 2");
    assert_eq!(comments.len(), 2);
    let requests = server.received_requests().await.expect("recorded requests");
    let page2 = requests
        .iter()
        .find(|r| r.url.path() == "/repositories/1298625952/issues/7/comments")
        .expect("page-2 request recorded");
    assert_eq!(
        page2
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok()),
        Some(format!("Bearer {MOCK_TOKEN}").as_str()),
        "page-2 request carries the installation token"
    );
    let _ = std::fs::remove_dir_all(&state_dir);
}
