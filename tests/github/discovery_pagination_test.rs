//! discovery and labeled-issue polling.
//!
//! Each test exercises a single scenario from the spec:
//!
//! * `discover_watched_repos` follows rel="next" links up to max_pages.
//! * `discover_watched_repos` errors when max_pages is exceeded
//!   (infinite next-link loop case).
//! * `discover_watched_repos` with max_pages=0 errors immediately.
//! * `Config::from_raw` rejects `discovery_max_pages = 0`.
//! * `Config::test_defaults` sets `discovery_max_pages = 20`.

use caduceus::config::{Config, LoadContext, RawConfig, DEFAULT_DISCOVERY_MAX_PAGES};
use caduceus::github::{Client, HttpCache};
use wiremock::matchers::{method, path};
use wiremock::{Match, Mock, Request, ResponseTemplate};
#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::tempdir;
use std::path::Path;

// Helpers

fn test_config(state_dir: &Path, api_base: &str, max_pages: u32) -> Config {
    let mut cfg = Config::test_defaults(state_dir);
    cfg.api_base = api_base.to_string();
    cfg.github_token = Some("test-token".to_string());
    cfg.discovery_max_pages = max_pages;
    cfg.http_timeout_seconds = 5;
    cfg
}

/// Build a minimal JSON array of repository objects.
fn repo_page(names: &[&str]) -> String {
    let items: Vec<String> = names
        .iter()
        .map(|n| format!(r#"{{"full_name": "{n}", "archived": false, "disabled": false}}"#))
        .collect();
    format!("[{}]", items.join(","))
}

/// Build a minimal JSON array of issue objects.
fn next_link(base: &str, page: usize) -> String {
    format!("<{base}/repos?page={page}>; rel=\"next\"")
}

/// Custom wiremock matcher that matches the `page` query parameter.
struct PageQuery(usize);

impl Match for PageQuery {
    fn matches(&self, req: &Request) -> bool {
        let url = req.url.as_str();
        // Match `?page=N` in the query string.
        url.contains(&format!("page={}", self.0))
    }
}

// discover_via_api follows rel="next" links up to max_pages

#[tokio::test]
async fn discover_via_api_follows_next_links_up_to_max_pages() {
    let state_dir = tempdir("follow-links");
    let gh = wiremock::MockServer::start().await;
    let cfg = test_config(&state_dir, &gh.uri(), 5);

    // Page 1: repos + next link to page 2
    Mock::given(method("GET"))
        .and(path("/user/repos"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(repo_page(&["owner/repo-a"]))
                .insert_header("link", next_link(&gh.uri(), 2).as_str()),
        )
        .expect(1)
        .mount(&gh)
        .await;

    // Page 2: repos + next link to page 3
    Mock::given(method("GET"))
        .and(PageQuery(2))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(repo_page(&["owner/repo-b"]))
                .insert_header("link", next_link(&gh.uri(), 3).as_str()),
        )
        .expect(1)
        .mount(&gh)
        .await;

    // Page 3: repos, no next link (last page)
    Mock::given(method("GET"))
        .and(PageQuery(3))
        .respond_with(ResponseTemplate::new(200).set_body_string(repo_page(&["owner/repo-c"])))
        .expect(1)
        .mount(&gh)
        .await;

    let cache = HttpCache::open(&state_dir).expect("cache opens");
    let client = Client::with_cache(&cfg, cache).expect("client builds");
    let repos = caduceus::github::discover_watched_repos(&client, &cfg)
        .await
        .expect("discovery succeeds");

    assert_eq!(
        repos,
        vec![
            "owner/repo-a".to_string(),
            "owner/repo-b".to_string(),
            "owner/repo-c".to_string(),
        ]
    );
}

// discover_via_api errors when max_pages is exceeded (infinite loop)

#[tokio::test]
async fn discover_via_api_errors_when_max_pages_exceeded() {
    let state_dir = tempdir("infinite-loop");
    let gh = wiremock::MockServer::start().await;
    let max_pages = 3u32;
    let cfg = test_config(&state_dir, &gh.uri(), max_pages);

    // Every response returns repos + a next link. The daemon must stop
    // after max_pages requests and return an error.
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(repo_page(&["owner/repo-loop"]))
                .insert_header("link", next_link(&gh.uri(), 99).as_str()),
        )
        .mount(&gh)
        .await;

    let cache = HttpCache::open(&state_dir).expect("cache opens");
    let client = Client::with_cache(&cfg, cache).expect("client builds");
    let err = caduceus::github::discover_watched_repos(&client, &cfg)
        .await
        .expect_err("should error on page cap");

    let msg = format!("{err:?}");
    assert!(
        msg.contains("exceeded"),
        "expected 'exceeded' in error, got: {msg}"
    );
    assert!(
        msg.contains(&max_pages.to_string()),
        "expected page limit {max_pages} in error, got: {msg}"
    );

    // Verify that exactly max_pages requests were made.
    let received = gh.received_requests().await.expect("requests");
    assert_eq!(
        received.len(),
        max_pages as usize,
        "expected {} requests, got {}",
        max_pages,
        received.len()
    );
}

// discover_via_api with max_pages=0 errors immediately

#[tokio::test]
async fn discover_via_api_max_pages_zero_errors_immediately() {
    let state_dir = tempdir("zero-pages");
    let gh = wiremock::MockServer::start().await;
    let cfg = test_config(&state_dir, &gh.uri(), 0);

    // No mock should be hit because discovery errors before any HTTP call.
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_string("[]"))
        .expect(0)
        .mount(&gh)
        .await;

    let cache = HttpCache::open(&state_dir).expect("cache opens");
    let client = Client::with_cache(&cfg, cache).expect("client builds");
    let err = caduceus::github::discover_watched_repos(&client, &cfg)
        .await
        .expect_err("should error with max_pages=0");

    let msg = format!("{err:?}");
    assert!(
        msg.contains("exceeded"),
        "expected 'exceeded' in error, got: {msg}"
    );
    assert!(
        msg.contains("0"),
        "expected page limit 0 in error, got: {msg}"
    );

    // Verify no HTTP requests were made.
    let received = gh.received_requests().await.expect("requests");
    assert!(
        received.is_empty(),
        "expected 0 requests, got {}",
        received.len()
    );
}

#[test]
fn config_from_raw_rejects_discovery_max_pages_zero() {
    let yaml = r#"
        discovery_max_pages: 0
        worker_command: ["python3", "bridge.py"]
        reduced_containment_acknowledged: true
        "#;
    let raw: RawConfig = serde_yaml::from_str(yaml).expect("yaml parses");
    let ctx = LoadContext {
        env: caduceus::config::RawEnv::default(),
    };
    let err = Config::from_raw(raw, &ctx).expect_err("must reject 0");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("discovery_max_pages must be > 0"),
        "got: {msg}"
    );
}

#[test]
fn test_defaults_sets_discovery_max_pages_to_20() {
    let root = tempdir("defaults-max");
    let cfg = Config::test_defaults(&root);
    assert_eq!(cfg.discovery_max_pages, 20);
    assert_eq!(cfg.discovery_max_pages, DEFAULT_DISCOVERY_MAX_PAGES);
}
