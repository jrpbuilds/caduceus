//! Pagination origin, Link-header, remaining-0, and discussion-fetch
//! regression pins.

use caduceus::config::Config;
use caduceus::daemon::tick::per_review::fetch_review_discussion_for_tests;
use caduceus::github::link_header::{next_url_from_link_header, parse_next_link};
use caduceus::github::{
    fetch_ci_rollup, list_pull_requests, Client, HttpCache, Response, ACCEPT_VALUE,
};
use caduceus::issue::{fetch_issue_detail, IssueKey};
use caduceus::poll::discover_watched_repos;
use wiremock::matchers::{method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::tempdir;

const TEST_TOKEN: &str = "ghp_testtoken_value_xyz";

fn mock_client(server: &MockServer) -> Client {
    let state_dir = tempdir("pagination-origin");
    let mut cfg = Config::test_defaults(&state_dir);
    cfg.api_base = server.uri();
    cfg.github_token = Some(TEST_TOKEN.to_string());
    let cache = HttpCache::open(&state_dir).expect("cache opens");
    Client::with_cache(&cfg, cache).expect("client builds")
}

fn response_with_link(link: &str) -> Response {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::LINK,
        reqwest::header::HeaderValue::from_str(link).expect("link header"),
    );
    Response {
        status: 200,
        final_url: "https://api.github.com/".to_string(),
        body: b"[]".to_vec(),
        headers,
        from_cache: false,
    }
}

#[test]
fn link_header_skips_malformed_segment_and_keeps_later_next() {
    let header = concat!(
        "not-a-link, ",
        "<https://api.github.com/user/repos?page=2>; rel=\"next\", ",
        "<https://api.github.com/user/repos?page=5>; rel=\"last\""
    );
    assert_eq!(
        next_url_from_link_header(header).as_deref(),
        Some("https://api.github.com/user/repos?page=2")
    );
}

#[test]
fn link_header_preserves_commas_inside_angle_bracket_url() {
    let header = concat!(
        "<https://api.github.com/repos/o/r/issues?ids=1,2,3&page=2>; rel=\"next\", ",
        "<https://api.github.com/repos/o/r/issues?page=9>; rel=\"last\""
    );
    assert_eq!(
        next_url_from_link_header(header).as_deref(),
        Some("https://api.github.com/repos/o/r/issues?ids=1,2,3&page=2")
    );
}

#[test]
fn parse_next_link_accepts_same_origin() {
    let api_base = url::Url::parse("https://api.github.com/").expect("base");
    let response = response_with_link("<https://api.github.com/user/repos?page=2>; rel=\"next\"");
    let next = parse_next_link(&api_base, &response)
        .expect("same-origin next")
        .expect("next present");
    assert_eq!(next.as_str(), "https://api.github.com/user/repos?page=2");
}

#[test]
fn parse_next_link_refuses_cross_origin() {
    let api_base = url::Url::parse("https://api.github.com/").expect("base");
    let response = response_with_link("<https://evil.example/user/repos?page=2>; rel=\"next\"");
    let err = parse_next_link(&api_base, &response).expect_err("cross-origin next");
    assert!(
        err.to_string().contains("cross-origin"),
        "expected cross-origin refusal: {err}"
    );
}

#[tokio::test]
async fn static_client_refuses_cross_origin_hop0() {
    let origin = MockServer::start().await;
    let target = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&target)
        .await;

    let client = mock_client(&origin);
    let url = client
        .base_url()
        .join(&format!("{}/user/repos", target.uri()))
        .expect("absolute join");
    let err = client
        .get_url(&url, ACCEPT_VALUE)
        .await
        .expect_err("PAT/static cross-origin hop-0 must be refused");
    assert!(
        err.to_string().contains("cross-origin"),
        "typed refusal names the origin guard: {err}"
    );
    assert_eq!(
        target.received_requests().await.expect("recorded").len(),
        0,
        "cross-origin hop must not be fetched"
    );
}

#[tokio::test]
async fn pr_list_refuses_cross_origin_next_under_static_auth() {
    let origin = MockServer::start().await;
    let target = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            {"number": 99, "title": "injected", "state": "open"}
        ])))
        .mount(&target)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/octocat/hello-world/pulls"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header(
                    "link",
                    format!(
                        "<{}/repos/octocat/hello-world/pulls?page=2>; rel=\"next\"",
                        target.uri()
                    ),
                )
                .set_body_json(serde_json::json!([
                    {"number": 1, "title": "one", "state": "open"}
                ])),
        )
        .mount(&origin)
        .await;

    let client = mock_client(&origin);
    let err = list_pull_requests(&client, "octocat", "hello-world")
        .await
        .expect_err("cross-origin pagination must be refused");
    assert!(
        err.to_string().contains("cross-origin"),
        "expected cross-origin refusal: {err}"
    );
    assert_eq!(
        target.received_requests().await.expect("recorded").len(),
        0,
        "cross-origin next URL must not be fetched"
    );
}

#[tokio::test]
async fn discovery_200_with_remaining_zero_still_parses() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/user/repos"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-ratelimit-remaining", "0")
                .insert_header("x-ratelimit-limit", "5000")
                .insert_header("x-ratelimit-reset", "0")
                .set_body_json(serde_json::json!([
                    {"full_name": "octocat/hello-world", "archived": false, "disabled": false}
                ])),
        )
        .mount(&server)
        .await;

    let client = mock_client(&server);
    let mut cfg = Config::test_defaults(&tempdir("remaining-zero-poll"));
    cfg.api_base = server.uri();
    cfg.watched_repos.clear();
    let repos = discover_watched_repos(&client, &cfg)
        .await
        .expect("200 page parses even when remaining reports 0");
    assert_eq!(repos, vec!["octocat/hello-world".to_string()]);
}

#[tokio::test]
async fn ci_status_200_with_remaining_zero_still_parses() {
    let server = MockServer::start().await;
    let sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    Mock::given(method("GET"))
        .and(path(format!("/repos/owner/r/commits/{sha}/status")))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-ratelimit-remaining", "0")
                .set_body_json(serde_json::json!({
                    "state": "pending",
                    "total_count": 0,
                    "statuses": []
                })),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/repos/owner/r/commits/{sha}/check-runs")))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("x-ratelimit-remaining", "0")
                .set_body_json(serde_json::json!({
                    "total_count": 1,
                    "check_runs": [{"status": "completed", "conclusion": "success"}]
                })),
        )
        .mount(&server)
        .await;

    let client = mock_client(&server);
    let rollup = fetch_ci_rollup(&client, "owner", "r", sha)
        .await
        .expect("CI 200 parses even when remaining reports 0");
    assert_eq!(rollup, caduceus::github::CiRollup::Success);
}

#[tokio::test]
async fn issue_comments_and_events_request_per_page_100() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/octocat/hello-world/issues/7"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "number": 7, "title": "T", "body": "B", "labels": [], "state": "open"
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/octocat/hello-world/issues/7/comments"))
        .and(query_param("per_page", "100"))
        .and(query_param_is_missing("page"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/octocat/hello-world/issues/7/events"))
        .and(query_param("per_page", "100"))
        .and(query_param_is_missing("page"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .expect(1)
        .mount(&server)
        .await;

    let client = mock_client(&server);
    let key = IssueKey::parse("octocat/hello-world#7").unwrap();
    fetch_issue_detail(&client, &key, &[])
        .await
        .expect("issue detail fetch uses per_page=100");
}

#[tokio::test]
async fn review_discussion_paginates_and_keeps_newest_comments() {
    let server = MockServer::start().await;
    let page2 = format!(
        "{}/repos/owner/r/issues/7/comments?per_page=100&page=2",
        server.uri()
    );
    let mut page1 = Vec::new();
    for i in 0..30 {
        page1.push(serde_json::json!({
            "body": format!("old-{i}"),
            "user": {"login": "octocat"},
            "created_at": format!("2026-01-01T00:{i:02}:00Z"),
        }));
    }
    Mock::given(method("GET"))
        .and(path("/repos/owner/r/issues/7/comments"))
        .and(query_param("per_page", "100"))
        .and(query_param_is_missing("page"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("link", format!("<{page2}>; rel=\"next\""))
                .set_body_json(page1),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/r/issues/7/comments"))
        .and(query_param("page", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            {
                "body": "newest",
                "user": {"login": "reviewer"},
                "created_at": "2026-01-02T00:00:00Z"
            }
        ])))
        .expect(1)
        .mount(&server)
        .await;

    let client = mock_client(&server);
    let discussion = fetch_review_discussion_for_tests(&client, "owner", "r", 7)
        .await
        .expect("multi-page discussion fetch");
    assert!(
        discussion.contains("@reviewer:\nnewest\n"),
        "page-2 comment must be retained: {discussion}"
    );
    assert!(
        discussion.contains("@octocat:\nold-0\n"),
        "page-1 comments must still be present under the 100-comment cap: {discussion}"
    );
}

#[tokio::test]
async fn review_discussion_refuses_cross_origin_next() {
    let origin = MockServer::start().await;
    let target = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            {"body": "injected", "user": {"login": "evil"}, "created_at": "2026-01-03T00:00:00Z"}
        ])))
        .mount(&target)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/r/issues/7/comments"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header(
                    "link",
                    format!(
                        "<{}/repos/owner/r/issues/7/comments?page=2>; rel=\"next\"",
                        target.uri()
                    ),
                )
                .set_body_json(serde_json::json!([])),
        )
        .mount(&origin)
        .await;

    let client = mock_client(&origin);
    let err = fetch_review_discussion_for_tests(&client, "owner", "r", 7)
        .await
        .expect_err("cross-origin discussion pagination must fail");
    assert!(
        err.to_string().contains("cross-origin"),
        "expected cross-origin refusal: {err}"
    );
    assert_eq!(target.received_requests().await.expect("recorded").len(), 0);
}

#[tokio::test]
async fn next_link_with_only_per_page_synthesizes_page() {
    let origin = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/r/issues/7"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "title": "t",
            "body": "b",
            "labels": [],
            "state": "open"
        })))
        .mount(&origin)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/r/issues/7/events"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&origin)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/r/issues/7/comments"))
        .and(query_param_is_missing("page"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header(
                    "link",
                    format!(
                        "<{}/repos/owner/r/issues/7/comments?per_page=100>; rel=\"next\"",
                        origin.uri()
                    ),
                )
                .set_body_json(serde_json::json!([])),
        )
        .mount(&origin)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/r/issues/7/comments"))
        .and(query_param("page", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .expect(1)
        .mount(&origin)
        .await;
    let client = mock_client(&origin);
    let key = IssueKey::parse("owner/r#7").unwrap();
    fetch_issue_detail(&client, &key, &[])
        .await
        .expect("per_page-only next link must still request page 2");
}

#[tokio::test]
async fn pr_list_detects_cyclic_next_link() {
    let origin = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/r/pulls"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header(
                    "link",
                    format!("<{}/repos/owner/r/pulls>; rel=\"next\"", origin.uri()),
                )
                .set_body_json(serde_json::json!([])),
        )
        .mount(&origin)
        .await;
    let client = mock_client(&origin);
    let err = list_pull_requests(&client, "owner", "r")
        .await
        .expect_err("cyclic next must fail");
    assert!(
        err.to_string().contains("cyclic"),
        "cycle error names the loop: {err}"
    );
}
