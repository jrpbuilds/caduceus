//! Pure CI rollup truth table and fetch-layer pagination
//! (/ review).

use caduceus::config::Config;
use caduceus::github::{
    fetch_ci_rollup, is_safe_commit_sha, rollup, CheckRun, CheckRunApp, CheckRunsPage,
    CiLookupError, CiRollup, Client, CombinedStatus, HttpCache,
};
use chrono::{DateTime, Utc};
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
        ..Default::default()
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
        ..Default::default()
    }
}

fn ts(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .expect("test timestamp parses")
        .with_timezone(&Utc)
}

/// One named attempt under a given name, with optional wire
/// ordering evidence (`id` / timestamps) to exercise dedupe keys.
fn attempt(
    name: &str,
    status: &str,
    conclusion: Option<&str>,
    id: Option<u64>,
    started_at: Option<&str>,
    completed_at: Option<&str>,
) -> CheckRun {
    CheckRun {
        id,
        status: Some(status.to_string()),
        conclusion: conclusion.map(str::to_string),
        name: Some(name.to_string()),
        app: None,
        started_at: started_at.map(ts),
        completed_at: completed_at.map(ts),
    }
}

/// Stamp *run* as published by the App identified by `app_id` /
/// `slug`, for dedupe-identity tests.
fn with_app(run: CheckRun, app_id: Option<u64>, slug: Option<&str>) -> CheckRun {
    let mut run = run;
    run.app = Some(CheckRunApp {
        id: app_id,
        slug: slug.map(str::to_string),
    });
    run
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
    // A cancelled/stale attempt was superseded, not red. On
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
    // Cancelled-first-attempt shape: first attempt cancelled within seconds of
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
async fn hard_check_failure_skips_combined_status() {
    let server = MockServer::start().await;
    let sha = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    Mock::given(method("GET"))
        .and(path(format!("/repos/owner/r/commits/{sha}/check-runs")))
        .and(query_param("filter", "latest"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "total_count": 1, "check_runs": [failure_run()]
        })))
        .mount(&server)
        .await;
    let client = client_for(&server, &tempdir("ci-hard-failure"));
    assert_eq!(
        fetch_ci_rollup(&client, "owner", "r", sha).await.unwrap(),
        CiRollup::Failure
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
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
// Self-exclusion: own slug+name runs never gate.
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

// ---------------------------------------------------------------------------
// Latest-attempt dedupe: a rerun supersedes earlier attempts under
// the same name, so only the replacement verdict gates the SHA.
// ---------------------------------------------------------------------------

#[test]
fn superseded_failure_replaced_by_success_same_name_is_success() {
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(
                vec![
                    attempt(
                        "ci",
                        "completed",
                        Some("failure"),
                        Some(1),
                        Some("2026-12-26T10:00:00Z"),
                        Some("2026-12-26T10:05:00Z"),
                    ),
                    attempt(
                        "ci",
                        "completed",
                        Some("success"),
                        Some(2),
                        Some("2026-12-26T11:00:00Z"),
                        Some("2026-12-26T11:05:00Z"),
                    ),
                ],
                Some(2)
            )
        ),
        CiRollup::Success
    );
}

#[test]
fn superseded_failure_replaced_by_success_same_name_is_success_when_latest_first() {
    // Wire order must not matter when ordering evidence is present:
    // the higher id / later attempt wins wherever it sits.
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(
                vec![
                    attempt(
                        "ci",
                        "completed",
                        Some("success"),
                        Some(2),
                        Some("2026-12-26T11:00:00Z"),
                        Some("2026-12-26T11:05:00Z"),
                    ),
                    attempt(
                        "ci",
                        "completed",
                        Some("failure"),
                        Some(1),
                        Some("2026-12-26T10:00:00Z"),
                        Some("2026-12-26T10:05:00Z"),
                    ),
                ],
                Some(2)
            )
        ),
        CiRollup::Success
    );
}

#[test]
fn earlier_success_replaced_by_latest_failure_same_name_is_failure() {
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(
                vec![
                    attempt(
                        "ci",
                        "completed",
                        Some("success"),
                        Some(1),
                        Some("2026-12-26T10:00:00Z"),
                        Some("2026-12-26T10:05:00Z"),
                    ),
                    attempt(
                        "ci",
                        "completed",
                        Some("failure"),
                        Some(2),
                        Some("2026-12-26T11:00:00Z"),
                        Some("2026-12-26T11:05:00Z"),
                    ),
                ],
                Some(2)
            )
        ),
        CiRollup::Failure
    );
}

#[test]
fn gate_shape_superseded_attempt_is_success_not_failure() {
    // Superseded attempt: needs cancelled and `gate` failed.
    // Replacement attempt: everything succeeded. The stale gate
    // failure must not reject the SHA.
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(
                vec![
                    attempt(
                        "build",
                        "completed",
                        Some("cancelled"),
                        Some(1),
                        Some("2026-12-26T10:00:00Z"),
                        Some("2026-12-26T10:01:00Z"),
                    ),
                    attempt(
                        "test",
                        "completed",
                        Some("cancelled"),
                        Some(2),
                        Some("2026-12-26T10:00:00Z"),
                        Some("2026-12-26T10:01:00Z"),
                    ),
                    attempt(
                        "gate",
                        "completed",
                        Some("failure"),
                        Some(3),
                        Some("2026-12-26T10:01:00Z"),
                        Some("2026-12-26T10:02:00Z"),
                    ),
                    attempt(
                        "build",
                        "completed",
                        Some("success"),
                        Some(4),
                        Some("2026-12-26T11:00:00Z"),
                        Some("2026-12-26T11:05:00Z"),
                    ),
                    attempt(
                        "test",
                        "completed",
                        Some("success"),
                        Some(5),
                        Some("2026-12-26T11:00:00Z"),
                        Some("2026-12-26T11:05:00Z"),
                    ),
                    attempt(
                        "gate",
                        "completed",
                        Some("success"),
                        Some(6),
                        Some("2026-12-26T11:05:00Z"),
                        Some("2026-12-26T11:06:00Z"),
                    ),
                ],
                Some(6)
            )
        ),
        CiRollup::Success
    );
}

#[test]
fn superseded_failure_latest_in_progress_or_queued_is_pending() {
    for status in ["in_progress", "queued"] {
        assert_eq!(
            rollup(
                &empty_status(),
                &checks(
                    vec![
                        attempt(
                            "ci",
                            "completed",
                            Some("failure"),
                            Some(1),
                            Some("2026-12-26T10:00:00Z"),
                            Some("2026-12-26T10:05:00Z"),
                        ),
                        attempt(
                            "ci",
                            status,
                            None,
                            Some(2),
                            Some("2026-12-26T11:00:00Z"),
                            None,
                        ),
                    ],
                    Some(2)
                )
            ),
            CiRollup::Pending,
            "{status}"
        );
    }
}

#[test]
fn superseded_cancelled_replaced_by_success_same_name_is_success() {
    // The cancelled attempt's transient verdict is superseded too:
    // it must not linger as Pending once the replacement succeeded.
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(
                vec![
                    attempt(
                        "ci",
                        "completed",
                        Some("cancelled"),
                        Some(1),
                        Some("2026-12-26T10:00:00Z"),
                        Some("2026-12-26T10:01:00Z"),
                    ),
                    attempt(
                        "ci",
                        "completed",
                        Some("success"),
                        Some(2),
                        Some("2026-12-26T11:00:00Z"),
                        Some("2026-12-26T11:05:00Z"),
                    ),
                ],
                Some(2)
            )
        ),
        CiRollup::Success
    );
}

#[test]
fn dedupe_falls_back_to_started_at_when_ids_missing() {
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(
                vec![
                    attempt(
                        "ci",
                        "completed",
                        Some("failure"),
                        None,
                        Some("2026-12-26T10:00:00Z"),
                        Some("2026-12-26T10:05:00Z"),
                    ),
                    // Latest attempt first by time, second in array:
                    // started_at (not position) must decide.
                    attempt(
                        "ci",
                        "completed",
                        Some("success"),
                        None,
                        Some("2026-12-26T11:00:00Z"),
                        Some("2026-12-26T11:05:00Z"),
                    ),
                ],
                Some(2)
            )
        ),
        CiRollup::Success
    );
    // A still-running replacement (no completed_at) with a later
    // start supersedes the completed failure on timestamps alone.
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(
                vec![
                    attempt(
                        "ci",
                        "in_progress",
                        None,
                        None,
                        Some("2026-12-26T11:00:00Z"),
                        None,
                    ),
                    attempt(
                        "ci",
                        "completed",
                        Some("failure"),
                        None,
                        Some("2026-12-26T10:00:00Z"),
                        Some("2026-12-26T10:05:00Z"),
                    ),
                ],
                Some(2)
            )
        ),
        CiRollup::Pending
    );
}

#[test]
fn dedupe_falls_back_to_id_when_timestamps_missing() {
    // Higher id wins even when it appears first in the array.
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(
                vec![
                    attempt("ci", "completed", Some("success"), Some(2), None, None),
                    attempt("ci", "completed", Some("failure"), Some(1), None, None),
                ],
                Some(2)
            )
        ),
        CiRollup::Success
    );
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(
                vec![
                    attempt("ci", "completed", Some("failure"), Some(2), None, None),
                    attempt("ci", "completed", Some("success"), Some(1), None, None),
                ],
                Some(2)
            )
        ),
        CiRollup::Failure
    );
}

#[test]
fn dedupe_without_ordering_evidence_uses_collected_order() {
    // No ids or timestamps on either attempt: the later collected
    // row is the replacement, deterministically.
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(
                vec![
                    attempt("ci", "completed", Some("failure"), None, None, None),
                    attempt("ci", "completed", Some("success"), None, None, None),
                ],
                Some(2)
            )
        ),
        CiRollup::Success
    );
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(
                vec![
                    attempt("ci", "completed", Some("success"), None, None, None),
                    attempt("ci", "completed", Some("failure"), None, None, None),
                ],
                Some(2)
            )
        ),
        CiRollup::Failure
    );
}

#[test]
fn unnamed_and_empty_named_runs_are_never_deduped() {
    // No name: independent siblings, a later success cannot
    // supersede an unnamed failure.
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(
                vec![
                    run("completed", Some("failure")),
                    run("completed", Some("success")),
                ],
                Some(2)
            )
        ),
        CiRollup::Failure
    );
    // Empty name: same rule as missing name.
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(
                vec![
                    named_run("completed", Some("failure"), Some(""), None, None),
                    named_run("completed", Some("success"), Some(""), None, None),
                ],
                Some(2)
            )
        ),
        CiRollup::Failure
    );
    // A named replacement cannot suppress an unnamed sibling.
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(
                vec![
                    run("completed", Some("failure")),
                    attempt(
                        "ci",
                        "completed",
                        Some("success"),
                        Some(2),
                        Some("2026-12-26T11:00:00Z"),
                        Some("2026-12-26T11:05:00Z"),
                    ),
                ],
                Some(2)
            )
        ),
        CiRollup::Failure
    );
}

#[test]
fn different_names_are_independent() {
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(
                vec![
                    attempt(
                        "a",
                        "completed",
                        Some("failure"),
                        Some(1),
                        Some("2026-12-26T10:00:00Z"),
                        Some("2026-12-26T10:05:00Z"),
                    ),
                    attempt(
                        "b",
                        "completed",
                        Some("success"),
                        Some(2),
                        Some("2026-12-26T11:00:00Z"),
                        Some("2026-12-26T11:05:00Z"),
                    ),
                ],
                Some(2)
            )
        ),
        CiRollup::Failure
    );
}

#[test]
fn same_name_from_different_apps_is_never_deduped() {
    // A later success from App 2 must not mask an earlier failure
    // from App 1 under the same check name: different publishers,
    // independent verdicts.
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(
                vec![
                    with_app(
                        attempt(
                            "gate",
                            "completed",
                            Some("failure"),
                            Some(1),
                            Some("2026-12-26T10:00:00Z"),
                            Some("2026-12-26T10:05:00Z"),
                        ),
                        Some(1),
                        None,
                    ),
                    with_app(
                        attempt(
                            "gate",
                            "completed",
                            Some("success"),
                            Some(2),
                            Some("2026-12-26T11:00:00Z"),
                            Some("2026-12-26T11:05:00Z"),
                        ),
                        Some(2),
                        None,
                    ),
                ],
                Some(2)
            )
        ),
        CiRollup::Failure
    );
}

#[test]
fn same_name_same_app_rerun_dedupes_to_latest() {
    // Same publisher, same name: the rerun supersedes the earlier
    // attempt in both verdict directions.
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(
                vec![
                    with_app(
                        attempt(
                            "gate",
                            "completed",
                            Some("failure"),
                            Some(1),
                            Some("2026-12-26T10:00:00Z"),
                            Some("2026-12-26T10:05:00Z"),
                        ),
                        Some(1),
                        None,
                    ),
                    with_app(
                        attempt(
                            "gate",
                            "completed",
                            Some("success"),
                            Some(2),
                            Some("2026-12-26T11:00:00Z"),
                            Some("2026-12-26T11:05:00Z"),
                        ),
                        Some(1),
                        None,
                    ),
                ],
                Some(2)
            )
        ),
        CiRollup::Success
    );
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(
                vec![
                    with_app(
                        attempt(
                            "gate",
                            "completed",
                            Some("success"),
                            Some(1),
                            Some("2026-12-26T10:00:00Z"),
                            Some("2026-12-26T10:05:00Z"),
                        ),
                        Some(1),
                        None,
                    ),
                    with_app(
                        attempt(
                            "gate",
                            "completed",
                            Some("failure"),
                            Some(2),
                            Some("2026-12-26T11:00:00Z"),
                            Some("2026-12-26T11:05:00Z"),
                        ),
                        Some(1),
                        None,
                    ),
                ],
                Some(2)
            )
        ),
        CiRollup::Failure
    );
}

#[test]
fn same_name_app_and_no_app_are_never_deduped() {
    // Attributed and unattributed runs never supersede each other,
    // in either order.
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(
                vec![
                    with_app(
                        attempt(
                            "gate",
                            "completed",
                            Some("failure"),
                            Some(1),
                            Some("2026-12-26T10:00:00Z"),
                            Some("2026-12-26T10:05:00Z"),
                        ),
                        Some(1),
                        None,
                    ),
                    attempt(
                        "gate",
                        "completed",
                        Some("success"),
                        Some(2),
                        Some("2026-12-26T11:00:00Z"),
                        Some("2026-12-26T11:05:00Z"),
                    ),
                ],
                Some(2)
            )
        ),
        CiRollup::Failure
    );
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(
                vec![
                    attempt(
                        "gate",
                        "completed",
                        Some("failure"),
                        Some(1),
                        Some("2026-12-26T10:00:00Z"),
                        Some("2026-12-26T10:05:00Z"),
                    ),
                    with_app(
                        attempt(
                            "gate",
                            "completed",
                            Some("success"),
                            Some(2),
                            Some("2026-12-26T11:00:00Z"),
                            Some("2026-12-26T11:05:00Z"),
                        ),
                        Some(1),
                        None,
                    ),
                ],
                Some(2)
            )
        ),
        CiRollup::Failure
    );
}

#[test]
fn slug_identity_dedupes_case_insensitively_and_separates_other_slugs() {
    // No id: the lowercased slug is the publisher identity, so a
    // case-only difference still dedupes to the latest attempt.
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(
                vec![
                    with_app(
                        attempt(
                            "gate",
                            "completed",
                            Some("failure"),
                            Some(1),
                            Some("2026-12-26T10:00:00Z"),
                            Some("2026-12-26T10:05:00Z"),
                        ),
                        None,
                        Some("CI-App"),
                    ),
                    with_app(
                        attempt(
                            "gate",
                            "completed",
                            Some("success"),
                            Some(2),
                            Some("2026-12-26T11:00:00Z"),
                            Some("2026-12-26T11:05:00Z"),
                        ),
                        None,
                        Some("ci-app"),
                    ),
                ],
                Some(2)
            )
        ),
        CiRollup::Success
    );
    // Distinct slugs are distinct publishers: no dedupe.
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(
                vec![
                    with_app(
                        attempt(
                            "gate",
                            "completed",
                            Some("failure"),
                            Some(1),
                            Some("2026-12-26T10:00:00Z"),
                            Some("2026-12-26T10:05:00Z"),
                        ),
                        None,
                        Some("app-one"),
                    ),
                    with_app(
                        attempt(
                            "gate",
                            "completed",
                            Some("success"),
                            Some(2),
                            Some("2026-12-26T11:00:00Z"),
                            Some("2026-12-26T11:05:00Z"),
                        ),
                        None,
                        Some("app-two"),
                    ),
                ],
                Some(2)
            )
        ),
        CiRollup::Failure
    );
    // A present id is the identity even when slugs differ.
    assert_eq!(
        rollup(
            &empty_status(),
            &checks(
                vec![
                    with_app(
                        attempt(
                            "gate",
                            "completed",
                            Some("failure"),
                            Some(1),
                            Some("2026-12-26T10:00:00Z"),
                            Some("2026-12-26T10:05:00Z"),
                        ),
                        Some(7),
                        Some("app-one"),
                    ),
                    with_app(
                        attempt(
                            "gate",
                            "completed",
                            Some("success"),
                            Some(2),
                            Some("2026-12-26T11:00:00Z"),
                            Some("2026-12-26T11:05:00Z"),
                        ),
                        Some(7),
                        Some("app-two"),
                    ),
                ],
                Some(2)
            )
        ),
        CiRollup::Success
    );
}

#[tokio::test]
async fn fetch_superseded_unrecognized_conclusion_is_excluded() {
    // Only the latest attempt per name reaches the unrecognized
    // gate: a superseded attempt's novel conclusion cannot wedge
    // admission once its replacement succeeded. The wire payload
    // also proves `id`/`started_at`/`completed_at` deserialize.
    let server = MockServer::start().await;
    let sha = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";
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
            "check_runs": [
                {
                    "id": 1,
                    "name": "ci",
                    "status": "completed",
                    "conclusion": "some_future_conclusion",
                    "started_at": "2026-12-26T10:00:00Z",
                    "completed_at": "2026-12-26T10:05:00Z"
                },
                {
                    "id": 2,
                    "name": "ci",
                    "status": "completed",
                    "conclusion": "success",
                    "started_at": "2026-12-26T11:00:00Z",
                    "completed_at": "2026-12-26T11:05:00Z"
                }
            ]
        })))
        .mount(&server)
        .await;

    let state_dir = tempdir("ci-superseded-unrecognized");
    let client = client_for(&server, &state_dir);
    let result = fetch_ci_rollup(&client, "owner", "r", sha)
        .await
        .expect("superseded unrecognized conclusion must not wedge the fetch");
    assert_eq!(result, CiRollup::Success);
}

#[tokio::test]
async fn fetch_latest_unrecognized_conclusion_is_retryable() {
    // Dedupe must not soften the gate for the surviving attempt:
    // a novel conclusion on the latest attempt stays Retryable.
    let server = MockServer::start().await;
    let sha = "ffffffffffffffffffffffffffffffffffffffff";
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
            "total_count": 3,
            "check_runs": [
                failure_run(),
                {
                    "id": 1,
                    "name": "ci",
                    "status": "completed",
                    "conclusion": "success",
                    "started_at": "2026-12-26T10:00:00Z",
                    "completed_at": "2026-12-26T10:05:00Z"
                },
                {
                    "id": 2,
                    "name": "ci",
                    "status": "completed",
                    "conclusion": "some_future_conclusion",
                    "started_at": "2026-12-26T11:00:00Z",
                    "completed_at": "2026-12-26T11:05:00Z"
                }
            ]
        })))
        .mount(&server)
        .await;

    let state_dir = tempdir("ci-latest-unrecognized");
    let client = client_for(&server, &state_dir);
    let result = fetch_ci_rollup(&client, "owner", "r", sha).await;
    assert!(
        matches!(result, Err(CiLookupError::Retryable(_))),
        "latest unrecognized conclusion must stay Retryable, got {result:?}"
    );
}

#[tokio::test]
async fn fetch_unrecognized_from_other_app_is_not_masked_by_success() {
    // App 1's unrecognized conclusion must survive dedupe against
    // App 2's later same-named success: the gate stays Retryable
    // instead of admitting on the foreign success.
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
            "check_runs": [
                {
                    "id": 1,
                    "name": "ci",
                    "status": "completed",
                    "conclusion": "some_future_conclusion",
                    "app": {"id": 1, "slug": "app-one"},
                    "started_at": "2026-12-26T10:00:00Z",
                    "completed_at": "2026-12-26T10:05:00Z"
                },
                {
                    "id": 2,
                    "name": "ci",
                    "status": "completed",
                    "conclusion": "success",
                    "app": {"id": 2, "slug": "app-two"},
                    "started_at": "2026-12-26T11:00:00Z",
                    "completed_at": "2026-12-26T11:05:00Z"
                }
            ]
        })))
        .mount(&server)
        .await;

    let state_dir = tempdir("ci-other-app-unrecognized");
    let client = client_for(&server, &state_dir);
    let result = fetch_ci_rollup(&client, "owner", "r", sha).await;
    assert!(
        matches!(result, Err(CiLookupError::Retryable(_))),
        "foreign unrecognized conclusion must stay Retryable, got {result:?}"
    );
}

#[test]
fn unrecognized_check_run_status_is_unknown() {
    let result = rollup(
        &empty_status(),
        &checks(vec![run("not-a-status", None)], Some(1)),
    );
    assert_eq!(result, CiRollup::Unknown);
}
