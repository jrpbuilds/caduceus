//! Pure CI rollup truth table and fetch-layer pagination
//! (/ review).

use caduceus::config::Config;
use caduceus::github::{
    fetch_ci_rollup, is_safe_commit_sha, rollup, CheckRun, CheckRunApp, CheckRunsPage, CiRollup,
    Client, CombinedStatus, HttpCache,
};
use wiremock::matchers::{method, path, query_param, query_param_is_missing};
use wiremock::{Match, Mock, MockServer, Request, ResponseTemplate};

#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::tempdir;

fn status(state: &str, total: u64) -> CombinedStatus {
    CombinedStatus {
        state: Some(state.to_string()),
        total_count: Some(total),
    }
}

fn empty_status() -> CombinedStatus {
    CombinedStatus {
        state: Some("pending".to_string()),
        total_count: Some(0),
    }
}

fn checks(runs: Vec<CheckRun>, total: Option<u64>) -> CheckRunsPage {
    let total_count = total.or(Some(runs.len() as u64));
    CheckRunsPage {
        total_count,
        check_runs: runs,
    }
}

fn run(status: &str, conclusion: Option<&str>) -> CheckRun {
    CheckRun {
        status: Some(status.to_string()),
        conclusion: conclusion.map(str::to_string),
        name: None,
        app: None,
    }
}

fn named_run(
    status: &str,
    conclusion: Option<&str>,
    name: Option<&str>,
    app_id: Option<u64>,
    slug: Option<&str>,
) -> CheckRun {
    CheckRun {
        status: Some(status.to_string()),
        conclusion: conclusion.map(str::to_string),
        name: name.map(str::to_string),
        app: match (app_id, slug) {
            (None, None) => None,
            _ => Some(CheckRunApp {
                id: app_id,
                slug: slug.map(str::to_string),
            }),
        },
    }
}

/// A run from Caduceus's own App + check name (the lane's run).
fn own_run(status: &str, conclusion: Option<&str>) -> CheckRun {
    named_run(
        status,
        conclusion,
        Some("caduceus-review"),
        Some(6214891),
        Some("caduceus-review"),
    )
}

fn success_run() -> serde_json::Value {
    serde_json::json!({"status": "completed", "conclusion": "success"})
}

fn failure_run() -> serde_json::Value {
    serde_json::json!({"status": "completed", "conclusion": "failure"})
}

struct NoHeader(&'static str);

impl Match for NoHeader {
    fn matches(&self, req: &Request) -> bool {
        !req.headers.contains_key(self.0)
    }
}

fn client_for(server: &MockServer, state_dir: &std::path::Path) -> Client {
    let mut cfg = Config::test_defaults(state_dir);
    cfg.api_base = server.uri();
    cfg.github_token = Some("ghp_testtoken_value_xyz".to_string());
    let cache = HttpCache::open(state_dir).expect("cache");
    Client::with_cache(&cfg, cache).expect("client")
}

#[test]
fn empty_empty_is_absent_even_when_combined_state_is_pending() {
    assert_eq!(
        rollup(&empty_status(), &checks(vec![], Some(0))),
        CiRollup::Absent
    );
}

#[test]
fn legacy_failure_is_failure() {
    assert_eq!(
        rollup(&status("failure", 1), &checks(vec![], Some(0))),
        CiRollup::Failure
    );
    assert_eq!(
        rollup(&status("error", 2), &checks(vec![], Some(0))),
        CiRollup::Failure
    );
}

#[test]
fn actions_only_in_progress_is_pending() {
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(vec![run("in_progress", None)], Some(1))
        ),
        CiRollup::Pending
    );
}

#[test]
fn success_status_plus_failing_check_is_failure() {
    assert_eq!(
        rollup(
            &status("success", 1),
            &checks(vec![run("completed", Some("failure"))], Some(1))
        ),
        CiRollup::Failure
    );
}

#[test]
fn failure_wins_over_sibling_pending_check() {
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(
                vec![run("completed", Some("failure")), run("in_progress", None),],
                Some(2)
            )
        ),
        CiRollup::Failure
    );
}

#[test]
fn neutral_and_skipped_only_is_success() {
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(
                vec![
                    run("completed", Some("neutral")),
                    run("completed", Some("skipped")),
                ],
                Some(2)
            )
        ),
        CiRollup::Success
    );
}

#[test]
fn action_required_is_pending() {
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(vec![run("completed", Some("action_required"))], Some(1))
        ),
        CiRollup::Pending
    );
}

#[test]
fn unrecognized_conclusion_does_not_admit() {
    // Fail-closed sentinel: ambiguous wire data is Unknown, not
    // the genuinely-running Pending (which admits).
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(vec![run("completed", Some("weird"))], Some(1))
        ),
        CiRollup::Unknown
    );
}

#[test]
fn unrecognized_combined_state_is_unknown() {
    assert_eq!(
        rollup(&status("weird", 1), &checks(vec![], Some(0))),
        CiRollup::Unknown
    );
}

#[test]
fn envelope_claiming_unseen_checks_is_unknown() {
    // total_count > 0 with an empty check_runs array: the payload
    // cannot be interpreted, so admission defers fail-closed
    // instead of looking merely pending.
    assert_eq!(
        rollup(&empty_status(), &checks(vec![], Some(3))),
        CiRollup::Unknown
    );
}

#[test]
fn unknown_does_not_mask_known_failure() {
    assert_eq!(
        rollup(
            &status("failure", 1),
            &checks(vec![run("completed", Some("weird"))], Some(1))
        ),
        CiRollup::Failure
    );
}

#[test]
fn all_success_is_success() {
    assert_eq!(
        rollup(
            &status("success", 1),
            &checks(vec![run("completed", Some("success"))], Some(1))
        ),
        CiRollup::Success
    );
}

#[test]
fn timed_out_and_startup_failure_are_failure() {
    for conclusion in ["timed_out", "startup_failure"] {
        assert_eq!(
            rollup(
                &empty_status(),
                &checks(vec![run("completed", Some(conclusion))], Some(1))
            ),
            CiRollup::Failure,
            "{conclusion}"
        );
    }
}

#[test]
fn cancelled_and_stale_alone_are_transient_pending() {
    // #874: a cancelled/stale attempt was superseded, not red. On
    // its own it must never roll up Failure (which the discovery
    // gate durably records against the SHA).
    for conclusion in ["cancelled", "stale"] {
        assert_eq!(
            rollup(
                &empty_status(),
                &checks(vec![run("completed", Some(conclusion))], Some(1))
            ),
            CiRollup::Pending,
            "{conclusion}"
        );
    }
}

#[test]
fn cancelled_first_attempt_shape_is_pending_not_failure() {
    // The #873 shape: first attempt cancelled within seconds of
    // the draft->ready transition while a sibling check is still
    // running. Pending admits; Failure wedged the SHA for good.
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(
                vec![
                    run("completed", Some("cancelled")),
                    run("completed", Some("cancelled")),
                    run("in_progress", None),
                ],
                Some(3)
            )
        ),
        CiRollup::Pending
    );
}

#[test]
fn cancelled_plus_success_is_pending() {
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(
                vec![
                    run("completed", Some("cancelled")),
                    run("completed", Some("success")),
                ],
                Some(2)
            )
        ),
        CiRollup::Pending
    );
}

#[test]
fn hard_failure_dominates_cancelled_sibling() {
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(
                vec![
                    run("completed", Some("cancelled")),
                    run("completed", Some("failure")),
                ],
                Some(2)
            )
        ),
        CiRollup::Failure
    );
}

#[test]
fn is_safe_commit_sha_table() {
    assert!(is_safe_commit_sha("a"));
    assert!(is_safe_commit_sha(
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    ));
    assert!(is_safe_commit_sha(
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    ));
    assert!(is_safe_commit_sha("ABCDEF"));
    assert!(!is_safe_commit_sha(""));
    assert!(!is_safe_commit_sha(
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    ));
    assert!(!is_safe_commit_sha("not-hex"));
    assert!(!is_safe_commit_sha("../etc"));
    assert!(!is_safe_commit_sha("abc/def"));
}

#[tokio::test]
async fn total_count_larger_than_latest_array_is_not_retryable() {
    // filter=latest can leave total_count > array length after a
    // re-run; Link termination means a single page with no next is
    // complete (review).
    let server = MockServer::start().await;
    let sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    Mock::given(method("GET"))
        .and(path(format!("/repos/owner/r/commits/{sha}/status")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "state": "pending",
            "total_count": 0,
            "statuses": []
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/repos/owner/r/commits/{sha}/check-runs")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "total_count": 2,
            "check_runs": [success_run()]
        })))
        .mount(&server)
        .await;

    let state_dir = tempdir("ci-total-gt-array");
    let client = client_for(&server, &state_dir);
    let rollup = fetch_ci_rollup(&client, "owner", "r", sha)
        .await
        .expect("complete single page must admit");
    assert_eq!(rollup, CiRollup::Success);
}

#[tokio::test]
async fn link_header_two_page_rollup() {
    let server = MockServer::start().await;
    let sha = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let page2 = format!(
        "{}/repos/owner/r/commits/{sha}/check-runs?filter=latest&per_page=100&page=2",
        server.uri()
    );
    Mock::given(method("GET"))
        .and(path(format!("/repos/owner/r/commits/{sha}/status")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "state": "pending",
            "total_count": 0,
            "statuses": []
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/repos/owner/r/commits/{sha}/check-runs")))
        .and(query_param_is_missing("page"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("Link", format!("<{page2}>; rel=\"next\""))
                .set_body_json(serde_json::json!({
                    "total_count": 2,
                    "check_runs": [success_run()]
                })),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/repos/owner/r/commits/{sha}/check-runs")))
        .and(query_param("page", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "total_count": 2,
            "check_runs": [failure_run()]
        })))
        .mount(&server)
        .await;

    let state_dir = tempdir("ci-two-page");
    let client = client_for(&server, &state_dir);
    let rollup = fetch_ci_rollup(&client, "owner", "r", sha)
        .await
        .expect("two pages roll up");
    assert_eq!(rollup, CiRollup::Failure);
}

#[tokio::test]
async fn check_runs_304_preserves_link_for_page_two() {
    let server = MockServer::start().await;
    let sha = "cccccccccccccccccccccccccccccccccccccccc";
    let page2 = format!(
        "{}/repos/owner/r/commits/{sha}/check-runs?filter=latest&per_page=100&page=2",
        server.uri()
    );
    Mock::given(method("GET"))
        .and(path(format!("/repos/owner/r/commits/{sha}/status")))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("etag", "\"status1\"")
                .set_body_json(serde_json::json!({
                    "state": "pending",
                    "total_count": 0,
                    "statuses": []
                })),
        )
        .mount(&server)
        .await;

    // Page 1: first GET (no If-None-Match) → 200 + ETag + Link.
    Mock::given(method("GET"))
        .and(path(format!("/repos/owner/r/commits/{sha}/check-runs")))
        .and(query_param_is_missing("page"))
        .and(NoHeader("if-none-match"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("etag", "\"page1\"")
                .insert_header("Link", format!("<{page2}>; rel=\"next\""))
                .set_body_json(serde_json::json!({
                    "total_count": 2,
                    "check_runs": [success_run()]
                })),
        )
        .expect(1)
        .mount(&server)
        .await;
    // Page 1 revalidation → 304 without Link (GitHub behaviour).
    Mock::given(method("GET"))
        .and(path(format!("/repos/owner/r/commits/{sha}/check-runs")))
        .and(query_param_is_missing("page"))
        .and(wiremock::matchers::header("if-none-match", "\"page1\""))
        .respond_with(ResponseTemplate::new(304))
        .expect(1)
        .mount(&server)
        .await;
    // Page 2 served both polls (distinct URL / cache key).
    Mock::given(method("GET"))
        .and(path(format!("/repos/owner/r/commits/{sha}/check-runs")))
        .and(query_param("page", "2"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("etag", "\"page2\"")
                .set_body_json(serde_json::json!({
                    "total_count": 2,
                    "check_runs": [failure_run()]
                })),
        )
        .expect(2)
        .mount(&server)
        .await;

    let state_dir = tempdir("ci-304-link");
    let client = client_for(&server, &state_dir);
    let first = fetch_ci_rollup(&client, "owner", "r", sha)
        .await
        .expect("first poll");
    assert_eq!(first, CiRollup::Failure);

    // Same client / cache: page-1 304 must still follow cached Link.
    let second = fetch_ci_rollup(&client, "owner", "r", sha)
        .await
        .expect("304 must not drop page 2");
    assert_eq!(second, CiRollup::Failure);
}

// ---------------------------------------------------------------------------
// Self-exclusion (Phase 4 PR-A1c): own slug+name runs never gate.
// ---------------------------------------------------------------------------

#[test]
fn own_failure_only_is_absent() {
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(vec![own_run("completed", Some("failure"))], Some(1))
        ),
        CiRollup::Absent
    );
}

#[test]
fn own_in_progress_only_is_absent_not_unknown() {
    // Tail regression: own-only in_progress must not read Unknown
    // forever (admission defer loop).
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(vec![own_run("in_progress", None)], Some(1))
        ),
        CiRollup::Absent
    );
}

#[test]
fn own_cancelled_only_is_absent() {
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(vec![own_run("completed", Some("cancelled"))], Some(1))
        ),
        CiRollup::Absent
    );
}

#[test]
fn own_plus_other_failure_is_failure() {
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(
                vec![
                    own_run("completed", Some("failure")),
                    run("completed", Some("failure")),
                ],
                Some(2)
            )
        ),
        CiRollup::Failure
    );
}

#[test]
fn own_failure_plus_other_success_is_success() {
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(
                vec![
                    own_run("completed", Some("failure")),
                    run("completed", Some("success")),
                ],
                Some(2)
            )
        ),
        CiRollup::Success
    );
}

#[test]
fn own_failure_plus_other_pending_is_pending() {
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(
                vec![
                    own_run("completed", Some("failure")),
                    run("in_progress", None)
                ],
                Some(2)
            )
        ),
        CiRollup::Pending
    );
}

#[test]
fn other_app_own_name_counts() {
    // Conjunct: name matches, slug does not — counts normally.
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(
                vec![named_run(
                    "completed",
                    Some("failure"),
                    Some("caduceus-review"),
                    Some(999),
                    Some("other-app"),
                )],
                Some(1)
            )
        ),
        CiRollup::Failure
    );
}

#[test]
fn own_app_other_name_counts() {
    // Conjunct: slug matches, name does not — counts normally.
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(
                vec![named_run(
                    "completed",
                    Some("failure"),
                    Some("other-check"),
                    Some(6214891),
                    Some("caduceus-review"),
                )],
                Some(1)
            )
        ),
        CiRollup::Failure
    );
}

#[test]
fn missing_app_or_name_counts() {
    // Fail-closed: absent identity fields are never own.
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(vec![run("completed", Some("failure"))], Some(1))
        ),
        CiRollup::Failure
    );
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(
                vec![named_run(
                    "completed",
                    Some("failure"),
                    Some("caduceus-review"),
                    None,
                    None,
                )],
                Some(1)
            )
        ),
        CiRollup::Failure
    );
}

#[test]
fn envelope_total_with_own_only_collected_is_absent() {
    // total_count includes own/superseded runs; the envelope guard
    // keys on raw-collected (non-empty here), the tail on the
    // effective set.
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(vec![own_run("in_progress", None)], Some(3))
        ),
        CiRollup::Absent
    );
}

#[test]
fn two_installations_both_excluded() {
    // One App, two installations: same slug+name, different ids.
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(
                vec![
                    named_run(
                        "in_progress",
                        None,
                        Some("caduceus-review"),
                        Some(111),
                        Some("caduceus-review"),
                    ),
                    named_run(
                        "completed",
                        Some("failure"),
                        Some("caduceus-review"),
                        Some(222),
                        Some("caduceus-review"),
                    ),
                ],
                Some(2)
            )
        ),
        CiRollup::Absent
    );
}

#[tokio::test]
async fn fetch_own_unrecognized_conclusion_is_excluded() {
    // Own runs skip the fetch-layer unrecognized gate too: a novel
    // own conclusion can never Retryable-wedge admission.
    let server = MockServer::start().await;
    let sha = "dddddddddddddddddddddddddddddddddddddddd";
    Mock::given(method("GET"))
        .and(path(format!("/repos/owner/r/commits/{sha}/status")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "state": "pending",
            "total_count": 0,
            "statuses": []
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/repos/owner/r/commits/{sha}/check-runs")))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "total_count": 1,
            "check_runs": [{
                "status": "completed",
                "conclusion": "some_future_conclusion",
                "name": "caduceus-review",
                "app": {"id": 6214891, "slug": "caduceus-review"}
            }]
        })))
        .mount(&server)
        .await;

    let state_dir = tempdir("ci-own-unrecognized");
    let client = client_for(&server, &state_dir);
    let result = fetch_ci_rollup(&client, "owner", "r", sha)
        .await
        .expect("own unrecognized conclusion must not wedge the fetch");
    assert_eq!(result, CiRollup::Absent);
}
