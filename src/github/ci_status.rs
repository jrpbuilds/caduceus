//! Combined commit status + check-run rollup for Auto Review's CI
//! gate.
//!
//! The combined-status endpoint is legacy statuses only; GitHub
//! Actions reports check runs. The gate therefore reads both against
//! the watched **base** repo and rolls them up with precedence
//! failure > unknown > pending > success > absent. Only genuine
//! failures (`failure`/`timed_out`/`startup_failure`, legacy
//! `failure`/`error`) count as failure; `cancelled`/`stale`
//! conclusions are transient — a cancelled attempt is superseded
//! by a rerun, so a rollup whose only non-success evidence is
//! cancelled/stale runs reads as pending.
//!
//! Pure [`rollup`] takes already-decoded payloads so the truth table
//! can be unit-tested without HTTP. [`fetch_ci_rollup`] owns the
//! GETs, the legacy-failure short-circuit, pagination, and
//! rate-limit / auth error mapping.
//!
//! Named check runs are deduped to their latest attempt per
//! publishing App before classification: a rerun supersedes
//! earlier attempts from the same App under the same name, so
//! only the replacement's verdict gates the SHA. Same-named
//! runs from different Apps are independent and never deduped
//! together. Unnamed runs carry no attempt identity and are
//! never deduped.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::Deserialize;
use url::Url;

use crate::github::link_header::parse_next_link;
use crate::github::poll::MAX_PAGES_PER_ENDPOINT;
use crate::github::{Client, Response, ACCEPT_VALUE};
use crate::infra::error::CaduceusError;

/// Check runs fetched per page. GitHub's documented maximum.
pub const CHECK_RUNS_PER_PAGE: u32 = 100;

/// Verdict of the CI gate for one head SHA.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CiRollup {
    /// No statuses and no check runs reported.
    Absent,
    /// Something is genuinely still running, waiting, or needs
    /// maintainer approval (`action_required`).
    Pending,
    /// All reported contexts finished successfully (or
    /// `neutral`/`skipped`).
    Success,
    /// At least one context failed.
    Failure,
    /// The payload could not be interpreted (unrecognized
    /// state/conclusion, or an envelope claiming checks that were
    /// not seen). Fail-closed: admission defers and the next poll
    /// re-evaluates. Distinct from `Pending` — genuine running
    /// checks admit, ambiguous reads do not.
    Unknown,
}

/// Combined-status wire payload (`GET …/commits/{ref}/status`).
/// All-optional: GitHub adds fields benignly.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub struct CombinedStatus {
    pub state: Option<String>,
    pub total_count: Option<u64>,
}

/// App identity of a check-run row (the wire `app` object; only
/// `id`/`slug` are decoded — GitHub adds fields benignly).
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub struct CheckRunApp {
    pub id: Option<u64>,
    pub slug: Option<String>,
}

/// One check-run row from `GET …/commits/{ref}/check-runs`.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub struct CheckRun {
    pub id: Option<u64>,
    pub status: Option<String>,
    pub conclusion: Option<String>,
    pub name: Option<String>,
    pub app: Option<CheckRunApp>,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
}

/// Slug of Caduceus's own GitHub App. One App serves every
/// installation, so slug-filtering excludes own runs from all
/// installations by construction; no installation id is ever
/// persisted for this.
pub const OWN_CHECK_APP_SLUG: &str = "caduceus-review";

/// `name` of the check run the lane creates (spec create
/// contract; the same string required-check rulesets key on).
pub const OWN_CHECK_NAME: &str = "caduceus-review";

/// True when *run* is one of Caduceus's own check runs. The
/// conjunct is load-bearing: own-App/other-name and
/// other-App/own-name runs count normally. Missing `name`/`app`
/// fails closed (not own).
fn is_own_check_run(run: &CheckRun) -> bool {
    run.name.as_deref() == Some(OWN_CHECK_NAME)
        && run
            .app
            .as_ref()
            .and_then(|a| a.slug.as_deref())
            .is_some_and(|s| s.eq_ignore_ascii_case(OWN_CHECK_APP_SLUG))
}

/// True when *candidate* is a later attempt of the same named check
/// than *incumbent*. Ids are allocated monotonically, so a shared id
/// pair decides first (timestamps are second-granular and can tie
/// across a fast rerun); a shared timestamp pair decides next. With
/// no field both sides carry, the caller's fold order decides —
/// later in the collected order wins — keeping the outcome
/// deterministic for id-less payloads.
fn is_later_attempt(candidate: &CheckRun, incumbent: &CheckRun) -> bool {
    if let (Some(candidate_id), Some(incumbent_id)) = (candidate.id, incumbent.id) {
        if candidate_id != incumbent_id {
            return candidate_id > incumbent_id;
        }
    }
    if let (Some(candidate_at), Some(incumbent_at)) = (candidate.started_at, incumbent.started_at) {
        if candidate_at != incumbent_at {
            return candidate_at > incumbent_at;
        }
    }
    if let (Some(candidate_at), Some(incumbent_at)) =
        (candidate.completed_at, incumbent.completed_at)
    {
        if candidate_at != incumbent_at {
            return candidate_at > incumbent_at;
        }
    }
    true
}

/// Dedupe identity of a run's publishing App. Runs that cannot
/// be attributed to an App (`NoApp`) only supersede each other:
/// an identified App's run must never collapse with an
/// unattributed one or with another App's, because same-named
/// checks from different Apps are independent verdicts and
/// collapsing across Apps would let one App's success mask
/// another's failure.
#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum AppKey {
    NoApp,
    AppId(u64),
    AppSlug(String),
}

fn app_key(run: &CheckRun) -> AppKey {
    let Some(app) = run.app.as_ref() else {
        return AppKey::NoApp;
    };
    if let Some(id) = app.id {
        return AppKey::AppId(id);
    }
    match app.slug.as_deref() {
        Some(slug) if !slug.is_empty() => AppKey::AppSlug(slug.to_ascii_lowercase()),
        _ => AppKey::NoApp,
    }
}

/// Latest attempt per (publishing App, non-empty name); unnamed
/// runs pass through untouched (no identity exists to supersede
/// on, so collapsing them would drop independent sibling
/// verdicts), and runs from different Apps are never collapsed
/// together. Callers exclude own runs first so an own run can
/// never suppress a same-named foreign run.
fn dedupe_latest_attempts<'a>(runs: impl Iterator<Item = &'a CheckRun>) -> Vec<&'a CheckRun> {
    let mut named: BTreeMap<(AppKey, &str), &CheckRun> = BTreeMap::new();
    let mut effective: Vec<&CheckRun> = Vec::new();
    for run in runs {
        let Some(name) = run.name.as_deref().filter(|n| !n.trim().is_empty()) else {
            effective.push(run);
            continue;
        };
        let key = (app_key(run), name);
        match named.get(&key) {
            Some(incumbent) if !is_later_attempt(run, incumbent) => {}
            _ => {
                named.insert(key, run);
            }
        }
    }
    effective.extend(named.into_values());
    effective
}

/// Check-runs list envelope.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub struct CheckRunsPage {
    pub total_count: Option<u64>,
    #[serde(default)]
    pub check_runs: Vec<CheckRun>,
}

/// True when `sha` is a single hex path segment of 1..=64 characters
/// (GitHub still uses SHA-1; SHA-256 commits are 64 hex).
pub fn is_safe_commit_sha(sha: &str) -> bool {
    let len = sha.len();
    (1..=64).contains(&len) && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Pure rollup of already-fetched, well-formed payloads.
///
/// Own check runs (see [`is_own_check_run`]) are excluded before
/// dedupe and classification: the lane's own advisory run must
/// never gate admission of the head it reviews. The envelope
/// guard still keys on the raw collected set, while the `Absent`
/// tail keys on the effective (non-own, deduped) set.
///
/// Callers that decode from the wire must reject unrecognized
/// conclusions before invoking this (see [`fetch_ci_rollup`]).
/// Unrecognized inputs are treated as [`CiRollup::Unknown`] so a
/// mis-wired caller still does not admit, while genuinely
/// running checks stay [`CiRollup::Pending`].
pub fn rollup(combined: &CombinedStatus, checks: &CheckRunsPage) -> CiRollup {
    let status_count = combined.total_count.unwrap_or(0);
    let status_state = combined.state.as_deref().unwrap_or("");
    let check_count = checks.total_count.unwrap_or(0);

    let mut failure = false;
    let mut transient = false;
    let mut pending = false;
    let mut unknown = false;
    let mut successish = false;

    if status_count > 0 {
        match status_state {
            "failure" | "error" => failure = true,
            "pending" => pending = true,
            "success" => successish = true,
            // Unrecognized → do not admit.
            _ => unknown = true,
        }
    }

    let effective = dedupe_latest_attempts(
        checks
            .check_runs
            .iter()
            .filter(|run| !is_own_check_run(run)),
    );
    let non_own_runs = effective.len();
    for run in effective {
        match classify_check_run(run) {
            CheckVerdict::HardFailure => failure = true,
            CheckVerdict::TransientFailure => transient = true,
            CheckVerdict::Pending => pending = true,
            CheckVerdict::Successish => successish = true,
            // Fail-closed default for the pure function; the fetch
            // layer surfaces unrecognized as Retryable and never
            // reaches rollup with them.
            CheckVerdict::Unrecognized => unknown = true,
        }
    }
    if checks.check_runs.is_empty() && check_count > 0 {
        // Envelope claims checks we did not see — do not admit.
        unknown = true;
    }

    if failure {
        return CiRollup::Failure;
    }
    if unknown {
        return CiRollup::Unknown;
    }
    if pending {
        return CiRollup::Pending;
    }
    if transient {
        // Only cancelled/stale attempts: transient by definition
        // (superseded by a rerun), never a durable red verdict.
        // Reads as pending so the gate admits and the rerun, when
        // it lands, is observed fresh.
        return CiRollup::Pending;
    }
    if successish {
        return CiRollup::Success;
    }
    if status_count == 0 && non_own_runs == 0 {
        return CiRollup::Absent;
    }
    // Defensive: every non-empty input path sets a flag above.
    // Never admit from this arm.
    CiRollup::Unknown
}

/// Single check-run classifier shared by the pure rollup and the
/// fetch-layer unrecognized gate (review).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CheckVerdict {
    /// Genuine failure: `failure` / `timed_out` / `startup_failure`.
    HardFailure,
    /// `cancelled` / `stale`: the attempt was superseded, not red.
    /// Transient — must never drive a durable CI rejection.
    TransientFailure,
    Pending,
    Successish,
    Unrecognized,
}

fn classify_check_run(run: &CheckRun) -> CheckVerdict {
    let status = run.status.as_deref().unwrap_or("");
    if status != "completed" {
        // Known in-flight statuses stay Pending. Null, empty, and
        // garbage classify Unknown so require_ci_pass defers.
        return match status {
            "queued" | "in_progress" | "waiting" | "requested" | "pending" => CheckVerdict::Pending,
            _ => CheckVerdict::Unrecognized,
        };
    }
    match run.conclusion.as_deref() {
        Some("failure" | "timed_out" | "startup_failure") => CheckVerdict::HardFailure,
        Some("cancelled" | "stale") => CheckVerdict::TransientFailure,
        Some("action_required") => CheckVerdict::Pending,
        Some("success" | "neutral" | "skipped") => CheckVerdict::Successish,
        Some(_) | None => CheckVerdict::Unrecognized,
    }
}

/// Outcome of a CI lookup that should not admit and should not
/// record a durable failure — retry next poll.
#[derive(Debug)]
pub enum CiLookupError {
    /// Per-row: 404, 5xx, truncated pages, unreadable conclusion.
    Retryable(String),
    /// Step-level: rate limit.
    RateLimited(CaduceusError),
    /// Step-level: 401 / 403 (token scope or secondary rate limit).
    Auth(CaduceusError),
}

/// Fetch and roll up CI for `head_sha` on `owner/repo`.
///
/// Returns [`Ok`] with the rollup, or [`Err`] classifying
/// retryable vs step-level failures. Never admits on error.
pub async fn fetch_ci_rollup(
    client: &Client,
    owner: &str,
    repo: &str,
    head_sha: &str,
) -> Result<CiRollup, CiLookupError> {
    if !is_safe_commit_sha(head_sha) {
        return Err(CiLookupError::Retryable(format!(
            "CI gate: head SHA is not a safe hex path segment ({head_sha})"
        )));
    }

    let combined = fetch_combined_status(client, owner, repo, head_sha).await?;
    let status_count = combined.total_count.unwrap_or(0);
    let status_state = combined.state.as_deref().unwrap_or("");
    if status_count > 0 && matches!(status_state, "failure" | "error") {
        // Failure wins; skip the check-runs GET.
        return Ok(CiRollup::Failure);
    }
    if status_count > 0 && !matches!(status_state, "pending" | "success" | "failure" | "error") {
        return Err(CiLookupError::Retryable(format!(
            "CI gate: unrecognized combined status state '{status_state}'"
        )));
    }

    let checks = fetch_check_runs(client, owner, repo, head_sha).await?;
    // Single classifier pass over the effective set (own runs
    // excluded, superseded attempts deduped away): unrecognized
    // completed conclusions become Retryable and never reach
    // rollup (so they are not durable-skipped as pending/failure),
    // while a superseded attempt's conclusion cannot wedge the SHA.
    for run in dedupe_latest_attempts(
        checks
            .check_runs
            .iter()
            .filter(|run| !is_own_check_run(run)),
    ) {
        if classify_check_run(run) == CheckVerdict::Unrecognized {
            let detail = if run.status.as_deref() != Some("completed") {
                format!(
                    "unrecognized check-run status '{}'",
                    run.status.as_deref().unwrap_or("")
                )
            } else {
                match run.conclusion.as_deref() {
                    Some(other) => format!("unrecognized check-run conclusion '{other}'"),
                    None => "completed check-run with null conclusion".to_string(),
                }
            };
            return Err(CiLookupError::Retryable(format!("CI gate: {detail}")));
        }
    }

    Ok(rollup(&combined, &checks))
}

async fn fetch_combined_status(
    client: &Client,
    owner: &str,
    repo: &str,
    head_sha: &str,
) -> Result<CombinedStatus, CiLookupError> {
    let path = format!("/repos/{owner}/{repo}/commits/{head_sha}/status");
    let response = get_ci(client, &path).await?;
    serde_json::from_slice(&response.body).map_err(|err| {
        CiLookupError::Retryable(format!(
            "CI gate: combined status JSON parse for {owner}/{repo}@{head_sha}: {err}"
        ))
    })
}

async fn fetch_check_runs(
    client: &Client,
    owner: &str,
    repo: &str,
    head_sha: &str,
) -> Result<CheckRunsPage, CiLookupError> {
    let initial_path = format!(
        "/repos/{owner}/{repo}/commits/{head_sha}/check-runs?filter=latest&per_page={CHECK_RUNS_PER_PAGE}"
    );
    let mut next: Option<Url> = Some(client.base_url().clone().join(&initial_path).map_err(
        |err| {
            CiLookupError::Retryable(format!(
                "CI gate: cannot join {initial_path} onto api_base: {err}"
            ))
        },
    )?);
    // Fallback identity for pagination: numeric
    // `/repositories/{id}/…` Link URLs name no owner/repo.
    let hint = crate::review::RepositoryId::pagination_hint(owner, repo);
    let mut collected = CheckRunsPage::default();
    let mut pages = 0usize;
    let mut visited = std::collections::HashSet::new();
    while let Some(url) = next.take() {
        crate::github::link_header::remember_page_url(
            &mut visited,
            &url,
            &format!("CI gate: check-runs for {owner}/{repo}@{head_sha}"),
        )
        .map_err(|err| CiLookupError::Retryable(format!("{err}")))?;
        pages += 1;
        let response = get_ci_url(client, &url, hint.as_ref()).await?;
        let page: CheckRunsPage = serde_json::from_slice(&response.body).map_err(|err| {
            CiLookupError::Retryable(format!(
                "CI gate: check-runs JSON parse for {owner}/{repo}@{head_sha} page {pages}: {err}"
            ))
        })?;
        if pages == 1 {
            collected.total_count = page.total_count;
        }
        collected.check_runs.extend(page.check_runs);
        next = parse_next_link(client.base_url(), &response)
            .map_err(|err| CiLookupError::Retryable(format!("CI gate: {err}")))?;
        if next.is_some() && pages >= MAX_PAGES_PER_ENDPOINT {
            return Err(CiLookupError::Retryable(format!(
                "CI gate: check-runs for {owner}/{repo}@{head_sha} truncated at page cap"
            )));
        }
    }
    // Completeness is Link / page-cap termination only. Do not
    // compare `total_count` to the collected array: with
    // `filter=latest`, GitHub's total can include superseded runs
    // and would permanently Retryable-wedge green heads.
    Ok(collected)
}

async fn get_ci(client: &Client, path: &str) -> Result<Response, CiLookupError> {
    match client.get(path, ACCEPT_VALUE).await {
        Ok(response) => observe_rate_limit(&response).map(|()| response),
        Err(err) => map_transport_err(err),
    }
}

async fn get_ci_url(
    client: &Client,
    url: &Url,
    hint: Option<&crate::review::RepositoryId>,
) -> Result<Response, CiLookupError> {
    match client.get_url_with_identity(url, ACCEPT_VALUE, hint).await {
        Ok(response) => observe_rate_limit(&response).map(|()| response),
        Err(err) => map_transport_err(err),
    }
}

fn observe_rate_limit(response: &Response) -> Result<(), CiLookupError> {
    // Successful 200/304 pages parse even when they report
    // `x-ratelimit-remaining: 0`. Real exhaustion surfaces as the
    // transport's typed 403/429 error.
    if !matches!(response.status, 200 | 304) {
        return Err(map_http_status(response.status, &response.body));
    }
    Ok(())
}

fn map_transport_err(err: CaduceusError) -> Result<Response, CiLookupError> {
    match err {
        CaduceusError::RateLimited { .. } => Err(CiLookupError::RateLimited(err)),
        CaduceusError::GitHubApi {
            status: 401 | 403, ..
        } => Err(CiLookupError::Auth(err)),
        CaduceusError::GitHubApi { status, message } => Err(CiLookupError::Retryable(format!(
            "CI gate: GitHub API {status}: {message}"
        ))),
        other => Err(CiLookupError::Retryable(format!("CI gate: {other}"))),
    }
}

fn map_http_status(status: u16, body: &[u8]) -> CiLookupError {
    let message = String::from_utf8_lossy(body).into_owned();
    match status {
        401 | 403 => CiLookupError::Auth(CaduceusError::GitHubApi { status, message }),
        429 => CiLookupError::RateLimited(CaduceusError::RateLimited {
            reset_at: 60,
            remaining: 0,
            limit: None,
        }),
        _ => CiLookupError::Retryable(format!("CI gate: HTTP {status}: {message}")),
    }
}
