//! Sticky-comment publish flow tests.
//!
//! Coverage:
//!
//! - AC1: first-time create; update by id; idempotent re-finalization
//!   (byte-identical body → `Unchanged`, no PATCH).
//! - AC3: gone-state A — PATCH 404 → marker search → create-new →
//!   new id; crash-heal adoption (id None, marker present → PATCH the
//!   adopted id, no duplicate create).
//! - AC4: gone-states B (PR 404 → `PrNotFound`, zero HTTP), C
//!   (closed-unmerged → `PrClosedUnmerged`, zero HTTP), D (merged →
//!   `PrMerged` under cancel-on-merge; publishes when disabled).
//! - Voice gate: forbidden term → error before any HTTP.
//! - Marker search: paged scan finds the marker id; scans past
//!   the former 20-page cap without wedging.

use caduceus::config::{Config, PublicationMode};
use caduceus::github::merge_detect::MergeStatus;
use caduceus::github::{Client, HttpCache};
use caduceus::review::sticky_comment::{
    find_sticky_comment_by_marker, marker_for_generation, publish, render_sticky_comment,
    MarkerTarget, RenderInput, StickyOutcome, REVIEW_MARKER, STICKY_MARKER_SEARCH_MAX_PAGES,
};
use caduceus::review::{Category, Finding, RepositoryId, Review, ReviewState, Severity, Verdict};
use wiremock::matchers::{method, path, query_param, query_param_is_missing};
use wiremock::{Mock, Request, Respond, ResponseTemplate};

#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::{tempdir, MockGitHub};

const TEST_TOKEN: &str = "ghp_testtoken_value_xyz";
const TEST_LOGIN: &str = "caduceus-test";

async fn mount_user(gh: &MockGitHub) {
    Mock::given(method("GET"))
        .and(path("/user"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "login": TEST_LOGIN })),
        )
        .mount(gh.server())
        .await;
}

fn mock_client(gh: &MockGitHub) -> (Client, Config) {
    let state_dir = tempdir("sticky-publish");
    let mut cfg = Config::test_defaults(&state_dir);
    cfg.api_base = gh.uri();
    cfg.github_token = Some(TEST_TOKEN.to_string());
    let cache = HttpCache::open(&state_dir).expect("cache opens");
    let client = Client::with_cache(&cfg, cache).expect("client builds");
    (client, cfg)
}

fn sample_state() -> RepositoryId {
    RepositoryId {
        owner: "octocat".to_string(),
        repo: "hello-world".to_string(),
    }
}

fn review_state(sticky_comment_id: Option<u64>) -> ReviewState {
    let mut state = ReviewState::new(sample_state(), 42, 7);
    state.sticky_comment_id = sticky_comment_id;
    state
}

fn review() -> Review {
    Review {
        verdict: Verdict::Fail,
        summary: "found problems".to_string(),
        findings: vec![Finding {
            id: "f_0123456789abcdef0123456789abcdef".to_string(),
            severity: Severity::Blocking,
            category: Category::Correctness,
            confidence: 90,
            title: "unsafe".to_string(),
            body: "danger".to_string(),
            path: Some("src/lib.rs".to_string()),
            line: Some(3),
            line_end: Some(3),
            symbol: None,
            evidence: Vec::new(),
            repro: None,
            remediation: Some("fix it".to_string()),
            source_finder: "core".to_string(),
            verifier: None,
            legacy: false,
            finder_confidence: Some(90),
            proposed_severity: None,
            gate: None,
        }],
    }
}

fn render_input<'a>(r: &'a Review) -> RenderInput<'a> {
    RenderInput {
        review: r,
        meta: None,
        reviewed_head_sha: "abc123",
        current_head_sha: None,
        review_generation: 1,
        publication_mode: PublicationMode::Update,
        repo_full_name: None,
        show_spend: false,
        min_display_confidence: None,
    }
}

/// Update-mode render at an arbitrary generation (mode-flip tests).
fn render_input_gen<'a>(r: &'a Review, generation: u64) -> RenderInput<'a> {
    RenderInput {
        review: r,
        meta: None,
        reviewed_head_sha: "abc123",
        current_head_sha: None,
        review_generation: generation,
        publication_mode: PublicationMode::Update,
        repo_full_name: None,
        show_spend: false,
        min_display_confidence: None,
    }
}

/// New-comment-mode render at an arbitrary generation.
fn nc_render_input<'a>(r: &'a Review, generation: u64) -> RenderInput<'a> {
    RenderInput {
        review: r,
        meta: None,
        reviewed_head_sha: "abc123",
        current_head_sha: None,
        review_generation: generation,
        publication_mode: PublicationMode::NewComment,
        repo_full_name: None,
        show_spend: false,
        min_display_confidence: None,
    }
}

fn comment_json(id: u64, body: &str) -> serde_json::Value {
    serde_json::json!({ "id": id, "body": body, "user": { "login": TEST_LOGIN } })
}

// -----------------------------------------------------------------------
// Marker search
// -----------------------------------------------------------------------

#[tokio::test]
async fn marker_search_finds_marker_comment() {
    let gh = MockGitHub::start().await;
    gh.mount_paged(
        "/repos/octocat/hello-world/issues/42/comments",
        vec![
            serde_json::json!([
                comment_json(1, "a human comment"),
                comment_json(2, "another one"),
            ]),
            serde_json::json!([
                comment_json(3, "third"),
                comment_json(99, &format!("review\n{REVIEW_MARKER}\nverdict")),
            ]),
        ],
    )
    .await;
    let (client, _cfg) = mock_client(&gh);
    let found =
        find_sticky_comment_by_marker(&client, "octocat", "hello-world", 42, MarkerTarget::Latest)
            .await
            .expect("search succeeds");
    assert_eq!(found, Some(99), "marker comment id found on page 2");
}

#[tokio::test]
async fn marker_search_returns_none_when_absent() {
    let gh = MockGitHub::start().await;
    gh.mount_paged(
        "/repos/octocat/hello-world/issues/42/comments",
        vec![serde_json::json!([comment_json(1, "no marker here")])],
    )
    .await;
    let (client, _cfg) = mock_client(&gh);
    let found =
        find_sticky_comment_by_marker(&client, "octocat", "hello-world", 42, MarkerTarget::Latest)
            .await
            .expect("search succeeds");
    assert_eq!(found, None);
}

#[tokio::test]
async fn marker_search_scans_past_former_page_cap() {
    let gh = MockGitHub::start().await;
    // One more page than the former cap; no page carries the marker.
    // The scan must run off the end of the Link chain and return
    // `None` — the old hard error past the cap wedged publication
    // on long-lived PRs.
    let pages: Vec<serde_json::Value> = (0..STICKY_MARKER_SEARCH_MAX_PAGES + 1)
        .map(|p| serde_json::json!([comment_json(p as u64, &format!("page {p} without marker"))]))
        .collect();
    gh.mount_paged("/repos/octocat/hello-world/issues/42/comments", pages)
        .await;
    let (client, _cfg) = mock_client(&gh);
    let found =
        find_sticky_comment_by_marker(&client, "octocat", "hello-world", 42, MarkerTarget::Latest)
            .await
            .expect("scan completes past the former cap");
    assert_eq!(found, None);
}

#[tokio::test]
async fn latest_target_adopts_highest_generation_not_first_match() {
    let gh = MockGitHub::start().await;
    gh.mount_paged(
        "/repos/octocat/hello-world/issues/42/comments",
        vec![serde_json::json!([
            comment_json(11, &format!("review\n{REVIEW_MARKER}\nverdict")),
            comment_json(12, &format!("old\n{}\nbody", marker_for_generation(1))),
            comment_json(13, &format!("new\n{}\nbody", marker_for_generation(2))),
        ])],
    )
    .await;
    let (client, _cfg) = mock_client(&gh);
    let found =
        find_sticky_comment_by_marker(&client, "octocat", "hello-world", 42, MarkerTarget::Latest)
            .await
            .expect("search succeeds");
    assert_eq!(found, Some(13), "latest generation wins over first match");
}

#[tokio::test]
async fn generation_target_finds_exact_generation_early() {
    let gh = MockGitHub::start().await;
    gh.mount_paged(
        "/repos/octocat/hello-world/issues/42/comments",
        vec![serde_json::json!([
            comment_json(11, &format!("a\n{}\nb", marker_for_generation(1))),
            comment_json(12, &format!("b\n{}\nb", marker_for_generation(2))),
            comment_json(13, &format!("c\n{}\nb", marker_for_generation(3))),
        ])],
    )
    .await;
    let (client, _cfg) = mock_client(&gh);
    let found = find_sticky_comment_by_marker(
        &client,
        "octocat",
        "hello-world",
        42,
        MarkerTarget::Generation(2),
    )
    .await
    .expect("search succeeds");
    assert_eq!(found, Some(12), "exact generation match");
}

#[tokio::test]
async fn generation_target_returns_none_when_generation_absent() {
    let gh = MockGitHub::start().await;
    gh.mount_paged(
        "/repos/octocat/hello-world/issues/42/comments",
        vec![serde_json::json!([comment_json(
            11,
            &format!("a\n{}\nb", marker_for_generation(1))
        ),])],
    )
    .await;
    let (client, _cfg) = mock_client(&gh);
    let found = find_sticky_comment_by_marker(
        &client,
        "octocat",
        "hello-world",
        42,
        MarkerTarget::Generation(4),
    )
    .await
    .expect("search succeeds");
    assert_eq!(found, None, "no gen-4 comment exists");
}

#[tokio::test]
async fn latest_target_adopts_legacy_untagged_comment() {
    // Pre- PRs carry the untagged marker; it parses as gen 0 and
    // is adopted when it is the only marker comment.
    let gh = MockGitHub::start().await;
    gh.mount_paged(
        "/repos/octocat/hello-world/issues/42/comments",
        vec![serde_json::json!([
            comment_json(11, "human"),
            comment_json(12, &format!("legacy\n{REVIEW_MARKER}\nbody")),
        ])],
    )
    .await;
    let (client, _cfg) = mock_client(&gh);
    let found =
        find_sticky_comment_by_marker(&client, "octocat", "hello-world", 42, MarkerTarget::Latest)
            .await
            .expect("search succeeds");
    assert_eq!(found, Some(12), "legacy untagged comment adopted");
}

struct BoundedNextResponder {
    base_uri: String,
    last_page: u32,
}

impl Respond for BoundedNextResponder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let page: u32 = request
            .url
            .query_pairs()
            .find(|(k, _)| k == "page")
            .and_then(|(_, v)| v.parse::<u32>().ok())
            .unwrap_or(1);
        let mut template =
            ResponseTemplate::new(200).set_body_json(serde_json::json!([comment_json(
                u64::from(page),
                &format!("page {page} plain")
            )]));
        if page < self.last_page {
            let next = page + 1;
            let link = format!(
                "<{}/repos/octocat/hello-world/issues/42/comments?page={next}>; rel=\"next\"",
                self.base_uri
            );
            template = template.insert_header("Link", link);
        }
        template
    }
}

struct InfiniteNextResponder {
    base_uri: String,
}

impl Respond for InfiniteNextResponder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let page: u32 = request
            .url
            .query_pairs()
            .find(|(k, _)| k == "page")
            .and_then(|(_, v)| v.parse::<u32>().ok())
            .unwrap_or(1);
        let next = page + 1;
        let link = format!(
            "<{}/repos/octocat/hello-world/issues/42/comments?page={next}>; rel=\"next\"",
            self.base_uri
        );
        ResponseTemplate::new(200)
            .insert_header("Link", link)
            .set_body_json(serde_json::json!([comment_json(
                u64::from(page),
                &format!("page {page} plain")
            )]))
    }
}

struct HostileLastResponder {
    last_link: String,
    empty_after_first: bool,
}

impl Respond for HostileLastResponder {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let page = request
            .url
            .query_pairs()
            .find(|(k, _)| k == "page")
            .and_then(|(_, v)| v.parse::<u32>().ok());
        match page {
            None => ResponseTemplate::new(200)
                .insert_header("Link", self.last_link.as_str())
                .set_body_json(serde_json::json!([comment_json(1, "page 1")])),
            Some(_) if self.empty_after_first => {
                ResponseTemplate::new(200).set_body_json(serde_json::json!([]))
            }
            Some(p) => ResponseTemplate::new(200).set_body_json(serde_json::json!([comment_json(
                u64::from(p),
                &format!("page {p} plain")
            )])),
        }
    }
}

#[tokio::test]
async fn latest_scan_terminates_on_cyclic_next_link() {
    let gh = MockGitHub::start().await;
    let list_path = "/repos/octocat/hello-world/issues/42/comments";
    let link_to_2 = format!("<{}{list_path}?page=2>; rel=\"next\"", gh.uri());
    let link_to_1 = format!("<{}{list_path}?page=1>; rel=\"next\"", gh.uri());
    Mock::given(method("GET"))
        .and(path(list_path))
        .and(query_param_is_missing("page"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Link", link_to_2.clone())
                .set_body_json(serde_json::json!([comment_json(1, "page 1")])),
        )
        .mount(gh.server())
        .await;
    Mock::given(method("GET"))
        .and(path(list_path))
        .and(query_param("page", "1"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Link", link_to_2)
                .set_body_json(serde_json::json!([comment_json(1, "page 1")])),
        )
        .mount(gh.server())
        .await;
    Mock::given(method("GET"))
        .and(path(list_path))
        .and(query_param("page", "2"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Link", link_to_1)
                .set_body_json(serde_json::json!([comment_json(2, "page 2")])),
        )
        .mount(gh.server())
        .await;

    let (client, _cfg) = mock_client(&gh);
    let err =
        find_sticky_comment_by_marker(&client, "octocat", "hello-world", 42, MarkerTarget::Latest)
            .await
            .expect_err("cyclic Link chain is a hard error");
    assert!(
        err.to_string().contains("cyclic"),
        "error names the cycle: {err}"
    );
    let requests = gh.server().received_requests().await.expect("recorded");
    assert!(
        requests.len() <= 3,
        "cyclic scan must stop immediately once a URL repeats, got {}",
        requests.len()
    );
}

#[tokio::test]
async fn latest_scan_ignores_cross_origin_next_link() {
    let gh = MockGitHub::start().await;
    let list_path = "/repos/octocat/hello-world/issues/42/comments";
    Mock::given(method("GET"))
        .and(path(list_path))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header(
                    "Link",
                    "<https://evil.example.invalid/repos/octocat/hello-world/issues/42/comments?page=2>; rel=\"next\"",
                )
                .set_body_json(serde_json::json!([comment_json(1, "page 1")])),
        )
        .mount(gh.server())
        .await;

    let (client, _cfg) = mock_client(&gh);
    let found =
        find_sticky_comment_by_marker(&client, "octocat", "hello-world", 42, MarkerTarget::Latest)
            .await
            .expect("cross-origin next link ignored");
    assert_eq!(found, None);
    let requests = gh.server().received_requests().await.expect("recorded");
    assert_eq!(requests.len(), 1);
}

#[tokio::test]
async fn latest_scan_succeeds_on_exactly_max_pages() {
    let gh = MockGitHub::start().await;
    let list_path = "/repos/octocat/hello-world/issues/42/comments";
    Mock::given(method("GET"))
        .and(path(list_path))
        .respond_with(BoundedNextResponder {
            base_uri: gh.uri(),
            last_page: 200,
        })
        .mount(gh.server())
        .await;

    let (client, _cfg) = mock_client(&gh);
    let found =
        find_sticky_comment_by_marker(&client, "octocat", "hello-world", 42, MarkerTarget::Latest)
            .await
            .expect("exactly MAX_MARKER_PAGES with no rel=next succeeds");
    assert_eq!(found, None);
    let requests = gh.server().received_requests().await.expect("recorded");
    assert_eq!(
        requests.len(),
        200,
        "scan reads every page through the ceiling"
    );
}

#[tokio::test]
async fn latest_scan_enforces_page_ceiling() {
    let gh = MockGitHub::start().await;
    let list_path = "/repos/octocat/hello-world/issues/42/comments";
    Mock::given(method("GET"))
        .and(path(list_path))
        .respond_with(InfiniteNextResponder { base_uri: gh.uri() })
        .mount(gh.server())
        .await;

    let (client, _cfg) = mock_client(&gh);
    let err =
        find_sticky_comment_by_marker(&client, "octocat", "hello-world", 42, MarkerTarget::Latest)
            .await
            .expect_err("unbounded Link chain hard-errors at defensive ceiling");
    assert!(
        err.to_string().contains("exceeded 200 pages"),
        "cap exceedance is a hard error: {err}"
    );
    let requests = gh.server().received_requests().await.expect("recorded");
    assert_eq!(requests.len(), 200, "scan stops at MAX_MARKER_PAGES");
}

#[tokio::test]
async fn generation_scan_caps_hostile_rel_last_and_exits_on_empty_page() {
    let gh = MockGitHub::start().await;
    let list_path = "/repos/octocat/hello-world/issues/42/comments";
    let hostile_last = format!("<{}{list_path}?page=100000000>; rel=\"last\"", gh.uri());
    Mock::given(method("GET"))
        .and(path(list_path))
        .respond_with(HostileLastResponder {
            last_link: hostile_last,
            empty_after_first: true,
        })
        .mount(gh.server())
        .await;

    let (client, _cfg) = mock_client(&gh);
    let err = find_sticky_comment_by_marker(
        &client,
        "octocat",
        "hello-world",
        42,
        MarkerTarget::Generation(7),
    )
    .await
    .expect_err("hostile rel=last exceeds the page ceiling");
    assert!(
        err.to_string().contains("exceeded 200 pages"),
        "cap exceedance is a hard error: {err}"
    );
    let requests = gh.server().received_requests().await.expect("recorded");
    assert!(
        !requests.iter().any(|req| req
            .url
            .query_pairs()
            .any(|(k, v)| k == "page" && v == "100000000")),
        "raw hostile page=100000000 must never be requested"
    );
}

#[tokio::test]
async fn generation_scan_caps_non_empty_rel_last_at_page_ceiling() {
    let gh = MockGitHub::start().await;
    let list_path = "/repos/octocat/hello-world/issues/42/comments";
    let hostile_last = format!("<{}{list_path}?page=100000000>; rel=\"last\"", gh.uri());
    Mock::given(method("GET"))
        .and(path(list_path))
        .respond_with(HostileLastResponder {
            last_link: hostile_last,
            empty_after_first: false,
        })
        .mount(gh.server())
        .await;

    let (client, _cfg) = mock_client(&gh);
    let err = find_sticky_comment_by_marker(
        &client,
        "octocat",
        "hello-world",
        42,
        MarkerTarget::Generation(7),
    )
    .await
    .expect_err("non-empty hostile rel=last exceeds the page ceiling");
    assert!(
        err.to_string().contains("exceeded 200 pages"),
        "cap exceedance is a hard error: {err}"
    );
}

#[tokio::test]
async fn generation_scan_next_fallback_stops_on_cycle_and_ignores_cross_origin_last() {
    let gh = MockGitHub::start().await;
    let list_path = "/repos/octocat/hello-world/issues/42/comments";
    let link_page_1 = format!(
        "<https://evil.example.invalid{list_path}?page=99>; rel=\"last\", \
         <{}{list_path}?page=2>; rel=\"next\"",
        gh.uri()
    );
    let link_page_2 = format!("<{}{list_path}?page=2>; rel=\"next\"", gh.uri());
    Mock::given(method("GET"))
        .and(path(list_path))
        .and(query_param_is_missing("page"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Link", link_page_1)
                .set_body_json(serde_json::json!([comment_json(1, "page 1")])),
        )
        .mount(gh.server())
        .await;
    Mock::given(method("GET"))
        .and(path(list_path))
        .and(query_param("page", "2"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Link", link_page_2)
                .set_body_json(serde_json::json!([comment_json(2, "page 2")])),
        )
        .mount(gh.server())
        .await;

    let (client, _cfg) = mock_client(&gh);
    let found = find_sticky_comment_by_marker(
        &client,
        "octocat",
        "hello-world",
        42,
        MarkerTarget::Generation(7),
    )
    .await
    .expect_err("cyclic rel=next is a hard error");
    assert!(
        found.to_string().contains("cyclic"),
        "error names the cycle: {found}"
    );
    let requests = gh.server().received_requests().await.expect("recorded");
    assert_eq!(requests.len(), 2, "page 1 + page 2 then cyclic stop");
}

// -----------------------------------------------------------------------
// AC1: create / update / idempotent re-finalization
// -----------------------------------------------------------------------

#[tokio::test]
async fn first_publish_creates_comment() {
    let gh = MockGitHub::start().await;
    gh.mount_paged(
        "/repos/octocat/hello-world/issues/42/comments",
        vec![serde_json::json!([])],
    )
    .await;
    gh.mount_status(
        "POST",
        "/repos/octocat/hello-world/issues/42/comments",
        201,
        comment_json(777, ""),
    )
    .await;

    let (client, cfg) = mock_client(&gh);
    let r = review();
    let outcome = publish(
        &client,
        &cfg,
        "octocat",
        "hello-world",
        42,
        &review_state(None),
        &render_input(&r),
        MergeStatus::StillOpen,
    )
    .await
    .expect("publish succeeds");
    assert_eq!(
        outcome,
        StickyOutcome::Published { comment_id: 777 },
        "first-time create"
    );
}

#[tokio::test]
async fn update_by_id_patches_when_body_differs() {
    let gh = MockGitHub::start().await;
    mount_user(&gh).await;
    let r = review();
    let new_body = render_sticky_comment(&render_input(&r));
    gh.mount_status(
        "GET",
        "/repos/octocat/hello-world/issues/comments/42",
        200,
        comment_json(42, "an older, different body"),
    )
    .await;
    gh.mount_status(
        "PATCH",
        "/repos/octocat/hello-world/issues/comments/42",
        200,
        comment_json(42, &new_body),
    )
    .await;

    let (client, cfg) = mock_client(&gh);
    let outcome = publish(
        &client,
        &cfg,
        "octocat",
        "hello-world",
        42,
        &review_state(Some(42)),
        &render_input(&r),
        MergeStatus::StillOpen,
    )
    .await
    .expect("publish succeeds");
    assert_eq!(
        outcome,
        StickyOutcome::Published { comment_id: 42 },
        "update by id"
    );
    let counts = gh.counts();
    assert_eq!(counts.patch, 1, "exactly one PATCH");
}

#[tokio::test]
async fn identical_body_is_unchanged_without_patch() {
    let gh = MockGitHub::start().await;
    mount_user(&gh).await;
    let r = review();
    let body = render_sticky_comment(&render_input(&r));
    gh.mount_status(
        "GET",
        "/repos/octocat/hello-world/issues/comments/42",
        200,
        comment_json(42, &body),
    )
    .await;

    let (client, cfg) = mock_client(&gh);
    let outcome = publish(
        &client,
        &cfg,
        "octocat",
        "hello-world",
        42,
        &review_state(Some(42)),
        &render_input(&r),
        MergeStatus::StillOpen,
    )
    .await
    .expect("publish succeeds");
    assert_eq!(
        outcome,
        StickyOutcome::Unchanged { comment_id: 42 },
        "idempotent re-finalization"
    );
    let counts = gh.counts();
    assert_eq!(counts.patch, 0, "no PATCH when byte-identical");
    assert_eq!(counts.post, 0, "no create when byte-identical");
}

// -----------------------------------------------------------------------
// AC3: gone-state A — comment gone → recreate; crash-heal adoption
// -----------------------------------------------------------------------

#[tokio::test]
async fn stale_id_404_recreates_via_marker() {
    // sticky_comment_id points at a deleted comment. Marker search
    // finds comment 99 → adopt via PATCH (no duplicate create).
    let gh = MockGitHub::start().await;
    mount_user(&gh).await;
    let r = review();
    let body = render_sticky_comment(&render_input(&r));
    gh.mount_status(
        "GET",
        "/repos/octocat/hello-world/issues/comments/42",
        404,
        serde_json::json!({ "message": "Not Found" }),
    )
    .await;
    gh.mount_paged(
        "/repos/octocat/hello-world/issues/42/comments",
        vec![serde_json::json!([comment_json(
            99,
            &format!("old review\n{REVIEW_MARKER}")
        )])],
    )
    .await;
    gh.mount_status(
        "PATCH",
        "/repos/octocat/hello-world/issues/comments/99",
        200,
        comment_json(99, &body),
    )
    .await;

    let (client, cfg) = mock_client(&gh);
    let outcome = publish(
        &client,
        &cfg,
        "octocat",
        "hello-world",
        42,
        &review_state(Some(42)),
        &render_input(&r),
        MergeStatus::StillOpen,
    )
    .await
    .expect("publish succeeds");
    assert_eq!(
        outcome,
        StickyOutcome::CommentGoneRecreated { new_comment_id: 99 },
        "adopted the marker comment"
    );
    let counts = gh.counts();
    assert_eq!(counts.post, 0, "no duplicate create when adoption works");
    assert_eq!(counts.patch, 1, "one PATCH onto the adopted id");
}

#[tokio::test]
async fn stale_id_404_creates_new_when_marker_absent() {
    let gh = MockGitHub::start().await;
    let r = review();
    gh.mount_status(
        "GET",
        "/repos/octocat/hello-world/issues/comments/42",
        404,
        serde_json::json!({ "message": "Not Found" }),
    )
    .await;
    gh.mount_paged(
        "/repos/octocat/hello-world/issues/42/comments",
        vec![serde_json::json!([comment_json(5, "no marker")])],
    )
    .await;
    gh.mount_status(
        "POST",
        "/repos/octocat/hello-world/issues/42/comments",
        201,
        comment_json(888, ""),
    )
    .await;

    let (client, cfg) = mock_client(&gh);
    let outcome = publish(
        &client,
        &cfg,
        "octocat",
        "hello-world",
        42,
        &review_state(Some(42)),
        &render_input(&r),
        MergeStatus::StillOpen,
    )
    .await
    .expect("publish succeeds");
    assert_eq!(
        outcome,
        StickyOutcome::CommentGoneRecreated {
            new_comment_id: 888
        },
        "create-new when no marker exists"
    );
}

#[tokio::test]
async fn crash_heal_adopts_orphaned_marker_comment() {
    // Crash between create and id-persist: sticky_comment_id is None
    // but the marker comment exists on GitHub. publish must adopt it
    // (PATCH) and NOT create a duplicate.
    let gh = MockGitHub::start().await;
    mount_user(&gh).await;
    let r = review();
    let body = render_sticky_comment(&render_input(&r));
    gh.mount_paged(
        "/repos/octocat/hello-world/issues/42/comments",
        vec![serde_json::json!([comment_json(
            99,
            &format!("{REVIEW_MARKER}\nolder body")
        )])],
    )
    .await;
    gh.mount_status(
        "GET",
        "/repos/octocat/hello-world/issues/comments/99",
        200,
        comment_json(99, "older body on the wire"),
    )
    .await;
    gh.mount_status(
        "PATCH",
        "/repos/octocat/hello-world/issues/comments/99",
        200,
        comment_json(99, &body),
    )
    .await;

    let (client, cfg) = mock_client(&gh);
    let outcome = publish(
        &client,
        &cfg,
        "octocat",
        "hello-world",
        42,
        &review_state(None),
        &render_input(&r),
        MergeStatus::StillOpen,
    )
    .await
    .expect("publish succeeds");
    assert_eq!(
        outcome,
        StickyOutcome::Published { comment_id: 99 },
        "adopted the orphaned marker comment"
    );
    let counts = gh.counts();
    assert_eq!(counts.post, 0, "no duplicate create");
    assert_eq!(counts.patch, 1, "adoption PATCH");
}

#[tokio::test]
async fn crash_heal_identical_body_is_unchanged() {
    // Crash-heal where the orphaned comment already carries the exact
    // body: adoption returns Unchanged, no mutation at all.
    let gh = MockGitHub::start().await;
    mount_user(&gh).await;
    let r = review();
    let body = render_sticky_comment(&render_input(&r));
    gh.mount_status(
        "GET",
        "/repos/octocat/hello-world/issues/comments/99",
        200,
        comment_json(99, &body),
    )
    .await;
    gh.mount_paged(
        "/repos/octocat/hello-world/issues/42/comments",
        vec![serde_json::json!([comment_json(
            99,
            &format!("{REVIEW_MARKER}\nplaceholder")
        )])],
    )
    .await;

    let (client, cfg) = mock_client(&gh);
    let outcome = publish(
        &client,
        &cfg,
        "octocat",
        "hello-world",
        42,
        &review_state(None),
        &render_input(&r),
        MergeStatus::StillOpen,
    )
    .await
    .expect("publish succeeds");
    assert_eq!(outcome, StickyOutcome::Unchanged { comment_id: 99 });
    let counts = gh.counts();
    assert_eq!(counts.mutations(), 0, "no mutation for identical body");
}

// -----------------------------------------------------------------------
// AC4: gone-states B / C / D
// -----------------------------------------------------------------------

#[tokio::test]
async fn pr_not_found_is_quiet_skip_with_no_http() {
    let gh = MockGitHub::start().await;
    let (client, cfg) = mock_client(&gh);
    let r = review();
    let outcome = publish(
        &client,
        &cfg,
        "octocat",
        "hello-world",
        42,
        &review_state(Some(42)),
        &render_input(&r),
        MergeStatus::NotFound,
    )
    .await
    .expect("quiet skip is not an error");
    assert_eq!(outcome, StickyOutcome::PrNotFound);
    assert_eq!(gh.counts().mutations(), 0, "never recreate");
    assert_eq!(gh.counts().total(), 0, "no HTTP at all");
}

#[tokio::test]
async fn pr_closed_unmerged_is_quiet_skip_with_no_http() {
    let gh = MockGitHub::start().await;
    let (client, cfg) = mock_client(&gh);
    let r = review();
    let outcome = publish(
        &client,
        &cfg,
        "octocat",
        "hello-world",
        42,
        &review_state(Some(42)),
        &render_input(&r),
        MergeStatus::ClosedWithoutMerge,
    )
    .await
    .expect("quiet skip is not an error");
    assert_eq!(outcome, StickyOutcome::PrClosedUnmerged);
    assert_eq!(gh.counts().mutations(), 0, "no mutation");
    assert_eq!(gh.counts().total(), 0, "no HTTP at all");
}

#[tokio::test]
async fn pr_merged_is_quiet_skip_with_no_http() {
    let gh = MockGitHub::start().await;
    let (client, cfg) = mock_client(&gh);
    let r = review();
    let outcome = publish(
        &client,
        &cfg,
        "octocat",
        "hello-world",
        42,
        &review_state(None),
        &render_input(&r),
        MergeStatus::Merged {
            merge_commit_sha: "ff00ff".to_string(),
        },
    )
    .await
    .expect("publish returns for merged PR");
    assert_eq!(
        outcome,
        StickyOutcome::PrMerged,
        "merged PRs quiet-skip under default cancel_on_merge"
    );
    assert_eq!(gh.counts().total(), 0, "no HTTP on merged quiet skip");
}

#[tokio::test]
async fn pr_merged_publishes_when_cancel_disabled() {
    let gh = MockGitHub::start().await;
    gh.mount_paged(
        "/repos/octocat/hello-world/issues/42/comments",
        vec![serde_json::json!([])],
    )
    .await;
    gh.mount_status(
        "POST",
        "/repos/octocat/hello-world/issues/42/comments",
        201,
        comment_json(901, ""),
    )
    .await;

    let (client, mut cfg) = mock_client(&gh);
    cfg.review = Some(caduceus::config::ReviewConfig {
        instruction: String::new(),
        show_spend: false,
        tool_batching: false,
        coverage_token_nudge: false,
        saturation_clean_exit_guard: false,
        checks_enabled: true,
        min_display_confidence: None,
        draft_pull_requests: false,
        rerun_command: "/caduceus review".to_string(),
        fork_policy: None,
        publication_mode: PublicationMode::Update,
        engine: caduceus::config::ReviewEngine::Oci,
        gate_mode: caduceus::config::GateMode::SeverityVerdict,
        require_ci_pass: false,
        cancel_if_merged: false,
        merge_poll_interval_seconds: 30,
        token_ceiling: 6_000_000,
        max_changed_files: caduceus::infra::config::DEFAULT_MAX_CHANGED_FILES,
        budget_preset: caduceus::config::BudgetPreset::Recommended,
        limits: caduceus::config::ExpertLimits::default(),
        usd_ceiling_micro: None,
        usd_pricing_lookup: false,
        usd_rates: Default::default(),
        usd_rate_sources: Default::default(),
    });
    let r = review();
    let outcome = publish(
        &client,
        &cfg,
        "octocat",
        "hello-world",
        42,
        &review_state(None),
        &render_input(&r),
        MergeStatus::Merged {
            merge_commit_sha: "ff00ff".to_string(),
        },
    )
    .await
    .expect("publish succeeds when cancel disabled");
    assert_eq!(
        outcome,
        StickyOutcome::Published { comment_id: 901 },
        "cancel_if_merged: false restores publish-on-merge"
    );
}

// -----------------------------------------------------------------------
// Voice gate (fires inside the wrappers before HTTP)
// -----------------------------------------------------------------------

#[tokio::test]
async fn voice_gate_blocks_publish_before_http() {
    let gh = MockGitHub::start().await;
    let (_client, mut cfg) = mock_client(&gh);
    cfg.comment_forbidden_strings = vec!["secret".to_string()];
    let state_dir = tempdir("sticky-voice");
    cfg.api_base = gh.uri();
    cfg.github_token = Some(TEST_TOKEN.to_string());
    let cache = HttpCache::open(&state_dir).expect("cache opens");
    let client = Client::with_cache(&cfg, cache).expect("client builds");

    // A review whose rendered body contains the forbidden term.
    let r = Review {
        verdict: Verdict::Pass,
        summary: "the secret is out".to_string(),
        findings: vec![],
    };
    let err = publish(
        &client,
        &cfg,
        "octocat",
        "hello-world",
        42,
        &review_state(None),
        &render_input(&r),
        MergeStatus::StillOpen,
    )
    .await
    .expect_err("voice gate blocks");
    assert!(err.to_string().contains("forbidden"), "voice error: {err}");
    // The gate fires before the marker search hits the network: even
    // though nothing is mounted, no request was made.
    assert_eq!(gh.counts().total(), 0, "no HTTP before the gate");
}

// New-comment publication mode — fresh comment per
// generation, history untouched

#[tokio::test]
async fn new_comment_gen2_creates_second_comment_without_patching_history() {
    let gh = MockGitHub::start().await;
    let r = review();
    let gen1_body = render_sticky_comment(&nc_render_input(&r, 1));
    let _gen2_body = render_sticky_comment(&nc_render_input(&r, 2));
    // Comment list: gen-1 comment still on the wire.
    gh.mount_paged(
        "/repos/octocat/hello-world/issues/42/comments",
        vec![serde_json::json!([comment_json(50, &gen1_body)])],
    )
    .await;
    gh.mount_status(
        "POST",
        "/repos/octocat/hello-world/issues/42/comments",
        201,
        comment_json(51, ""),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let mut state = review_state(Some(50)); // points at gen-1 comment
    state.review_generation = 2;
    let outcome = publish(
        &client,
        &cfg,
        "octocat",
        "hello-world",
        42,
        &state,
        &nc_render_input(&r, 2),
        MergeStatus::StillOpen,
    )
    .await
    .expect("publish succeeds");
    assert_eq!(outcome, StickyOutcome::Published { comment_id: 51 });
    let counts = gh.counts();
    assert_eq!(
        counts.patch, 0,
        "history is never PATCHed in new_comment mode"
    );
    assert_eq!(counts.post, 1, "exactly one new comment");
}

#[tokio::test]
async fn new_comment_byte_identical_republish_is_unchanged() {
    let gh = MockGitHub::start().await;
    mount_user(&gh).await;
    let r = review();
    let gen2_body = render_sticky_comment(&nc_render_input(&r, 2));
    gh.mount_paged(
        "/repos/octocat/hello-world/issues/42/comments",
        vec![serde_json::json!([
            comment_json(50, &render_sticky_comment(&nc_render_input(&r, 1))),
            comment_json(51, &gen2_body),
        ])],
    )
    .await;
    gh.mount_status(
        "GET",
        "/repos/octocat/hello-world/issues/comments/51",
        200,
        comment_json(51, &gen2_body),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let mut state = review_state(Some(51));
    state.review_generation = 2;
    let outcome = publish(
        &client,
        &cfg,
        "octocat",
        "hello-world",
        42,
        &state,
        &nc_render_input(&r, 2),
        MergeStatus::StillOpen,
    )
    .await
    .expect("publish succeeds");
    assert_eq!(outcome, StickyOutcome::Unchanged { comment_id: 51 });
    let counts = gh.counts();
    assert_eq!(counts.patch, 0);
    assert_eq!(counts.post, 0, "no third comment");
}

#[tokio::test]
async fn new_comment_crash_heal_adopts_gen_comment_via_marker() {
    // Create succeeded, id never persisted: sticky_comment_id still
    // points at the gen-1 comment. The gen-2 marker search must adopt
    // the gen-2 comment — no duplicate, no history PATCH.
    let gh = MockGitHub::start().await;
    mount_user(&gh).await;
    let r = review();
    let gen2_body = render_sticky_comment(&nc_render_input(&r, 2));
    gh.mount_paged(
        "/repos/octocat/hello-world/issues/42/comments",
        vec![serde_json::json!([
            comment_json(50, &render_sticky_comment(&nc_render_input(&r, 1))),
            comment_json(51, &gen2_body),
        ])],
    )
    .await;
    gh.mount_status(
        "GET",
        "/repos/octocat/hello-world/issues/comments/51",
        200,
        comment_json(51, &gen2_body),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let mut state = review_state(Some(50)); // stale: gen-1 id
    state.review_generation = 2;
    let outcome = publish(
        &client,
        &cfg,
        "octocat",
        "hello-world",
        42,
        &state,
        &nc_render_input(&r, 2),
        MergeStatus::StillOpen,
    )
    .await
    .expect("publish succeeds");
    assert_eq!(outcome, StickyOutcome::Unchanged { comment_id: 51 });
    let counts = gh.counts();
    assert_eq!(counts.patch, 0);
    assert_eq!(counts.post, 0, "crash-heal never duplicates");
}

#[tokio::test]
async fn new_comment_deleted_latest_gen_recreates_historical_left_alone() {
    // gen-2 comment deleted by a human; gen-1 comment still present.
    // Publish gen 2 again: recreate gen-2 (create), never PATCH gen-1.
    let gh = MockGitHub::start().await;
    let r = review();
    gh.mount_paged(
        "/repos/octocat/hello-world/issues/42/comments",
        vec![serde_json::json!([comment_json(
            50,
            &render_sticky_comment(&nc_render_input(&r, 1)),
        )])],
    )
    .await;
    gh.mount_status(
        "POST",
        "/repos/octocat/hello-world/issues/42/comments",
        201,
        comment_json(52, ""),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let mut state = review_state(Some(51)); // deleted gen-2 id
    state.review_generation = 2;
    let outcome = publish(
        &client,
        &cfg,
        "octocat",
        "hello-world",
        42,
        &state,
        &nc_render_input(&r, 2),
        MergeStatus::StillOpen,
    )
    .await
    .expect("publish succeeds");
    assert!(
        matches!(
            outcome,
            StickyOutcome::Published { comment_id: 52 }
                | StickyOutcome::CommentGoneRecreated { new_comment_id: 52 }
        ),
        "gen-2 recreated: {outcome:?}"
    );
    let counts = gh.counts();
    assert_eq!(counts.patch, 0, "historical gen-1 comment untouched");
}

#[tokio::test]
async fn update_flip_adopts_latest_gen_when_id_lost() {
    // PR ran in new_comment mode (gen 1..3 comments exist); operator
    // flipped to update; sticky_comment_id was lost (crash). The
    // Latest search must adopt gen-3, NOT the first (gen-1) comment.
    let gh = MockGitHub::start().await;
    mount_user(&gh).await;
    let r = review();
    gh.mount_paged(
        "/repos/octocat/hello-world/issues/42/comments",
        vec![serde_json::json!([
            comment_json(50, &format!("g1\n{}\nb", marker_for_generation(1))),
            comment_json(51, &format!("g2\n{}\nb", marker_for_generation(2))),
            comment_json(52, &format!("g3\n{}\nb", marker_for_generation(3))),
        ])],
    )
    .await;
    let gen4_body = render_sticky_comment(&render_input_gen(&r, 4)); // update mode
    gh.mount_status(
        "GET",
        "/repos/octocat/hello-world/issues/comments/52",
        200,
        comment_json(52, "stale gen-3 body"),
    )
    .await;
    gh.mount_status(
        "PATCH",
        "/repos/octocat/hello-world/issues/comments/52",
        200,
        comment_json(52, &gen4_body),
    )
    .await;
    let (client, cfg) = mock_client(&gh);
    let mut state = review_state(None); // id lost
    state.review_generation = 4;
    let outcome = publish(
        &client,
        &cfg,
        "octocat",
        "hello-world",
        42,
        &state,
        &render_input_gen(&r, 4),
        MergeStatus::StillOpen,
    )
    .await
    .expect("publish succeeds");
    assert_eq!(outcome, StickyOutcome::Published { comment_id: 52 });
    let counts = gh.counts();
    assert_eq!(counts.patch, 1, "exactly the gen-3 comment PATCHed");
    assert_eq!(counts.post, 0, "update mode never creates a second comment");
}
