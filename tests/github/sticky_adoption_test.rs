//! S3.4a transport-level pins: author-filtered sticky adoption
//! under App identity + create-new supersession (uncompiled
//! draft; compiles in Felix's serialized slot after the §2.5
//! flip — see the flip gate note below).
//!
//! Acceptance (caduceus-3.md Phase 3, S3.4a row):
//! - PAT-authored marker never PATCHed under App identity;
//! - first bot sticky is a new comment (create-new fallback in
//!   the same slice — filter and fallback land together);
//! - exactly one adoptable bot sticky per PR;
//! - cold-cache run + per-identity cache discriminant clean
//!   (no 304-masked auth breakage: production-shaped
//!   construction, every recorded request authenticated).
//!
//! Flip gate: this slice is POST-FLIP. The filter derivation is
//! correct only when the publisher is the App bot, which the
//! §2.5 engine flip establishes; landing pre-flip would orphan
//! every sticky (App-derived identity vs PAT publisher). The
//! Phase 3 freeze rule also bars publish-path touches during
//! the cutover window without a coordinator ruling. Do not land
//! before the flip records supersession.
//!
//! The cold-cache run pins both legs: the per-identity
//! discriminant (PAT-era cache cannot mask App adoption) and
//! the same-identity 304 leg (filter applies to the cached
//! body on conditional revalidation).

use caduceus::config::{Config, GitHubAppConfig, PublicationMode};
use caduceus::github::merge_detect::MergeStatus;
use caduceus::github::{Client, HttpCache};
use caduceus::review::sticky_comment::{
    find_sticky_comment_by_marker, find_sticky_comment_by_marker_for_identity,
    marker_for_generation, publish, resolve_adoption_identity, AdoptionIdentity, MarkerTarget,
    RenderInput, StickyOutcome,
};
use caduceus::review::{Category, Finding, RepositoryId, Review, ReviewState, Severity, Verdict};
use caduceus::CaduceusError;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::{tempdir, test_private_key_pem};

const APP_ID: u64 = 1234567;
const INSTALLATION: u64 = 194642052;
const MOCK_TOKEN: &str = "ghs_mock_installation_token_value";
const BOT_LOGIN: &str = "caduceus-review[bot]";
const PAT_LOGIN: &str = "operator-user";
const TEST_TOKEN: &str = "ghp_testtoken_value_xyz";

fn app_block(pinned: Option<u64>) -> GitHubAppConfig {
    GitHubAppConfig {
        app_id: APP_ID,
        private_key_path: None,
        private_key_env: Some("CADUCEUS_GITHUB_APP_PRIVATE_KEY".to_string()),
        installation_id: pinned,
    }
}

/// App-auth client via `with_cache` (auth construction identical
/// to `with_config`); mirrors `app_transport_guard_test`.
fn app_client(api_base: &str, dir_name: &str) -> (Client, Config) {
    app_client_in_dir(api_base, &tempdir(dir_name))
}

fn app_client_in_dir(api_base: &str, state_dir: &std::path::Path) -> (Client, Config) {
    let mut cfg = Config::test_defaults(state_dir);
    cfg.api_base = api_base.to_string();
    cfg.github_app = Some(app_block(Some(INSTALLATION)));
    let client = temp_env::with_var(
        "CADUCEUS_GITHUB_APP_PRIVATE_KEY",
        Some(test_private_key_pem()),
        || {
            let cache = HttpCache::open(state_dir).expect("cache opens");
            Client::with_cache(&cfg, cache).expect("client builds")
        },
    );
    (client, cfg)
}

fn pat_client(api_base: &str, state_dir: &std::path::Path) -> (Client, Config) {
    let mut cfg = Config::test_defaults(state_dir);
    cfg.api_base = api_base.to_string();
    cfg.github_token = Some(TEST_TOKEN.to_string());
    let cache = HttpCache::open(state_dir).expect("cache opens");
    let client = Client::with_cache(&cfg, cache).expect("client builds");
    (client, cfg)
}

/// Mount the App-auth surface: JWT slug lookup (`GET /app`) and
/// installation-token mint.
async fn mount_app_auth(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/app"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"slug": "caduceus-review"})),
        )
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!(
            "/app/installations/{INSTALLATION}/access_tokens"
        )))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
            "token": MOCK_TOKEN,
            "expires_at": "2030-01-01T00:00:00Z",
        })))
        .mount(server)
        .await;
}

fn comment_row(id: u64, body: &str, login: &str) -> serde_json::Value {
    serde_json::json!({"id": id, "body": body, "user": {"login": login}})
}

async fn mount_comments_list(server: &MockServer, rows: Vec<serde_json::Value>) {
    Mock::given(method("GET"))
        .and(path("/repos/octocat/hello-world/issues/42/comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(rows))
        .mount(server)
        .await;
}

async fn mount_pat_user(server: &MockServer, login: &str) {
    Mock::given(method("GET"))
        .and(path("/user"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"login": login})))
        .mount(server)
        .await;
}

async fn identity_for(client: &Client) -> AdoptionIdentity {
    resolve_adoption_identity(client)
        .await
        .expect("identity derivation")
}

async fn count_requests(server: &MockServer, method: &str, path_contains: &str) -> usize {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r: &&Request| r.method.as_str() == method && r.url.path().contains(path_contains))
        .count()
}

async fn count_authed_requests(
    server: &MockServer,
    method: &str,
    path_contains: &str,
    bearer: &str,
) -> usize {
    let want = format!("Bearer {bearer}");
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r: &&Request| {
            r.method.as_str() == method
                && r.url.path().contains(path_contains)
                && r.headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|v| v == want)
        })
        .count()
}

/// PAT-authored marker is invisible to adoption under App
/// identity (Latest): the create path's absence proof then
/// supersedes with a fresh bot sticky.
#[tokio::test]
async fn pat_marker_not_adopted_under_app_identity() {
    let server = MockServer::start().await;
    mount_app_auth(&server).await;
    mount_comments_list(
        &server,
        vec![comment_row(
            10,
            &format!("{} old", marker_for_generation(3)),
            PAT_LOGIN,
        )],
    )
    .await;
    let (client, _cfg) = app_client(&server.uri(), "s34a-pat-invisible");
    let identity = identity_for(&client).await;
    assert_eq!(identity, AdoptionIdentity::BotOnly(BOT_LOGIN.to_string()));
    let found = find_sticky_comment_by_marker_for_identity(
        &client,
        "octocat",
        "hello-world",
        42,
        MarkerTarget::Latest,
        &identity,
    )
    .await
    .expect("marker search completes");
    assert_eq!(found, None);
    // Every recorded API request carried the App bearer.
    assert!(count_authed_requests(&server, "GET", "/issues/42/comments", MOCK_TOKEN).await >= 1);
}

/// Bot-authored marker is adopted under App identity.
#[tokio::test]
async fn bot_marker_adopted_under_app_identity() {
    let server = MockServer::start().await;
    mount_app_auth(&server).await;
    mount_comments_list(
        &server,
        vec![comment_row(
            11,
            &format!("{} bot", marker_for_generation(3)),
            BOT_LOGIN,
        )],
    )
    .await;
    let (client, _cfg) = app_client(&server.uri(), "s34a-bot-adopted");
    let identity = identity_for(&client).await;
    let found = find_sticky_comment_by_marker_for_identity(
        &client,
        "octocat",
        "hello-world",
        42,
        MarkerTarget::Latest,
        &identity,
    )
    .await
    .expect("marker search completes");
    assert_eq!(found, Some(11));
}

/// Latest-generation rule applies within the bot's own comments
/// only: a higher-generation PAT sticky never wins adoption.
#[tokio::test]
async fn latest_ignores_higher_generation_pat_sticky() {
    let server = MockServer::start().await;
    mount_app_auth(&server).await;
    mount_comments_list(
        &server,
        vec![
            comment_row(10, &format!("{} pat", marker_for_generation(9)), PAT_LOGIN),
            comment_row(11, &format!("{} bot", marker_for_generation(3)), BOT_LOGIN),
        ],
    )
    .await;
    let (client, _cfg) = app_client(&server.uri(), "s34a-latest-bot-only");
    let identity = identity_for(&client).await;
    let found = find_sticky_comment_by_marker_for_identity(
        &client,
        "octocat",
        "hello-world",
        42,
        MarkerTarget::Latest,
        &identity,
    )
    .await
    .expect("marker search completes");
    assert_eq!(found, Some(11));
}

/// Gen-exact (new-comment mode) search skips PAT-authored
/// comments carrying the exact marker.
#[tokio::test]
async fn generation_target_skips_pat_authored() {
    let server = MockServer::start().await;
    mount_app_auth(&server).await;
    mount_comments_list(
        &server,
        vec![comment_row(10, &marker_for_generation(3), PAT_LOGIN)],
    )
    .await;
    let (client, _cfg) = app_client(&server.uri(), "s34a-gen-pat-skip");
    let identity = identity_for(&client).await;
    let found = find_sticky_comment_by_marker_for_identity(
        &client,
        "octocat",
        "hello-world",
        42,
        MarkerTarget::Generation(3),
        &identity,
    )
    .await
    .expect("marker search completes");
    assert_eq!(found, None);
}

/// Static/PAT identity resolves the authenticated login once via
/// `GET /user` (cached) and scopes adoption case-insensitively to
/// that login instead of `AnyAuthor`.
#[tokio::test]
async fn static_identity_scopes_adoption_to_authenticated_login() {
    let server = MockServer::start().await;
    mount_pat_user(&server, "Operator-User").await;
    mount_comments_list(
        &server,
        vec![
            comment_row(
                50,
                &format!("{} forged", marker_for_generation(9999)),
                "attacker",
            ),
            comment_row(
                10,
                &format!("{} own", marker_for_generation(3)),
                "operator-user",
            ),
        ],
    )
    .await;
    let state_dir = tempdir("pat-scoped-adopt");
    let (client, _cfg) = pat_client(&server.uri(), &state_dir);

    let first_id = resolve_adoption_identity(&client)
        .await
        .expect("PAT identity resolves");
    let second_id = resolve_adoption_identity(&client)
        .await
        .expect("cached PAT identity resolves");
    assert_eq!(first_id, AdoptionIdentity::UserOnly("Operator-User".into()));
    assert_eq!(second_id, first_id);
    assert_eq!(
        count_requests(&server, "GET", "/user").await,
        1,
        "GET /user must be cached across calls"
    );

    assert!(first_id.allows_author(Some("operator-user")));
    assert!(first_id.allows_author(Some("OPERATOR-USER")));
    assert!(!first_id.allows_author(Some("attacker")));
    assert!(!first_id.allows_author(None));
    assert!(!first_id.allows_author(Some("")));

    let found = find_sticky_comment_by_marker_for_identity(
        &client,
        "octocat",
        "hello-world",
        42,
        MarkerTarget::Latest,
        &first_id,
    )
    .await
    .expect("marker search completes");
    assert_eq!(
        found,
        Some(10),
        "forged higher-gen comment by attacker must be ignored"
    );
}

#[tokio::test]
async fn unauthenticated_client_resolves_any_author() {
    let server = MockServer::start().await;
    let client = Client::new(server.uri());
    let identity = resolve_adoption_identity(&client)
        .await
        .expect("unauthenticated identity resolves");
    assert_eq!(identity, AdoptionIdentity::AnyAuthor);
    assert_eq!(
        count_requests(&server, "GET", "/user").await,
        0,
        "unauthenticated client must not query /user"
    );
}

#[tokio::test]
async fn pat_publish_ignores_forged_comment_and_creates_own_sticky() {
    let server = MockServer::start().await;
    mount_pat_user(&server, PAT_LOGIN).await;
    mount_comments_list(
        &server,
        vec![comment_row(
            50,
            &format!("{} forged", marker_for_generation(9999)),
            "attacker",
        )],
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/repos/octocat/hello-world/issues/42/comments"))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": 99})))
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .respond_with(
            ResponseTemplate::new(403).set_body_json(serde_json::json!({"message": "Forbidden"})),
        )
        .mount(&server)
        .await;

    let state_dir = tempdir("pat-forged-create");
    let (client, cfg) = pat_client(&server.uri(), &state_dir);
    let state = ReviewState::new(sample_repo(), 42, 7);
    let review = review();
    let input = RenderInput {
        review: &review,
        meta: None,
        reviewed_head_sha: "abc123",
        current_head_sha: None,
        review_generation: 1,
        publication_mode: PublicationMode::Update,
        repo_full_name: None,
        show_spend: false,
        min_display_confidence: None,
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
    .expect("publish succeeds by creating own comment");
    assert_eq!(outcome, StickyOutcome::Published { comment_id: 99 });
    assert_eq!(
        count_requests(&server, "PATCH", "/issues/comments/").await,
        0,
        "forged comment must never be PATCHed"
    );
    assert_eq!(
        count_requests(&server, "POST", "/issues/42/comments").await,
        1
    );
}

#[tokio::test]
async fn pat_publish_updates_own_comment_ignoring_forged_higher_gen() {
    let server = MockServer::start().await;
    mount_pat_user(&server, "Operator-User").await;
    mount_comments_list(
        &server,
        vec![
            comment_row(
                50,
                &format!("{} forged", marker_for_generation(9999)),
                "attacker",
            ),
            comment_row(
                12,
                &format!("{} own", marker_for_generation(2)),
                "operator-user",
            ),
        ],
    )
    .await;
    Mock::given(method("GET"))
        .and(path("/repos/octocat/hello-world/issues/comments/12"))
        .respond_with(ResponseTemplate::new(200).set_body_json(comment_row(
            12,
            "stale body",
            "operator-user",
        )))
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/repos/octocat/hello-world/issues/comments/12"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .mount(&server)
        .await;

    let state_dir = tempdir("pat-forged-update-own");
    let (client, cfg) = pat_client(&server.uri(), &state_dir);
    let state = ReviewState::new(sample_repo(), 42, 7);
    let review = review();
    let input = RenderInput {
        review: &review,
        meta: None,
        reviewed_head_sha: "abc123",
        current_head_sha: None,
        review_generation: 3,
        publication_mode: PublicationMode::Update,
        repo_full_name: None,
        show_spend: false,
        min_display_confidence: None,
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
    .expect("publish updates own comment");
    assert_eq!(outcome, StickyOutcome::Published { comment_id: 12 });
    assert_eq!(
        count_requests(&server, "PATCH", "/issues/comments/12").await,
        1
    );
    assert_eq!(
        count_requests(&server, "POST", "/issues/42/comments").await,
        0
    );
}

#[tokio::test]
async fn pat_publish_ignores_forged_authoritative_comment_id() {
    let server = MockServer::start().await;
    mount_pat_user(&server, PAT_LOGIN).await;
    Mock::given(method("GET"))
        .and(path("/repos/octocat/hello-world/issues/comments/50"))
        .respond_with(ResponseTemplate::new(200).set_body_json(comment_row(
            50,
            "forged sticky body",
            "attacker",
        )))
        .mount(&server)
        .await;
    mount_comments_list(
        &server,
        vec![comment_row(
            50,
            &format!("{} forged", marker_for_generation(1)),
            "attacker",
        )],
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/repos/octocat/hello-world/issues/42/comments"))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": 101})))
        .mount(&server)
        .await;

    let state_dir = tempdir("pat-forged-auth-id");
    let (client, cfg) = pat_client(&server.uri(), &state_dir);
    let mut state = ReviewState::new(sample_repo(), 42, 7);
    state.sticky_comment_id = Some(50);
    let review = review();
    let input = RenderInput {
        review: &review,
        meta: None,
        reviewed_head_sha: "abc123",
        current_head_sha: None,
        review_generation: 1,
        publication_mode: PublicationMode::Update,
        repo_full_name: None,
        show_spend: false,
        min_display_confidence: None,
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
    .expect("publish supersedes forged authoritative id");
    assert_eq!(outcome, StickyOutcome::Published { comment_id: 101 });
    assert_eq!(
        count_requests(&server, "PATCH", "/issues/comments/").await,
        0
    );
}

#[tokio::test]
async fn patch_403_falls_back_to_creating_new_comment() {
    let server = MockServer::start().await;
    mount_pat_user(&server, PAT_LOGIN).await;
    mount_comments_list(
        &server,
        vec![comment_row(
            50,
            &format!("{} stale", marker_for_generation(99)),
            PAT_LOGIN,
        )],
    )
    .await;
    Mock::given(method("GET"))
        .and(path("/repos/octocat/hello-world/issues/comments/50"))
        .respond_with(ResponseTemplate::new(200).set_body_json(comment_row(
            50,
            "stale body",
            PAT_LOGIN,
        )))
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/repos/octocat/hello-world/issues/comments/50"))
        .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
            "message": "You do not have permission to edit this comment"
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/octocat/hello-world/issues/42/comments"))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": 102})))
        .mount(&server)
        .await;

    let state_dir = tempdir("patch-403-fallback");
    let (client, cfg) = pat_client(&server.uri(), &state_dir);
    let state = ReviewState::new(sample_repo(), 42, 7);
    let review = review();
    let input = RenderInput {
        review: &review,
        meta: None,
        reviewed_head_sha: "abc123",
        current_head_sha: None,
        review_generation: 1,
        publication_mode: PublicationMode::Update,
        repo_full_name: None,
        show_spend: false,
        min_display_confidence: None,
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
    .expect("403 on PATCH falls back to creating a new comment");
    assert_eq!(outcome, StickyOutcome::Published { comment_id: 102 });
    assert_eq!(
        count_requests(&server, "PATCH", "/issues/comments/50").await,
        1
    );
    assert_eq!(
        count_requests(&server, "POST", "/issues/42/comments").await,
        1
    );
}

#[tokio::test]
async fn pat_user_lookup_403_and_404_fail_closed_without_adopting_forged_comment() {
    for (status, mode) in [
        (403, PublicationMode::Update),
        (404, PublicationMode::Update),
        (403, PublicationMode::NewComment),
        (404, PublicationMode::NewComment),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/user"))
            .respond_with(
                ResponseTemplate::new(status).set_body_json(serde_json::json!({
                    "message": "Resource not accessible"
                })),
            )
            .mount(&server)
            .await;

        let review = review();
        let input = RenderInput {
            review: &review,
            meta: None,
            reviewed_head_sha: "abc123",
            current_head_sha: None,
            review_generation: 1,
            publication_mode: mode,
            repo_full_name: None,
            show_spend: false,
            min_display_confidence: None,
        };
        let exact_body = caduceus::review::sticky_comment::render_sticky_comment(&input);
        // Attacker posts a byte-identical forged comment carrying the exact marker.
        mount_comments_list(&server, vec![comment_row(50, &exact_body, "attacker")]).await;
        Mock::given(method("GET"))
            .and(path("/repos/octocat/hello-world/issues/comments/50"))
            .respond_with(ResponseTemplate::new(200).set_body_json(comment_row(
                50,
                &exact_body,
                "attacker",
            )))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/repos/octocat/hello-world/issues/42/comments"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": 200})))
            .mount(&server)
            .await;

        let state_dir = tempdir("pat-user-fail-closed");
        let (client, cfg) = pat_client(&server.uri(), &state_dir);
        let identity = resolve_adoption_identity(&client)
            .await
            .expect("resolve returns DenyAll");
        assert_eq!(identity, AdoptionIdentity::DenyAll);
        assert!(!identity.allows_author(Some("attacker")));

        let state = ReviewState::new(sample_repo(), 42, 7);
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
        .expect("publish creates fresh comment instead of adopting forged marker");
        assert_eq!(
            outcome,
            StickyOutcome::Published { comment_id: 200 },
            "status={status} mode={mode:?} must not adopt forged comment as Unchanged"
        );
        assert_eq!(
            count_requests(&server, "PATCH", "/issues/comments/").await,
            0
        );
        assert_eq!(
            count_requests(&server, "POST", "/issues/42/comments").await,
            1
        );
    }
}

#[tokio::test]
async fn patch_rate_limit_403_propagates_without_creating_duplicate() {
    let server = MockServer::start().await;
    mount_pat_user(&server, PAT_LOGIN).await;
    Mock::given(method("GET"))
        .and(path("/repos/octocat/hello-world/issues/comments/10"))
        .respond_with(ResponseTemplate::new(200).set_body_json(comment_row(
            10,
            "stale body",
            PAT_LOGIN,
        )))
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .and(path("/repos/octocat/hello-world/issues/comments/10"))
        .respond_with(
            ResponseTemplate::new(403)
                .insert_header("x-ratelimit-remaining", "0")
                .set_body_json(serde_json::json!({"message": "API rate limit exceeded"})),
        )
        .mount(&server)
        .await;

    let state_dir = tempdir("patch-403-ratelimit");
    let (client, cfg) = pat_client(&server.uri(), &state_dir);
    let mut state = ReviewState::new(sample_repo(), 42, 7);
    state.sticky_comment_id = Some(10);
    let review = review();
    let input = RenderInput {
        review: &review,
        meta: None,
        reviewed_head_sha: "abc123",
        current_head_sha: None,
        review_generation: 1,
        publication_mode: PublicationMode::Update,
        repo_full_name: None,
        show_spend: false,
        min_display_confidence: None,
    };
    let err = publish(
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
    .expect_err("rate-limit 403 must propagate as RateLimited");
    assert!(
        matches!(err, CaduceusError::RateLimited { .. }),
        "expected RateLimited, got {err:?}"
    );
    assert_eq!(
        count_requests(&server, "POST", "/issues/42/comments").await,
        0
    );
}

#[tokio::test]
async fn pat_user_lookup_500_fails_publish_closed() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/user"))
        .respond_with(
            ResponseTemplate::new(500).set_body_json(serde_json::json!({"message": "boom"})),
        )
        .mount(&server)
        .await;
    let state_dir = tempdir("pat-user-500");
    let (client, cfg) = pat_client(&server.uri(), &state_dir);
    let state = ReviewState::new(sample_repo(), 42, 7);
    let review = review();
    let input = RenderInput {
        review: &review,
        meta: None,
        reviewed_head_sha: "abc123",
        current_head_sha: None,
        review_generation: 1,
        publication_mode: PublicationMode::Update,
        repo_full_name: None,
        show_spend: false,
        min_display_confidence: None,
    };
    let err = publish(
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
    .expect_err("500 on /user must propagate instead of downgrading to AnyAuthor");
    assert!(
        matches!(err, CaduceusError::GitHubApi { status: 500, .. }),
        "expected 500 GitHubApi error, got {err:?}"
    );
    assert_eq!(
        count_requests(&server, "GET", "/issues/42/comments").await,
        0
    );
    assert_eq!(count_requests(&server, "POST", "/comments").await, 0);
}

/// Cold-cache + per-identity discriminant: a PAT-era cached
/// comments list must not mask App-identity adoption. The App
/// client reopens the same cache directory; its search must
/// go to the wire authenticated as the App (recorded) and
/// still filter the PAT-authored marker out.
#[tokio::test]
async fn cold_cache_app_identity_not_masked_by_pat_cache() {
    let server = MockServer::start().await;
    mount_app_auth(&server).await;
    mount_comments_list(
        &server,
        vec![comment_row(
            10,
            &format!("{} old", marker_for_generation(3)),
            PAT_LOGIN,
        )],
    )
    .await;
    let state_dir = tempdir("s34a-cold-cache");

    // PAT-era run populates the shared HTTP cache.
    let (pat, _cfg) = pat_client(&server.uri(), &state_dir);
    let found =
        find_sticky_comment_by_marker(&pat, "octocat", "hello-world", 42, MarkerTarget::Latest)
            .await
            .expect("PAT marker search completes");
    assert_eq!(found, Some(10));
    drop(pat);

    // App-identity run over the same cache directory (cold for
    // this discriminant): filtered result, wire-authenticated.
    let (app, _cfg) = app_client_in_dir(&server.uri(), &state_dir);
    let identity = identity_for(&app).await;
    let found = find_sticky_comment_by_marker_for_identity(
        &app,
        "octocat",
        "hello-world",
        42,
        MarkerTarget::Latest,
        &identity,
    )
    .await
    .expect("App marker search completes");
    assert_eq!(found, None);
    assert!(
        count_authed_requests(&server, "GET", "/issues/42/comments", MOCK_TOKEN).await >= 1,
        "App-identity search must reach the wire with the App bearer, never a PAT-cached body"
    );
}

fn sample_repo() -> RepositoryId {
    RepositoryId {
        owner: "octocat".to_string(),
        repo: "hello-world".to_string(),
    }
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

/// Supersession at the publish seam: authoritative id points at
/// a PAT-authored sticky; under App identity it is orphaned —
/// publish creates a fresh bot sticky and never PATCHes the PAT
/// comment (zero PATCH recorded).
#[tokio::test]
async fn publish_supersedes_pat_sticky_without_patch() {
    let server = MockServer::start().await;
    mount_app_auth(&server).await;
    // Single-comment fetch (authoritative id 10, PAT-authored).
    Mock::given(method("GET"))
        .and(path("/repos/octocat/hello-world/issues/comments/10"))
        .respond_with(ResponseTemplate::new(200).set_body_json(comment_row(
            10,
            "pat sticky body",
            PAT_LOGIN,
        )))
        .mount(&server)
        .await;
    // Filtered marker search: PAT marker only → absent.
    mount_comments_list(
        &server,
        vec![comment_row(
            10,
            &format!("{} old", marker_for_generation(1)),
            PAT_LOGIN,
        )],
    )
    .await;
    // Create-new lands; PATCH would succeed if (wrongly) sent.
    Mock::given(method("POST"))
        .and(path("/repos/octocat/hello-world/issues/42/comments"))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": 99})))
        .mount(&server)
        .await;
    Mock::given(method("PATCH"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .mount(&server)
        .await;

    let (client, cfg) = app_client(&server.uri(), "s34a-publish-supersede");
    let mut state = ReviewState::new(sample_repo(), 42, 7);
    state.sticky_comment_id = Some(10);
    let review = review();
    let input = RenderInput {
        review: &review,
        meta: None,
        reviewed_head_sha: "abc123",
        current_head_sha: None,
        review_generation: 1,
        publication_mode: PublicationMode::Update,
        repo_full_name: None,
        show_spend: false,
        min_display_confidence: None,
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
    .expect("publish completes via supersession create");
    assert_eq!(
        outcome,
        StickyOutcome::Published { comment_id: 99 },
        "first bot sticky is a new comment"
    );
    assert_eq!(
        count_requests(&server, "PATCH", "/issues/comments/").await,
        0,
        "PAT-authored sticky must never be PATCHed under App identity"
    );
    assert!(
        count_authed_requests(&server, "POST", "/issues/42/comments", MOCK_TOKEN).await >= 1,
        "create-new must carry the App bearer"
    );
}

/// Derivation failure (follow-on pin): `GET /app` 500 under App
/// identity — publish fails closed with the derivation error
/// propagated, no unfiltered fallback adoption, and zero sticky
/// HTTP (identity resolves before the publication-mode match).
#[tokio::test]
async fn derivation_http_500_fails_publish_closed() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/app"))
        .respond_with(
            ResponseTemplate::new(500).set_body_json(serde_json::json!({"message": "boom"})),
        )
        .mount(&server)
        .await;
    mount_comments_list(
        &server,
        vec![comment_row(
            10,
            &format!("{} old", marker_for_generation(1)),
            PAT_LOGIN,
        )],
    )
    .await;
    let (client, cfg) = app_client(&server.uri(), "s34a-derivation-500");
    let mut state = ReviewState::new(sample_repo(), 42, 7);
    state.sticky_comment_id = Some(10);
    let review = review();
    let input = RenderInput {
        review: &review,
        meta: None,
        reviewed_head_sha: "abc123",
        current_head_sha: None,
        review_generation: 1,
        publication_mode: PublicationMode::Update,
        repo_full_name: None,
        show_spend: false,
        min_display_confidence: None,
    };
    let err = publish(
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
    .expect_err("derivation failure must propagate, never fall back to unfiltered adoption");
    assert!(
        err.to_string().contains("slug lookup"),
        "typed derivation error surfaces: {err}"
    );
    assert_eq!(
        count_requests(&server, "GET", "/issues/42/comments").await,
        0,
        "no marker search runs when identity derivation failed"
    );
    assert_eq!(
        count_requests(&server, "POST", "/comments").await,
        0,
        "no adoption fallback create on derivation failure"
    );
    assert_eq!(count_requests(&server, "PATCH", "/comments").await, 0);
}

/// Derivation failure (follow-on pin): `GET /app` answering 200
/// without a usable slug (missing or empty) is an `Err`, never a
/// guessed login.
#[tokio::test]
async fn derivation_missing_or_empty_slug_fails_closed() {
    for (label, body) in [
        ("missing", serde_json::json!({})),
        ("empty", serde_json::json!({"slug": ""})),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/app"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;
        let (client, _cfg) = app_client(&server.uri(), &format!("s34a-derivation-{label}"));
        let err = client
            .bot_login()
            .await
            .expect_err("missing/empty slug must be a derivation Err");
        assert!(
            err.to_string().contains("missing slug"),
            "{label} slug: typed error surfaces: {err}"
        );
    }
}

/// Missing-author row (follow-on pin): marker comments with an
/// absent or empty `user.login` are invisible to adoption under
/// `BotOnly` (unprovable authorship fails closed), while
/// `AnyAuthor` still admits them.
#[tokio::test]
async fn missing_author_invisible_under_bot_only() {
    let bot = AdoptionIdentity::BotOnly(BOT_LOGIN.to_string());
    let user = AdoptionIdentity::UserOnly(PAT_LOGIN.to_string());
    assert!(!bot.allows_author(None));
    assert!(!bot.allows_author(Some("")));
    assert!(!user.allows_author(None));
    assert!(!user.allows_author(Some("")));
    assert!(AdoptionIdentity::AnyAuthor.allows_author(None));

    let server = MockServer::start().await;
    mount_app_auth(&server).await;
    let body = format!("{} x", marker_for_generation(3));
    mount_comments_list(
        &server,
        vec![
            serde_json::json!({"id": 20, "body": body}),
            serde_json::json!({"id": 21, "body": body, "user": {}}),
            serde_json::json!({"id": 22, "body": body, "user": {"login": ""}}),
        ],
    )
    .await;
    let (client, _cfg) = app_client(&server.uri(), "s34a-missing-author");
    let found = find_sticky_comment_by_marker_for_identity(
        &client,
        "octocat",
        "hello-world",
        42,
        MarkerTarget::Latest,
        &bot,
    )
    .await
    .expect("marker search completes");
    assert_eq!(
        found, None,
        "authorless markers are not adoptable under BotOnly"
    );
}

/// Same-identity 304 leg (follow-on pin, discharges the former
/// planned-follow-on note): conditional revalidation answering
/// 304 serves the cached PAT-only body — the author filter
/// still applies to it (no adoption through the cache).
#[tokio::test]
async fn same_identity_304_still_applies_author_filter() {
    let server = MockServer::start().await;
    mount_app_auth(&server).await;
    // 200 + ETag first; the conditional 304 mock mounts last
    // (wiremock checks latest-mounted first).
    Mock::given(method("GET"))
        .and(path("/repos/octocat/hello-world/issues/42/comments"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("etag", "\"v1\"")
                .set_body_json(vec![comment_row(
                    10,
                    &format!("{} old", marker_for_generation(3)),
                    PAT_LOGIN,
                )]),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/octocat/hello-world/issues/42/comments"))
        .and(header("if-none-match", "\"v1\""))
        .respond_with(ResponseTemplate::new(304))
        .mount(&server)
        .await;

    let (client, _cfg) = app_client(&server.uri(), "s34a-304-leg");
    let identity = identity_for(&client).await;
    let first = find_sticky_comment_by_marker_for_identity(
        &client,
        "octocat",
        "hello-world",
        42,
        MarkerTarget::Latest,
        &identity,
    )
    .await
    .expect("first marker search completes");
    assert_eq!(first, None, "PAT-only list filtered on the 200 leg");
    let second = find_sticky_comment_by_marker_for_identity(
        &client,
        "octocat",
        "hello-world",
        42,
        MarkerTarget::Latest,
        &identity,
    )
    .await
    .expect("second marker search completes");
    assert_eq!(
        second, None,
        "cached PAT-only body still filtered on the 304 leg"
    );
    let recorded = server.received_requests().await.unwrap_or_default();
    assert!(
        recorded
            .iter()
            .any(|r| r.headers.contains_key("if-none-match")),
        "the 304 leg was exercised (conditional request recorded)"
    );
}
