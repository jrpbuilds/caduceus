//! Hybrid publication mode (`update_notify_on_change`)
//! transport-level pins: recorded requests (PATCH vs create
//! counts per scenario), banner rendering, exactly-once in both
//! lanes, mode-flip adoption, and the >cap-page marker search.

use caduceus::config::{Config, PublicationMode};
use caduceus::github::merge_detect::MergeStatus;
use caduceus::github::{Client, HttpCache};
use caduceus::review::sticky_comment::{
    find_sticky_comment_by_marker, marker_for_generation, notify_marker_for_generation, publish,
    render_sticky_comment, MarkerTarget, RenderInput, StickyOutcome,
};
use caduceus::review::{Category, Finding, RepositoryId, Review, ReviewState, Severity, Verdict};
use wiremock::matchers::{method, path, query_param, query_param_is_missing};
use wiremock::{Mock, ResponseTemplate};

use crate::fixtures;

use fixtures::{tempdir, MockGitHub};

const TEST_TOKEN: &str = "ghp_testtoken_value_xyz";
const TEST_LOGIN: &str = "caduceus-test";
const LIST_PATH: &str = "/repos/octocat/hello-world/issues/42/comments";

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
    let state_dir = tempdir("sticky-hybrid");
    let mut cfg = Config::test_defaults(&state_dir);
    cfg.api_base = gh.uri();
    cfg.github_token = Some(TEST_TOKEN.to_string());
    let cache = HttpCache::open(&state_dir).expect("cache opens");
    let client = Client::with_cache(&cfg, cache).expect("client builds");
    (client, cfg)
}

fn review_with(verdict: Verdict) -> Review {
    let severity = match verdict {
        Verdict::Fail => Severity::Blocking,
        Verdict::Pass => Severity::Warning,
    };
    Review {
        verdict,
        summary: format!("summary for {verdict:?}"),
        findings: vec![Finding {
            id: "f_0123456789abcdef0123456789abcdef".to_string(),
            severity,
            category: Category::Correctness,
            confidence: 90,
            title: "something".to_string(),
            body: "details".to_string(),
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

fn state_with(
    sticky_comment_id: Option<u64>,
    last_published_verdict: Option<Verdict>,
) -> ReviewState {
    let mut state = ReviewState::new(
        RepositoryId {
            owner: "octocat".to_string(),
            repo: "hello-world".to_string(),
        },
        42,
        7,
    );
    state.sticky_comment_id = sticky_comment_id;
    state.last_published_verdict = last_published_verdict;
    state
}

fn hybrid_input<'a>(r: &'a Review, generation: u64) -> RenderInput<'a> {
    RenderInput {
        review: r,
        meta: None,
        reviewed_head_sha: "abc123",
        current_head_sha: None,
        review_generation: generation,
        publication_mode: PublicationMode::UpdateNotifyOnChange,
        repo_full_name: None,
        show_spend: false,
        min_display_confidence: None,
        is_fork: false,
        rerun_command: None,
    }
}

fn comment_json(id: u64, body: &str) -> serde_json::Value {
    serde_json::json!({ "id": id, "body": body, "user": { "login": TEST_LOGIN } })
}

fn single_path(id: u64) -> String {
    format!("/repos/octocat/hello-world/issues/comments/{id}")
}

/// Bodies of recorded requests with the given HTTP method,
/// in arrival order.
fn bodies_of(gh: &MockGitHub, http_method: &str) -> Vec<String> {
    gh.received_requests()
        .iter()
        .filter(|req| req.method.as_str() == http_method)
        .map(|req| String::from_utf8_lossy(&req.body).into_owned())
        .collect()
}

// -----------------------------------------------------------------------
// Hybrid lanes
// -----------------------------------------------------------------------

#[tokio::test]
async fn hybrid_first_publication_creates_sticky_and_notify() {
    let gh = MockGitHub::start().await;
    gh.mount_paged(LIST_PATH, vec![serde_json::json!([])]).await;
    gh.mount_status("POST", LIST_PATH, 201, comment_json(901, ""))
        .await;
    let (client, cfg) = mock_client(&gh);
    let review = review_with(Verdict::Pass);
    let state = state_with(None, None);
    let outcome = publish(
        &client,
        &cfg,
        "octocat",
        "hello-world",
        42,
        &state,
        &hybrid_input(&review, 1),
        MergeStatus::StillOpen,
    )
    .await
    .expect("publish succeeds");
    assert_eq!(outcome, StickyOutcome::Published { comment_id: 901 });
    let counts = gh.counts();
    assert_eq!(counts.post, 2, "sticky create + notify create");
    assert_eq!(counts.patch, 0);
    assert_eq!(counts.delete, 0);
    let posts = bodies_of(&gh, "POST");
    assert!(
        posts[0].contains(&marker_for_generation(1)),
        "sticky body carries the sticky gen marker: {}",
        posts[0]
    );
    assert!(
        posts[1].contains(&notify_marker_for_generation(1)),
        "notify body carries the notify gen marker: {}",
        posts[1]
    );
    assert_eq!(
        posts[1].replace(&notify_marker_for_generation(1), &marker_for_generation(1)),
        posts[0],
        "notify carries the full sticky body modulo the marker"
    );
}

#[tokio::test]
async fn hybrid_same_verdict_patches_sticky_only() {
    let gh = MockGitHub::start().await;
    mount_user(&gh).await;
    gh.mount_status("GET", &single_path(901), 200, comment_json(901, "stale"))
        .await;
    gh.mount_status("PATCH", &single_path(901), 200, comment_json(901, ""))
        .await;
    let (client, cfg) = mock_client(&gh);
    let review = review_with(Verdict::Pass);
    let state = state_with(Some(901), Some(Verdict::Pass));
    let outcome = publish(
        &client,
        &cfg,
        "octocat",
        "hello-world",
        42,
        &state,
        &hybrid_input(&review, 2),
        MergeStatus::StillOpen,
    )
    .await
    .expect("publish succeeds");
    assert_eq!(outcome, StickyOutcome::Published { comment_id: 901 });
    let counts = gh.counts();
    assert_eq!(counts.patch, 1, "sticky PATCH only");
    assert_eq!(counts.post, 0, "same verdict never notifies");
    let patches = bodies_of(&gh, "PATCH");
    assert!(
        patches[0].contains("[!IMPORTANT]"),
        "hybrid sticky lane renders the update banner: {}",
        patches[0]
    );
    assert!(patches[0].contains(&marker_for_generation(2)));
}

#[tokio::test]
async fn hybrid_verdict_flip_patches_and_notifies() {
    let gh = MockGitHub::start().await;
    mount_user(&gh).await;
    gh.mount_paged(LIST_PATH, vec![serde_json::json!([])]).await;
    gh.mount_status("GET", &single_path(901), 200, comment_json(901, "stale"))
        .await;
    gh.mount_status("PATCH", &single_path(901), 200, comment_json(901, ""))
        .await;
    gh.mount_status("POST", LIST_PATH, 201, comment_json(902, ""))
        .await;
    let (client, cfg) = mock_client(&gh);
    let review = review_with(Verdict::Fail);
    let state = state_with(Some(901), Some(Verdict::Pass));
    let outcome = publish(
        &client,
        &cfg,
        "octocat",
        "hello-world",
        42,
        &state,
        &hybrid_input(&review, 2),
        MergeStatus::StillOpen,
    )
    .await
    .expect("publish succeeds");
    assert_eq!(outcome, StickyOutcome::Published { comment_id: 901 });
    let counts = gh.counts();
    assert_eq!(counts.patch, 1, "sticky PATCHed in place");
    assert_eq!(counts.post, 1, "exactly one notify comment on flip");
    let posts = bodies_of(&gh, "POST");
    assert!(posts[0].contains(&notify_marker_for_generation(2)));
    assert!(posts[0].contains("FAIL"), "notify carries the new verdict");
}

#[tokio::test]
async fn hybrid_flip_back_to_pass_notifies() {
    let gh = MockGitHub::start().await;
    mount_user(&gh).await;
    gh.mount_paged(LIST_PATH, vec![serde_json::json!([])]).await;
    gh.mount_status("GET", &single_path(901), 200, comment_json(901, "stale"))
        .await;
    gh.mount_status("PATCH", &single_path(901), 200, comment_json(901, ""))
        .await;
    gh.mount_status("POST", LIST_PATH, 201, comment_json(902, ""))
        .await;
    let (client, cfg) = mock_client(&gh);
    let review = review_with(Verdict::Pass);
    let state = state_with(Some(901), Some(Verdict::Fail));
    publish(
        &client,
        &cfg,
        "octocat",
        "hello-world",
        42,
        &state,
        &hybrid_input(&review, 3),
        MergeStatus::StillOpen,
    )
    .await
    .expect("publish succeeds");
    let counts = gh.counts();
    assert_eq!(counts.patch, 1);
    assert_eq!(counts.post, 1, "Fail -> Pass is also a notify-worthy flip");
}

#[tokio::test]
async fn hybrid_identical_republish_neither_patches_nor_renotifies() {
    let gh = MockGitHub::start().await;
    mount_user(&gh).await;
    let (client, cfg) = mock_client(&gh);
    let review = review_with(Verdict::Fail);
    let state = state_with(Some(901), Some(Verdict::Pass));
    let input = hybrid_input(&review, 2);
    let sticky_body = render_sticky_comment(&input);
    let notify_body =
        sticky_body.replace(&marker_for_generation(2), &notify_marker_for_generation(2));
    gh.mount_paged(
        LIST_PATH,
        vec![serde_json::json!([comment_json(902, &notify_body)])],
    )
    .await;
    gh.mount_status(
        "GET",
        &single_path(901),
        200,
        comment_json(901, &sticky_body),
    )
    .await;
    gh.mount_status(
        "GET",
        &single_path(902),
        200,
        comment_json(902, &notify_body),
    )
    .await;
    // No POST/PATCH mounts: any mutation attempt 404s and fails.
    let outcome = publish(
        &client,
        &cfg,
        "octocat",
        "hello-world",
        42,
        &state,
        &input,
        MergeStatus::StillOpen,
    )
    .await
    .expect("publish succeeds");
    assert_eq!(outcome, StickyOutcome::Unchanged { comment_id: 901 });
    assert_eq!(gh.counts().mutations(), 0, "exactly-once in both lanes");
}

#[tokio::test]
async fn hybrid_crash_heal_creates_only_the_missing_notify() {
    let gh = MockGitHub::start().await;
    mount_user(&gh).await;
    let (client, cfg) = mock_client(&gh);
    let review = review_with(Verdict::Fail);
    let state = state_with(Some(901), Some(Verdict::Pass));
    let input = hybrid_input(&review, 2);
    let sticky_body = render_sticky_comment(&input);
    gh.mount_paged(LIST_PATH, vec![serde_json::json!([])]).await;
    gh.mount_status(
        "GET",
        &single_path(901),
        200,
        comment_json(901, &sticky_body),
    )
    .await;
    gh.mount_status("POST", LIST_PATH, 201, comment_json(902, ""))
        .await;
    let outcome = publish(
        &client,
        &cfg,
        "octocat",
        "hello-world",
        42,
        &state,
        &input,
        MergeStatus::StillOpen,
    )
    .await
    .expect("publish succeeds");
    assert_eq!(outcome, StickyOutcome::Unchanged { comment_id: 901 });
    let counts = gh.counts();
    assert_eq!(counts.patch, 0, "sticky already carried this generation");
    assert_eq!(counts.post, 1, "only the crashed notify create repeats");
}

#[tokio::test]
async fn hybrid_adopts_latest_gen_from_new_comment_history() {
    // Migration pin (zero-migration): a PR that ran under
    // new_comment flips to hybrid; the latest-gen comment becomes
    // the sticky, history is untouched, same verdict = no notify.
    let gh = MockGitHub::start().await;
    mount_user(&gh).await;
    gh.mount_paged(
        LIST_PATH,
        vec![serde_json::json!([
            comment_json(51, &format!("old\n{}\nbody", marker_for_generation(1))),
            comment_json(52, &format!("old\n{}\nbody", marker_for_generation(2))),
            comment_json(53, &format!("old\n{}\nbody", marker_for_generation(3))),
        ])],
    )
    .await;
    gh.mount_status("GET", &single_path(53), 200, comment_json(53, "stale"))
        .await;
    gh.mount_status("PATCH", &single_path(53), 200, comment_json(53, ""))
        .await;
    let (client, cfg) = mock_client(&gh);
    let review = review_with(Verdict::Pass);
    let state = state_with(None, Some(Verdict::Pass));
    let outcome = publish(
        &client,
        &cfg,
        "octocat",
        "hello-world",
        42,
        &state,
        &hybrid_input(&review, 4),
        MergeStatus::StillOpen,
    )
    .await
    .expect("publish succeeds");
    assert_eq!(outcome, StickyOutcome::Published { comment_id: 53 });
    let counts = gh.counts();
    assert_eq!(counts.patch, 1, "exactly the gen-3 comment PATCHed");
    assert_eq!(counts.post, 0, "no notify on same verdict, no duplicate");
    assert_eq!(counts.delete, 0, "history is never deleted");
    let patch_paths: Vec<String> = gh
        .received_requests()
        .iter()
        .filter(|req| req.method.as_str() == "PATCH")
        .map(|req| req.url.path().to_string())
        .collect();
    assert_eq!(patch_paths, vec![single_path(53)]);
}

#[tokio::test]
async fn hybrid_gone_sticky_recreates_and_still_notifies() {
    let gh = MockGitHub::start().await;
    gh.mount_paged(LIST_PATH, vec![serde_json::json!([])]).await;
    gh.mount_status("GET", &single_path(901), 404, comment_json(901, ""))
        .await;
    gh.mount_status("POST", LIST_PATH, 201, comment_json(910, ""))
        .await;
    let (client, cfg) = mock_client(&gh);
    let review = review_with(Verdict::Fail);
    let state = state_with(Some(901), Some(Verdict::Pass));
    let outcome = publish(
        &client,
        &cfg,
        "octocat",
        "hello-world",
        42,
        &state,
        &hybrid_input(&review, 2),
        MergeStatus::StillOpen,
    )
    .await
    .expect("publish succeeds");
    assert_eq!(
        outcome,
        StickyOutcome::CommentGoneRecreated {
            new_comment_id: 910
        }
    );
    let counts = gh.counts();
    assert_eq!(counts.post, 2, "recreated sticky + notify on flip");
    assert_eq!(counts.patch, 0);
}

#[tokio::test]
async fn update_mode_after_hybrid_never_notifies() {
    // Rollback pin: flipping the config back to `update` leaves
    // hybrid artifacts alone and publishes sticky-only.
    let gh = MockGitHub::start().await;
    mount_user(&gh).await;
    gh.mount_status("GET", &single_path(901), 200, comment_json(901, "stale"))
        .await;
    gh.mount_status("PATCH", &single_path(901), 200, comment_json(901, ""))
        .await;
    // No LIST mount: update mode with an authoritative id must
    // not scan comments at all.
    let (client, cfg) = mock_client(&gh);
    let review = review_with(Verdict::Fail);
    let state = state_with(Some(901), Some(Verdict::Pass));
    let input = RenderInput {
        review: &review,
        meta: None,
        reviewed_head_sha: "abc123",
        current_head_sha: None,
        review_generation: 2,
        publication_mode: PublicationMode::Update,
        repo_full_name: None,
        show_spend: false,
        min_display_confidence: None,
        is_fork: false,
        rerun_command: None,
    };
    let outcome = publish(
        &client,
        &cfg,
        "octocat",
        "hello-world",
        42,
        &state,
        &input,
        MergeStatus::StillOpen,
    )
    .await
    .expect("publish succeeds");
    assert_eq!(outcome, StickyOutcome::Published { comment_id: 901 });
    let counts = gh.counts();
    assert_eq!(counts.patch, 1);
    assert_eq!(counts.post, 0, "update mode has no notify lane");
    assert_eq!(counts.get, 1, "only the authoritative-id body fetch");
}

#[tokio::test]
async fn hybrid_notify_reads_last_published_not_completion_verdict() {
    // Gen-1 regression pin: production completion writes
    // `last_verdict = current verdict` BEFORE finalize reloads
    // state and publishes, so the notify gate must compare
    // against `last_published_verdict` (previous published
    // generation), never `last_verdict`.
    let gh = MockGitHub::start().await;
    mount_user(&gh).await;
    gh.mount_paged(LIST_PATH, vec![serde_json::json!([])]).await;
    gh.mount_status("GET", &single_path(901), 200, comment_json(901, "stale"))
        .await;
    gh.mount_status("PATCH", &single_path(901), 200, comment_json(901, ""))
        .await;
    gh.mount_status("POST", LIST_PATH, 201, comment_json(902, ""))
        .await;
    let (client, cfg) = mock_client(&gh);
    let review = review_with(Verdict::Fail);
    let mut state = state_with(Some(901), Some(Verdict::Pass));
    state.last_verdict = Some(Verdict::Fail); // completion-step write
    publish(
        &client,
        &cfg,
        "octocat",
        "hello-world",
        42,
        &state,
        &hybrid_input(&review, 2),
        MergeStatus::StillOpen,
    )
    .await
    .expect("publish succeeds");
    let counts = gh.counts();
    assert_eq!(counts.patch, 1, "sticky PATCHed");
    assert_eq!(
        counts.post, 1,
        "verdict flipped vs last published: notify fires despite \
         last_verdict already holding the current verdict"
    );
}

#[tokio::test]
async fn hybrid_notify_lane_patches_differing_existing_notify() {
    let gh = MockGitHub::start().await;
    mount_user(&gh).await;
    let (client, cfg) = mock_client(&gh);
    let review = review_with(Verdict::Fail);
    let state = state_with(Some(901), Some(Verdict::Pass));
    let input = hybrid_input(&review, 2);
    let sticky_body = render_sticky_comment(&input);
    let notify_body =
        sticky_body.replace(&marker_for_generation(2), &notify_marker_for_generation(2));
    gh.mount_paged(
        LIST_PATH,
        vec![serde_json::json!([comment_json(902, &notify_body)])],
    )
    .await;
    gh.mount_status(
        "GET",
        &single_path(901),
        200,
        comment_json(901, &sticky_body),
    )
    .await;
    gh.mount_status(
        "GET",
        &single_path(902),
        200,
        comment_json(902, "stale notify"),
    )
    .await;
    gh.mount_status("PATCH", &single_path(902), 200, comment_json(902, ""))
        .await;
    let outcome = publish(
        &client,
        &cfg,
        "octocat",
        "hello-world",
        42,
        &state,
        &input,
        MergeStatus::StillOpen,
    )
    .await
    .expect("publish succeeds");
    assert_eq!(outcome, StickyOutcome::Unchanged { comment_id: 901 });
    let counts = gh.counts();
    assert_eq!(counts.patch, 1, "differing notify body PATCHed in place");
    assert_eq!(counts.post, 0, "no duplicate notify created");
    let patches = bodies_of(&gh, "PATCH");
    assert!(patches[0].contains(&notify_marker_for_generation(2)));
}

#[tokio::test]
async fn hybrid_notify_lane_recreates_deleted_notify() {
    let gh = MockGitHub::start().await;
    mount_user(&gh).await;
    let (client, cfg) = mock_client(&gh);
    let review = review_with(Verdict::Fail);
    let state = state_with(Some(901), Some(Verdict::Pass));
    let input = hybrid_input(&review, 2);
    let sticky_body = render_sticky_comment(&input);
    let notify_body =
        sticky_body.replace(&marker_for_generation(2), &notify_marker_for_generation(2));
    gh.mount_paged(
        LIST_PATH,
        vec![serde_json::json!([comment_json(902, &notify_body)])],
    )
    .await;
    gh.mount_status(
        "GET",
        &single_path(901),
        200,
        comment_json(901, &sticky_body),
    )
    .await;
    gh.mount_status("GET", &single_path(902), 404, comment_json(902, ""))
        .await;
    gh.mount_status("POST", LIST_PATH, 201, comment_json(903, ""))
        .await;
    let outcome = publish(
        &client,
        &cfg,
        "octocat",
        "hello-world",
        42,
        &state,
        &input,
        MergeStatus::StillOpen,
    )
    .await
    .expect("publish succeeds");
    assert_eq!(outcome, StickyOutcome::Unchanged { comment_id: 901 });
    let counts = gh.counts();
    assert_eq!(counts.patch, 0, "sticky untouched, notify not PATCHed");
    assert_eq!(counts.post, 1, "deleted notify recreated fresh");
}

// -----------------------------------------------------------------------
// Marker search past the former page cap (wedge fix)
// -----------------------------------------------------------------------

#[tokio::test]
async fn latest_search_finds_marker_beyond_former_cap() {
    let gh = MockGitHub::start().await;
    let mut pages: Vec<serde_json::Value> = (0..24)
        .map(|p| serde_json::json!([comment_json(p, &format!("page {p} plain"))]))
        .collect();
    pages.push(serde_json::json!([comment_json(
        2400,
        &format!("late\n{}\nbody", marker_for_generation(3))
    )]));
    gh.mount_paged(LIST_PATH, pages).await;
    let (client, _cfg) = mock_client(&gh);
    let found =
        find_sticky_comment_by_marker(&client, "octocat", "hello-world", 42, MarkerTarget::Latest)
            .await
            .expect("search completes past the former cap");
    assert_eq!(found, Some(2400));
}

/// Mount `total` comment pages advertising `rel="last"` on page
/// 1 (GitHub shape). Page `marker_page` (1-based) carries the
/// `gen=target_gen` comment unless `target_gen == 0` (absent).
async fn mount_pages_with_last_link(
    gh: &MockGitHub,
    total: u32,
    marker_page: u32,
    target_gen: u64,
) {
    for page in 1..=total {
        let has_marker = target_gen > 0 && page == marker_page;
        let body = if has_marker {
            format!("target\n{}\nbody", marker_for_generation(target_gen))
        } else {
            format!("page {page} plain")
        };
        let rows = serde_json::json!([comment_json(page as u64 * 100, &body)]);
        let mut template = ResponseTemplate::new(200).set_body_json(rows);
        if page == 1 && total > 1 {
            let link = format!(
                "<{}/repos/octocat/hello-world/issues/42/comments?page={total}>; rel=\"last\", \
                 <{}/repos/octocat/hello-world/issues/42/comments?page=2>; rel=\"next\"",
                gh.uri(),
                gh.uri()
            );
            template = template.append_header("Link", link);
        }
        let mock = if page == 1 {
            Mock::given(method("GET"))
                .and(path(LIST_PATH))
                .and(query_param_is_missing("page"))
                .respond_with(template)
        } else {
            Mock::given(method("GET"))
                .and(path(LIST_PATH))
                .and(query_param("page", page.to_string().as_str()))
                .respond_with(template)
        };
        mock.mount(gh.server()).await;
    }
}

#[tokio::test]
async fn generation_search_jumps_to_last_page_beyond_cap() {
    let gh = MockGitHub::start().await;
    mount_pages_with_last_link(&gh, 25, 25, 7).await;
    let (client, _cfg) = mock_client(&gh);
    let found = find_sticky_comment_by_marker(
        &client,
        "octocat",
        "hello-world",
        42,
        MarkerTarget::Generation(7),
    )
    .await
    .expect("search succeeds");
    assert_eq!(found, Some(2500), "gen-7 comment lives on page 25");
    let received = gh.server().received_requests().await.expect("recorded");
    let gets = received
        .iter()
        .filter(|req| req.method.as_str() == "GET")
        .count();
    assert_eq!(gets, 2, "page 1 (learns rel=last) + last page only");
    assert!(
        received
            .iter()
            .any(|req| req.url.query_pairs().any(|(k, v)| k == "page" && v == "25")),
        "the last page was actually requested"
    );
}

#[tokio::test]
async fn generation_search_absent_beyond_cap_returns_none_not_error() {
    let gh = MockGitHub::start().await;
    mount_pages_with_last_link(&gh, 25, 25, 0).await;
    let (client, _cfg) = mock_client(&gh);
    let found = find_sticky_comment_by_marker(
        &client,
        "octocat",
        "hello-world",
        42,
        MarkerTarget::Generation(7),
    )
    .await
    .expect("absent target scans to the end without the old cap error");
    assert_eq!(found, None);
    let received = gh.server().received_requests().await.expect("recorded");
    let gets = received
        .iter()
        .filter(|req| req.method.as_str() == "GET")
        .count();
    assert_eq!(gets, 25, "absence proof scans every page exactly once");
}

#[tokio::test]
async fn notify_generation_search_skips_sticky_marker() {
    // The sticky carrying gen=2 must not satisfy the notify
    // lane's gen=2 search (distinct markers, exactly-once).
    let gh = MockGitHub::start().await;
    gh.mount_paged(
        LIST_PATH,
        vec![serde_json::json!([comment_json(
            901,
            &format!("sticky\n{}\nbody", marker_for_generation(2))
        )])],
    )
    .await;
    let (client, _cfg) = mock_client(&gh);
    let found = find_sticky_comment_by_marker(
        &client,
        "octocat",
        "hello-world",
        42,
        MarkerTarget::NotifyGeneration(2),
    )
    .await
    .expect("search succeeds");
    assert_eq!(found, None, "sticky gen marker is not a notify comment");
    let latest =
        find_sticky_comment_by_marker(&client, "octocat", "hello-world", 42, MarkerTarget::Latest)
            .await
            .expect("search succeeds");
    assert_eq!(latest, Some(901), "sticky lane still adopts the sticky");
}
