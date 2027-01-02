//! PR merge-status poll tests.
//!
//! Coverage:
//!
//! - Fresh 200 polls classify open / merged / closed PRs.
//! - The ETag-cached second poll (server replies 304, the client
//!   replays the cached body) must classify identically to the fresh
//!   poll. A 304 means "unchanged", never a poll failure — the
//!   bug was the finalizer treating it as one and retrying forever.
//! - The 304 replay must not lose state: a cached merged or closed
//!   body still maps to `Merged` / `ClosedWithoutMerge`.

use caduceus::config::Config;
use caduceus::github::{
    poll_pr_head_fork_status, poll_pr_lifecycle, poll_pr_merge_status,
    poll_pr_merge_status_with_accept, Client, HttpCache, MergeStatus, PrHeadForkStatus,
    PrLifecyclePoll, MERGE_WATCH_ACCEPT,
};
use wiremock::matchers::{header, method, path};
use wiremock::{Match, Mock, Request, ResponseTemplate};

use crate::fixtures;
use fixtures::{tempdir, MockGitHub};

const TEST_TOKEN: &str = "ghp_testtoken_value_xyz";
const OWNER: &str = "octocat";
const REPO: &str = "hello-world";
const PR_NUMBER: u64 = 42;
const PR_PATH: &str = "/repos/octocat/hello-world/pulls/42";
const ETAG: &str = "\"abc\"";

/// Matches requests that do NOT carry the named header. The first
/// (unconditional) GET has no `If-None-Match`; the second does. This
/// disambiguates the two mocks on the same path — same pattern as
/// `tests/github/github_client_test.rs`.
struct NoHeader(&'static str);

impl Match for NoHeader {
    fn matches(&self, req: &Request) -> bool {
        !req.headers.contains_key(self.0)
    }
}

fn mock_client(gh: &MockGitHub) -> Client {
    let state_dir = tempdir("merge-detect");
    let mut cfg = Config::test_defaults(&state_dir);
    cfg.api_base = gh.uri();
    cfg.github_token = Some(TEST_TOKEN.to_string());
    let cache = HttpCache::open(&state_dir).expect("cache opens");
    Client::with_cache(&cfg, cache).expect("client builds")
}

/// Mount the two-arm conditional-GET sequence on the PR endpoint:
/// 200 + ETag for the unconditional GET, 304 for the re-GET.
async fn mount_pulls_two_arm(gh: &MockGitHub, pr_body: &'static str) {
    Mock::given(method("GET"))
        .and(path(PR_PATH))
        .and(NoHeader("if-none-match"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("etag", ETAG)
                .set_body_string(pr_body),
        )
        .expect(1)
        .mount(gh.server())
        .await;
    Mock::given(method("GET"))
        .and(path(PR_PATH))
        .and(header("if-none-match", ETAG))
        .respond_with(ResponseTemplate::new(304))
        .expect(1)
        .mount(gh.server())
        .await;
}

#[tokio::test]
async fn fresh_200_then_conditional_304_polls_still_open_pr() {
    let gh = MockGitHub::start().await;
    mount_pulls_two_arm(&gh, r#"{"merged": false, "state": "open"}"#).await;

    let client = mock_client(&gh);
    let first = poll_pr_merge_status(&client, OWNER, REPO, PR_NUMBER)
        .await
        .expect("fresh poll classifies");
    assert_eq!(first, MergeStatus::StillOpen);

    // The arbiter regression: the conditional re-GET 304s
    // and the client replays the cached body. This poll must NOT
    // fail (on current main it returns Err(GitHubApi { status: 304 })).
    let second = poll_pr_merge_status(&client, OWNER, REPO, PR_NUMBER)
        .await
        .expect("304 poll must not fail (issue #385)");
    assert_eq!(second, MergeStatus::StillOpen);
}

#[tokio::test]
async fn conditional_304_replay_preserves_merged_state() {
    let gh = MockGitHub::start().await;
    mount_pulls_two_arm(
        &gh,
        r#"{"merged": true, "state": "closed", "merge_commit_sha": "abc123"}"#,
    )
    .await;

    let client = mock_client(&gh);
    // Pre-warm the cache with the merged representation.
    let first = poll_pr_merge_status(&client, OWNER, REPO, PR_NUMBER)
        .await
        .expect("fresh poll classifies");
    assert_eq!(
        first,
        MergeStatus::Merged {
            merge_commit_sha: "abc123".to_string()
        }
    );

    // The 304 replay must preserve the merged classification — not
    // collapse it to StillOpen, not fail the poll. Proves Option A
    // loses no state (the reason Option B was rejected).
    let second = poll_pr_merge_status(&client, OWNER, REPO, PR_NUMBER)
        .await
        .expect("304 replay of a merged PR must not fail (issue #385)");
    assert_eq!(
        second,
        MergeStatus::Merged {
            merge_commit_sha: "abc123".to_string()
        },
        "304 replay must not lose the merged state"
    );
}

#[tokio::test]
async fn conditional_304_replay_preserves_closed_unmerged_state() {
    let gh = MockGitHub::start().await;
    mount_pulls_two_arm(&gh, r#"{"merged": false, "state": "closed"}"#).await;

    let client = mock_client(&gh);
    let first = poll_pr_merge_status(&client, OWNER, REPO, PR_NUMBER)
        .await
        .expect("fresh poll classifies");
    assert_eq!(first, MergeStatus::ClosedWithoutMerge);

    let second = poll_pr_merge_status(&client, OWNER, REPO, PR_NUMBER)
        .await
        .expect("304 replay of a closed PR must not fail (issue #385)");
    assert_eq!(second, MergeStatus::ClosedWithoutMerge);
}

#[tokio::test]
async fn unknown_merge_state_fails_closed() {
    let gh = MockGitHub::start().await;
    gh.mount(
        "GET",
        PR_PATH,
        serde_json::json!({"merged": false, "state": "mystery"}),
    )
    .await;
    let client = mock_client(&gh);
    let err = poll_pr_merge_status(&client, OWNER, REPO, PR_NUMBER)
        .await
        .expect_err("unrecognised state must not default to StillOpen");
    let text = format!("{err:?}");
    assert!(
        text.contains("unrecognised PR merge payload"),
        "expected fail-closed merge error: {text}"
    );
}

#[tokio::test]
async fn missing_merge_fields_fail_closed() {
    let gh = MockGitHub::start().await;
    gh.mount("GET", PR_PATH, serde_json::json!({"title": "no state"}))
        .await;
    let client = mock_client(&gh);
    let err = poll_pr_merge_status(&client, OWNER, REPO, PR_NUMBER)
        .await
        .expect_err("missing merged/state must not default to StillOpen");
    let text = format!("{err:?}");
    assert!(
        text.contains("unrecognised PR merge payload"),
        "expected fail-closed merge error: {text}"
    );
}

#[tokio::test]
async fn watcher_and_finalizer_share_etag_and_revalidate_changes() {
    let gh = MockGitHub::start().await;
    let client = mock_client(&gh);

    Mock::given(method("GET"))
        .and(path(PR_PATH))
        .and(header("accept", MERGE_WATCH_ACCEPT))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("etag", "\"watch-open\"")
                .set_body_string(r#"{"merged": false, "state": "open"}"#),
        )
        .up_to_n_times(1)
        .expect(1)
        .mount(gh.server())
        .await;

    let watch =
        poll_pr_merge_status_with_accept(&client, OWNER, REPO, PR_NUMBER, MERGE_WATCH_ACCEPT)
            .await
            .expect("watcher poll");
    assert_eq!(watch, MergeStatus::StillOpen);
    Mock::given(method("GET"))
        .and(path(PR_PATH))
        .and(header("if-none-match", "\"watch-open\""))
        .respond_with(ResponseTemplate::new(304))
        .up_to_n_times(1)
        .expect(1)
        .mount(gh.server())
        .await;
    assert_eq!(
        poll_pr_merge_status(&client, OWNER, REPO, PR_NUMBER)
            .await
            .unwrap(),
        MergeStatus::StillOpen
    );

    Mock::given(method("GET"))
        .and(path(PR_PATH))
        .and(header("accept", "application/vnd.github+json"))
        .and(header("if-none-match", "\"watch-open\""))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("etag", "\"fin-merged\"")
                .set_body_string(
                    r#"{"merged": true, "state": "closed", "merge_commit_sha": "deadbeef"}"#,
                ),
        )
        .expect(1)
        .mount(gh.server())
        .await;

    let fin = poll_pr_merge_status(&client, OWNER, REPO, PR_NUMBER)
        .await
        .expect("finalizer poll");
    assert_eq!(
        fin,
        MergeStatus::Merged {
            merge_commit_sha: "deadbeef".to_string()
        },
        "finalizer must see the merged body, not a 304 replay of the watcher open body"
    );
}

// ---------------------------------------------------------------------------
// Head fork status (lane gate): total, fail-closed.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn fork_status_same_repo_is_same_repo() {
    let gh = MockGitHub::start().await;
    gh.mount(
        "GET",
        PR_PATH,
        serde_json::json!({
            "state": "open", "merged": false,
            "head": {"sha": "abc", "repo": {"full_name": "OctoCat/Hello-World"}},
            "base": {"sha": "def", "repo": {"full_name": "octocat/hello-world"}}
        }),
    )
    .await;
    let client = mock_client(&gh);
    assert_eq!(
        poll_pr_head_fork_status(&client, OWNER, REPO, PR_NUMBER).await,
        PrHeadForkStatus::SameRepo,
        "case-insensitive full_name equality is same-repo"
    );
}

#[tokio::test]
async fn fork_status_different_repo_is_fork() {
    let gh = MockGitHub::start().await;
    gh.mount(
        "GET",
        PR_PATH,
        serde_json::json!({
            "state": "open", "merged": false,
            "head": {"sha": "abc", "repo": {"full_name": "someone/fork"}},
            "base": {"sha": "def", "repo": {"full_name": "octocat/hello-world"}}
        }),
    )
    .await;
    let client = mock_client(&gh);
    assert_eq!(
        poll_pr_head_fork_status(&client, OWNER, REPO, PR_NUMBER).await,
        PrHeadForkStatus::Fork
    );
}

#[tokio::test]
async fn fork_status_null_head_repo_is_head_repo_missing() {
    let gh = MockGitHub::start().await;
    gh.mount(
        "GET",
        PR_PATH,
        serde_json::json!({
            "state": "open", "merged": false,
            "head": {"sha": "abc", "repo": null},
            "base": {"sha": "def", "repo": {"full_name": "octocat/hello-world"}}
        }),
    )
    .await;
    let client = mock_client(&gh);
    assert_eq!(
        poll_pr_head_fork_status(&client, OWNER, REPO, PR_NUMBER).await,
        PrHeadForkStatus::HeadRepoMissing
    );
}

#[tokio::test]
async fn fork_status_poll_error_reads_unknown() {
    let gh = MockGitHub::start().await;
    gh.mount_status("GET", PR_PATH, 500, serde_json::json!({"message": "boom"}))
        .await;
    let client = mock_client(&gh);
    assert_eq!(
        poll_pr_head_fork_status(&client, OWNER, REPO, PR_NUMBER).await,
        PrHeadForkStatus::Unknown,
        "transient poll failure defers (never reads as a proven fork)"
    );
}

#[tokio::test]
async fn poll_pr_lifecycle_classifies_same_repo_and_304_replay() {
    let gh = MockGitHub::start().await;
    mount_pulls_two_arm(
        &gh,
        r#"{
            "state": "open", "merged": false,
            "head": {"sha": "abc", "repo": {"full_name": "OctoCat/Hello-World"}},
            "base": {"sha": "def", "repo": {"full_name": "octocat/hello-world"}}
        }"#,
    )
    .await;
    let client = mock_client(&gh);
    let expected = PrLifecyclePoll {
        merge_status: MergeStatus::StillOpen,
        head_fork_status: PrHeadForkStatus::SameRepo,
    };
    assert_eq!(
        poll_pr_lifecycle(&client, OWNER, REPO, PR_NUMBER)
            .await
            .unwrap(),
        expected
    );
    assert_eq!(
        poll_pr_lifecycle(&client, OWNER, REPO, PR_NUMBER)
            .await
            .unwrap(),
        expected
    );
}

#[tokio::test]
async fn poll_pr_lifecycle_classifies_fork_and_deleted_fork() {
    let gh = MockGitHub::start().await;
    gh.mount(
        "GET",
        PR_PATH,
        serde_json::json!({
            "state": "open", "merged": false,
            "head": {"sha": "abc", "repo": {"full_name": "someone/fork"}},
            "base": {"sha": "def", "repo": {"full_name": "octocat/hello-world"}}
        }),
    )
    .await;
    let client = mock_client(&gh);
    assert_eq!(
        poll_pr_lifecycle(&client, OWNER, REPO, PR_NUMBER)
            .await
            .unwrap(),
        PrLifecyclePoll {
            merge_status: MergeStatus::StillOpen,
            head_fork_status: PrHeadForkStatus::Fork,
        }
    );

    let gh_missing = MockGitHub::start().await;
    gh_missing
        .mount(
            "GET",
            PR_PATH,
            serde_json::json!({
                "state": "closed", "merged": false,
                "head": {"sha": "abc", "repo": null},
                "base": {"sha": "def", "repo": {"full_name": "octocat/hello-world"}}
            }),
        )
        .await;
    let client_missing = mock_client(&gh_missing);
    assert_eq!(
        poll_pr_lifecycle(&client_missing, OWNER, REPO, PR_NUMBER)
            .await
            .unwrap(),
        PrLifecyclePoll {
            merge_status: MergeStatus::ClosedWithoutMerge,
            head_fork_status: PrHeadForkStatus::HeadRepoMissing,
        }
    );
}

#[tokio::test]
async fn poll_pr_lifecycle_maps_404_to_not_found_and_unknown_fork() {
    let gh = MockGitHub::start().await;
    gh.mount_status(
        "GET",
        PR_PATH,
        404,
        serde_json::json!({"message": "Not Found"}),
    )
    .await;
    let client = mock_client(&gh);
    assert_eq!(
        poll_pr_lifecycle(&client, OWNER, REPO, PR_NUMBER)
            .await
            .unwrap(),
        PrLifecyclePoll {
            merge_status: MergeStatus::NotFound,
            head_fork_status: PrHeadForkStatus::Unknown,
        }
    );
}
