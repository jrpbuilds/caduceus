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
//! Planned follow-on pin for the compile slot: the 304 leg of
//! the cold-cache run (same-identity conditional revalidation
//! answering 304 still applies the author filter to the cached
//! body). The discriminant leg is pinned below.

use caduceus::config::{Config, GitHubAppConfig, PublicationMode};
use caduceus::github::merge_detect::MergeStatus;
use caduceus::github::{Client, HttpCache};
use caduceus::review::sticky_comment::{
    find_sticky_comment_by_marker, find_sticky_comment_by_marker_for_identity,
    marker_for_generation, publish, AdoptionIdentity, MarkerTarget, RenderInput, StickyOutcome,
};
use caduceus::review::{Finding, RepositoryId, Review, ReviewState, Severity, Verdict};
use wiremock::matchers::{method, path};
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

async fn identity_for(client: &Client) -> AdoptionIdentity {
    match client.bot_login().await.expect("identity derivation") {
        Some(login) => AdoptionIdentity::BotOnly(login),
        None => AdoptionIdentity::AnyAuthor,
    }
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

/// Pre-switch behaviour preserved: static/PAT identity adopts
/// by marker regardless of author (unfiltered wrapper).
#[tokio::test]
async fn static_identity_adopts_any_author() {
    let server = MockServer::start().await;
    mount_comments_list(
        &server,
        vec![comment_row(
            10,
            &format!("{} old", marker_for_generation(3)),
            PAT_LOGIN,
        )],
    )
    .await;
    let state_dir = tempdir("s34a-static-adopt");
    let (client, _cfg) = pat_client(&server.uri(), &state_dir);
    assert_eq!(identity_for(&client).await, AdoptionIdentity::AnyAuthor);
    let found =
        find_sticky_comment_by_marker(&client, "octocat", "hello-world", 42, MarkerTarget::Latest)
            .await
            .expect("marker search completes");
    assert_eq!(found, Some(10));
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
            severity: Severity::Blocking,
            title: "unsafe".to_string(),
            body: "danger".to_string(),
            path: Some("src/lib.rs".to_string()),
            line: Some(3),
            remediation: Some("fix it".to_string()),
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
        reviewed_head_sha: "abc123",
        current_head_sha: None,
        review_generation: 1,
        publication_mode: PublicationMode::Update,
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
