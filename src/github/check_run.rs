//! GitHub Check Runs client: free functions over
//! the shared transport [`Client`], mirroring `pr.rs`. This module
//! owns wire shape only — no retry, sleep, or persistence lives
//! here; the transport's internal 401-refresh replay is the only
//! retry a caller ever sees. Lifecycle wiring (which conclusion a
//! review outcome maps to, when to create/adopt/complete) is the
//! caller's job: [`CheckConclusion`] values arrive as parameters.
//!
//! The conclusion/error vocabulary is the canonical A1a enums
//! from `crate::review`, re-exported here so wire callers and
//! tests import through this module.

use std::fmt;
use std::time::Duration;

use chrono::{DateTime, Timelike, Utc};
use serde::Deserialize;
use url::Url;

use crate::github::ci_status::is_safe_commit_sha;
use crate::github::link_header::parse_next_link;
use crate::github::poll::MAX_PAGES_PER_ENDPOINT;
use crate::github::{check_voice_or_error, Client, VoiceChannel, ACCEPT_VALUE};
use crate::infra::config::Config;
use crate::infra::error::CaduceusError;

/// Name every Caduceus-created check run carries. Required-check
/// rulesets key on this string; renaming breaks those contracts.
pub const CHECK_RUN_NAME: &str = "caduceus-review";

/// Per-field byte cap for `output.summary` and `output.text`
/// (GitHub's documented 65,535-byte limit; the sticky-comment
/// default of 65,536 is one byte over).
pub const CHECK_OUTPUT_MAX_BYTES: usize = 65_535;

/// Character cap for `output.title` (GitHub's documented limit).
pub const CHECK_TITLE_MAX_CHARS: usize = 255;

/// Check runs requested per list page (GitHub's documented maximum).
const LIST_PER_PAGE: u32 = 100;

/// Server-error message truncation applied when wrapping transport
/// errors, before the A1a persistence cap (4,096 bytes) applies.
const MAX_WRAPPED_MESSAGE_CHARS: usize = 512;

pub use crate::review::{CheckConclusion, CheckLaneErrorClass};

/// Optional UTC timestamps for check-run create/complete requests.
/// Wire values format as `YYYY-MM-DDTHH:MM:SSZ` (subseconds
/// truncated); `None` omits the JSON key rather than sending `null`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CheckRunTimestamps {
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
}

impl CheckRunTimestamps {
    /// Truncate subseconds and drop invalid pairs: `completed_at`
    /// without `started_at`, or `started_at > completed_at`.
    pub fn normalize_pair(self) -> Self {
        let Some(started) = self.started_at.map(trunc_seconds) else {
            return Self::default();
        };
        match self.completed_at.map(trunc_seconds) {
            Some(completed) if completed < started => Self::default(),
            Some(completed) => Self {
                started_at: Some(started),
                completed_at: Some(completed),
            },
            None => Self {
                started_at: Some(started),
                completed_at: None,
            },
        }
    }

    /// Normalize against `now`, also dropping both stamps if either
    /// lies in the future relative to `now`.
    pub fn sanitize(
        started_at: Option<DateTime<Utc>>,
        completed_at: Option<DateTime<Utc>>,
        now: DateTime<Utc>,
    ) -> Self {
        let now = trunc_seconds(now);
        let pair = Self {
            started_at,
            completed_at,
        }
        .normalize_pair();
        if pair.started_at.is_some_and(|s| s > now) || pair.completed_at.is_some_and(|c| c > now) {
            Self::default()
        } else {
            pair
        }
    }

    /// Drop both stamps when an adopted run's existing upstream
    /// `started_at` exceeds `completed_at`, avoiding a 422 on PATCH.
    pub fn for_existing_start(self, existing_started_at: Option<DateTime<Utc>>) -> Self {
        let pair = self.normalize_pair();
        if let (Some(existing), Some(completed)) =
            (existing_started_at.map(trunc_seconds), pair.completed_at)
        {
            if existing > completed {
                return Self::default();
            }
        }
        pair
    }
}

fn trunc_seconds(ts: DateTime<Utc>) -> DateTime<Utc> {
    ts.with_nanosecond(0).unwrap_or(ts)
}

fn format_github_timestamp(ts: DateTime<Utc>) -> String {
    trunc_seconds(ts).format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

/// Payload for completing a run. There is deliberately no
/// `annotations` field — omission by construction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckRunOutput {
    /// 1..=255 chars.
    pub title: String,
    /// 1..=65,535 UTF-8 bytes.
    pub summary: String,
    /// Up to 65,535 UTF-8 bytes when present.
    pub text: Option<String>,
}

/// One check run as decoded from create/list/get responses.
/// All-optional: GitHub adds and nullifies fields benignly.
/// `app_id`/`app_slug` are flattened out of the nested `app`
/// object (`app.id` / `app.slug`).
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(from = "CheckRunDetailWire")]
pub struct CheckRunDetail {
    pub id: Option<u64>,
    pub name: Option<String>,
    pub head_sha: Option<String>,
    pub status: Option<String>,
    pub conclusion: Option<String>,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    pub app_id: Option<u64>,
    pub app_slug: Option<String>,
}

impl CheckRunDetail {
    /// The only trusted-field accessor: every publish path calls
    /// this before returning, so an id-less 2xx response surfaces
    /// as malformed instead of an unpersistable success.
    pub fn require_id(&self) -> Result<u64, CheckClientError> {
        self.id.ok_or_else(|| {
            CheckClientError::MalformedResponse("check-run response missing id".to_string())
        })
    }
}

#[derive(Deserialize)]
struct CheckRunDetailWire {
    id: Option<u64>,
    name: Option<String>,
    head_sha: Option<String>,
    status: Option<String>,
    conclusion: Option<String>,
    started_at: Option<DateTime<Utc>>,
    completed_at: Option<DateTime<Utc>>,
    app: Option<CheckRunAppWire>,
}

#[derive(Deserialize)]
struct CheckRunAppWire {
    id: Option<u64>,
    slug: Option<String>,
}

impl From<CheckRunDetailWire> for CheckRunDetail {
    fn from(wire: CheckRunDetailWire) -> Self {
        Self {
            id: wire.id,
            name: wire.name,
            head_sha: wire.head_sha,
            status: wire.status,
            conclusion: wire.conclusion,
            started_at: wire.started_at,
            completed_at: wire.completed_at,
            app_id: wire.app.as_ref().and_then(|app| app.id),
            app_slug: wire.app.and_then(|app| app.slug),
        }
    }
}

/// List envelope for `GET …/commits/{sha}/check-runs`. Distinct
/// from `ci_status::CheckRunsPage` — the two readers carry
/// different row shapes and are not unified here.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub struct CheckRunsListPage {
    pub total_count: Option<u64>,
    #[serde(default)]
    pub check_runs: Vec<CheckRunDetail>,
}

/// Result of [`create_or_adopt`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CreateOutcome {
    Created(CheckRunDetail),
    Adopted(CheckRunDetail),
}

/// Result of [`list_adopt`]. `Ambiguous` rows are sorted by run id
/// ascending; disposition (supersede extras, adopt newest) is the
/// caller's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AdoptOutcome {
    Adopted(CheckRunDetail),
    Absent,
    Ambiguous(Vec<CheckRunDetail>),
}

/// Client-boundary error. [`CheckClientError::class`] is the total
/// mapping into the A1a lane taxonomy so callers never re-derive a
/// class from status strings; [`CheckClientError::retry_after`]
/// surfaces the server-suggested delay (`Some` only from a typed
/// rate-limit observation).
#[derive(Debug)]
pub enum CheckClientError {
    Transport(CaduceusError),
    Validation(String),
    MalformedResponse(String),
    Ambiguous(Vec<CheckRunDetail>),
}

impl CheckClientError {
    /// Map this error into the A1a check-lane class. Total table:
    /// 401→Unauthorized, 403→Forbidden, 404→NotFound, 422→Validation,
    /// 409/423/429/408/5xx and typed rate limits→Retryable, other
    /// 4xx→Validation, token resolution→Unauthorized, public-voice
    /// rejections→Validation, everything else→Transport.
    pub fn class(&self) -> CheckLaneErrorClass {
        match self {
            CheckClientError::Transport(err) => transport_class(err),
            CheckClientError::Validation(_) => CheckLaneErrorClass::Validation,
            CheckClientError::MalformedResponse(_) => CheckLaneErrorClass::Transport,
            CheckClientError::Ambiguous(_) => CheckLaneErrorClass::Transport,
        }
    }

    /// Server-suggested retry delay, when the transport typed one.
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            CheckClientError::Transport(CaduceusError::RateLimited { reset_at, .. }) => {
                Some(Duration::from_secs(*reset_at))
            }
            _ => None,
        }
    }
}

fn transport_class(err: &CaduceusError) -> CheckLaneErrorClass {
    match err {
        CaduceusError::GitHubApi { status, .. } => match *status {
            401 => CheckLaneErrorClass::Unauthorized,
            403 => CheckLaneErrorClass::Forbidden,
            404 => CheckLaneErrorClass::NotFound,
            422 => CheckLaneErrorClass::Validation,
            // Unreachable through the current transport (429 is
            // typed RateLimited there); kept so the table stays
            // total if a future transport change surfaces it.
            409 | 423 | 429 | 408 | 500..=599 => CheckLaneErrorClass::Retryable,
            400..=499 => CheckLaneErrorClass::Validation,
            _ => CheckLaneErrorClass::Transport,
        },
        CaduceusError::RateLimited { .. } => CheckLaneErrorClass::Retryable,
        CaduceusError::TokenResolution(_) => CheckLaneErrorClass::Unauthorized,
        CaduceusError::Other(message) if message.starts_with("public-voice:") => {
            CheckLaneErrorClass::Validation
        }
        _ => CheckLaneErrorClass::Transport,
    }
}

impl From<CaduceusError> for CheckClientError {
    fn from(err: CaduceusError) -> Self {
        // Bound server-echoed message size at the client boundary;
        // the transport already scrubbed credential values.
        let err = match err {
            CaduceusError::GitHubApi { status, message } => {
                let message = if message.chars().count() > MAX_WRAPPED_MESSAGE_CHARS {
                    message.chars().take(MAX_WRAPPED_MESSAGE_CHARS).collect()
                } else {
                    message
                };
                CaduceusError::GitHubApi { status, message }
            }
            other => other,
        };
        CheckClientError::Transport(err)
    }
}

impl fmt::Display for CheckClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CheckClientError::Transport(err) => write!(f, "check-run transport: {err}"),
            CheckClientError::Validation(message) => {
                write!(f, "check-run validation: {message}")
            }
            CheckClientError::MalformedResponse(message) => {
                write!(f, "check-run malformed response: {message}")
            }
            CheckClientError::Ambiguous(rows) => {
                write!(f, "check-run adopt ambiguous: {} candidates", rows.len())
            }
        }
    }
}

impl std::error::Error for CheckClientError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            CheckClientError::Transport(err) => Some(err),
            _ => None,
        }
    }
}

/// Create an `in_progress` run for *head_sha* with a single POST —
/// no adopt lookup first. Callers that need create-safety (never
/// two live runs for one head) use [`create_or_adopt`] instead;
/// the bare shape exists for compositions that already adopted.
pub async fn create_in_progress(
    client: &Client,
    owner: &str,
    repo: &str,
    head_sha: &str,
    started_at: Option<DateTime<Utc>>,
) -> Result<CheckRunDetail, CheckClientError> {
    if !is_safe_commit_sha(head_sha) {
        return Err(CheckClientError::Validation(format!(
            "head SHA is not a safe hex path segment ({head_sha})"
        )));
    }
    let path = format!("/repos/{owner}/{repo}/check-runs");
    let mut body = serde_json::json!({
        "name": CHECK_RUN_NAME,
        "head_sha": head_sha,
        "status": "in_progress",
    });
    if let Some(started) = started_at {
        body["started_at"] = serde_json::Value::String(format_github_timestamp(started));
    }
    let payload = serde_json::to_vec(&body).map_err(|err| {
        CheckClientError::Validation(format!("serialize check-run create body: {err}"))
    })?;
    let response = client.post(&path, ACCEPT_VALUE, &payload).await?;
    if response.status != 201 {
        return Err(CheckClientError::MalformedResponse(format!(
            "create check run for {owner}/{repo}@{head_sha}: expected 201, got {}",
            response.status
        )));
    }
    let detail = parse_detail(
        &response.body,
        format!("create check run for {owner}/{repo}@{head_sha}"),
    )?;
    detail.require_id()?;
    Ok(detail)
}

/// List-first create: adopt the existing live run for *head_sha*
/// when one exists, otherwise POST a fresh `in_progress` run.
/// [`AdoptOutcome::Ambiguous`] from the lookup surfaces as
/// [`CheckClientError::Ambiguous`] with no POST issued.
pub async fn create_or_adopt(
    client: &Client,
    owner: &str,
    repo: &str,
    head_sha: &str,
    own_app_id: Option<u64>,
    started_at: Option<DateTime<Utc>>,
) -> Result<CreateOutcome, CheckClientError> {
    match list_adopt(client, owner, repo, head_sha, own_app_id).await? {
        AdoptOutcome::Adopted(detail) => Ok(CreateOutcome::Adopted(detail)),
        AdoptOutcome::Absent => {
            let detail = create_in_progress(client, owner, repo, head_sha, started_at).await?;
            Ok(CreateOutcome::Created(detail))
        }
        AdoptOutcome::Ambiguous(rows) => Err(CheckClientError::Ambiguous(rows)),
    }
}

/// Every check run reported for *head_sha* (`filter=all`, all
/// pages). Successful pages parse even when they report
/// `x-ratelimit-remaining: 0` (GitHub sends that on the final
/// successful response); only transport-level 403/429 responses
/// surface the typed rate-limit error. Exceeding
/// [`MAX_PAGES_PER_ENDPOINT`] is an error naming the cap, never
/// silent truncation.
pub async fn list_check_runs_for_head(
    client: &Client,
    owner: &str,
    repo: &str,
    head_sha: &str,
) -> Result<Vec<CheckRunDetail>, CheckClientError> {
    if !is_safe_commit_sha(head_sha) {
        return Err(CheckClientError::Validation(format!(
            "head SHA is not a safe hex path segment ({head_sha})"
        )));
    }
    let initial_path = format!(
        "/repos/{owner}/{repo}/commits/{head_sha}/check-runs?filter=all&per_page={LIST_PER_PAGE}"
    );
    let mut next: Option<Url> = Some(client.base_url().clone().join(&initial_path).map_err(
        |err| {
            CheckClientError::Transport(CaduceusError::Config(format!(
                "cannot join {initial_path} onto api_base: {err}"
            )))
        },
    )?);
    // Fallback identity for pagination: numeric
    // `/repositories/{id}/…` Link URLs name no owner/repo.
    let hint = crate::review::RepositoryId::pagination_hint(owner, repo);
    let mut collected: Vec<CheckRunDetail> = Vec::new();
    let mut pages = 0usize;
    let mut visited = std::collections::HashSet::new();
    while let Some(url) = next.take() {
        crate::github::link_header::remember_page_url(
            &mut visited,
            &url,
            &format!("check-runs list for {owner}/{repo}@{head_sha}"),
        )
        .map_err(CheckClientError::Transport)?;
        pages += 1;
        let response = client
            .get_url_with_identity(&url, ACCEPT_VALUE, hint.as_ref())
            .await?;
        let page: CheckRunsListPage = serde_json::from_slice(&response.body).map_err(|err| {
            CheckClientError::MalformedResponse(format!(
                "check-runs list for {owner}/{repo}@{head_sha} page {pages}: JSON parse: {err}"
            ))
        })?;
        collected.extend(page.check_runs);
        next =
            parse_next_link(client.base_url(), &response).map_err(CheckClientError::Transport)?;
        if next.is_some() && pages >= MAX_PAGES_PER_ENDPOINT {
            return Err(CheckClientError::Transport(CaduceusError::Other(format!(
                "check-runs list for {owner}/{repo}@{head_sha} truncated at page cap \
                 ({MAX_PAGES_PER_ENDPOINT} pages)"
            ))));
        }
    }
    Ok(collected)
}

/// Find the live run this lane should adopt for *head_sha*, if any.
/// Client-side filter over [`list_check_runs_for_head`]: name is
/// [`CHECK_RUN_NAME`], `head_sha` matches ASCII-case-insensitively,
/// status is `queued` or `in_progress`, and — when *own_app_id* is
/// `Some` — the flattened `app.id` equals it. Zero matches is
/// `Absent` (completed runs included: a completed own run never
/// blocks a fresh create), one is `Adopted`, more is `Ambiguous`
/// sorted by id ascending. A matching row without an `id` is
/// malformed.
pub async fn list_adopt(
    client: &Client,
    owner: &str,
    repo: &str,
    head_sha: &str,
    own_app_id: Option<u64>,
) -> Result<AdoptOutcome, CheckClientError> {
    let rows = list_check_runs_for_head(client, owner, repo, head_sha).await?;
    let mut kept: Vec<CheckRunDetail> = rows
        .into_iter()
        .filter(|run| {
            run.name.as_deref() == Some(CHECK_RUN_NAME)
                && run
                    .head_sha
                    .as_deref()
                    .is_some_and(|sha| sha.eq_ignore_ascii_case(head_sha))
                && matches!(run.status.as_deref(), Some("queued" | "in_progress"))
                && own_app_id.is_none_or(|id| run.app_id == Some(id))
        })
        .collect();
    if kept.iter().any(|run| run.id.is_none()) {
        return Err(CheckClientError::MalformedResponse(format!(
            "adopt candidate for {owner}/{repo}@{head_sha} missing id"
        )));
    }
    kept.sort_by_key(|run| run.id);
    match kept.len() {
        0 => Ok(AdoptOutcome::Absent),
        1 => Ok(AdoptOutcome::Adopted(
            kept.pop().expect("length checked above"),
        )),
        _ => Ok(AdoptOutcome::Ambiguous(kept)),
    }
}

/// Complete *run_id* with *conclusion* and *output*. All
/// validation (title shape, empty summary, public-voice gate,
/// per-field byte caps) runs before any HTTP; a rejection sends
/// zero requests. The response must be exactly 200 with an `id`.
#[allow(clippy::too_many_arguments)]
pub async fn complete_check_run(
    client: &Client,
    cfg: &Config,
    owner: &str,
    repo: &str,
    run_id: u64,
    conclusion: CheckConclusion,
    output: &CheckRunOutput,
    timestamps: CheckRunTimestamps,
) -> Result<CheckRunDetail, CheckClientError> {
    validate_output(cfg, output)?;
    let mut output_json = serde_json::json!({
        "title": output.title,
        "summary": output.summary,
    });
    if let Some(text) = &output.text {
        output_json["text"] = serde_json::Value::String(text.clone());
    }
    let mut body = serde_json::json!({
        "status": "completed",
        "conclusion": conclusion.wire(),
        "output": output_json,
    });
    let normalized = timestamps.normalize_pair();
    if let Some(started) = normalized.started_at {
        body["started_at"] = serde_json::Value::String(format_github_timestamp(started));
    }
    if let Some(completed) = normalized.completed_at {
        body["completed_at"] = serde_json::Value::String(format_github_timestamp(completed));
    }
    let payload = serde_json::to_vec(&body).map_err(|err| {
        CheckClientError::Validation(format!("serialize check-run complete body: {err}"))
    })?;
    let path = format!("/repos/{owner}/{repo}/check-runs/{run_id}");
    let response = client.patch(&path, ACCEPT_VALUE, &payload).await?;
    if response.status != 200 {
        return Err(CheckClientError::MalformedResponse(format!(
            "complete check run {run_id} for {owner}/{repo}: expected 200, got {}",
            response.status
        )));
    }
    let detail = parse_detail(
        &response.body,
        format!("complete check run {run_id} for {owner}/{repo}"),
    )?;
    detail.require_id()?;
    Ok(detail)
}

/// Complete *run_id* as superseded by a newer review. The output
/// template is findings-free and owned here: title `Superseded`,
/// a successor-SHA summary when *successor_head_sha* is `Some`,
/// the orphan-sweep wording when it is `None`. *conclusion* is the
/// caller's parameter.
pub async fn supersede_complete(
    client: &Client,
    cfg: &Config,
    owner: &str,
    repo: &str,
    run_id: u64,
    successor_head_sha: Option<&str>,
    conclusion: CheckConclusion,
) -> Result<CheckRunDetail, CheckClientError> {
    if let Some(sha) = successor_head_sha {
        if !is_safe_commit_sha(sha) {
            return Err(CheckClientError::Validation(format!(
                "successor head SHA is not a safe hex path segment ({sha})"
            )));
        }
    }
    let summary = match successor_head_sha {
        Some(sha) => {
            format!("Superseded by a newer Caduceus review.\nSuccessor head SHA: {sha}")
        }
        None => "Superseded (no successor recorded; orphan sweep or operator action).".to_string(),
    };
    let output = CheckRunOutput {
        title: "Superseded".to_string(),
        summary,
        text: None,
    };
    complete_check_run(
        client,
        cfg,
        owner,
        repo,
        run_id,
        conclusion,
        &output,
        CheckRunTimestamps::default(),
    )
    .await
}

/// Fetch one run by id. A 404 is `Ok(None)` (the run is gone);
/// every other transport error propagates.
///
/// The rerequest endpoint is deliberately not wrapped: the
/// 2026-12-21 spike observed a rerequested completed run stay
/// `completed` with no queued regression (≥9 s window), so
/// poll-watch callers must treat completed-unchanged after a
/// rerequest as the normal outcome.
pub async fn get_check_run(
    client: &Client,
    owner: &str,
    repo: &str,
    run_id: u64,
) -> Result<Option<CheckRunDetail>, CheckClientError> {
    let path = format!("/repos/{owner}/{repo}/check-runs/{run_id}");
    let response = match client.get(&path, ACCEPT_VALUE).await {
        Ok(response) => response,
        Err(CaduceusError::GitHubApi { status: 404, .. }) => return Ok(None),
        Err(err) => return Err(CheckClientError::from(err)),
    };
    let detail = parse_detail(
        &response.body,
        format!("get check run {run_id} for {owner}/{repo}"),
    )?;
    Ok(Some(detail))
}

/// Pre-HTTP validation for complete/supersede, in order: title
/// char count, non-empty summary, then the public-voice gate —
/// forbidden-term scan plus the byte cap (`text.len()`) — on title
/// (byte arm unreachable past the char check; the scan still
/// runs), summary, and text.
fn validate_output(cfg: &Config, output: &CheckRunOutput) -> Result<(), CheckClientError> {
    let title_chars = output.title.chars().count();
    if title_chars == 0 || title_chars > CHECK_TITLE_MAX_CHARS {
        return Err(CheckClientError::Validation(format!(
            "check title must be 1..={CHECK_TITLE_MAX_CHARS} chars, got {title_chars}"
        )));
    }
    if output.summary.is_empty() {
        return Err(CheckClientError::Validation(
            "check summary must not be empty".to_string(),
        ));
    }
    voice_gate(
        &output.title,
        cfg,
        VoiceChannel::Custom(4 * CHECK_TITLE_MAX_CHARS),
    )?;
    voice_gate(
        &output.summary,
        cfg,
        VoiceChannel::Custom(CHECK_OUTPUT_MAX_BYTES),
    )?;
    if let Some(text) = &output.text {
        voice_gate(text, cfg, VoiceChannel::Custom(CHECK_OUTPUT_MAX_BYTES))?;
    }
    Ok(())
}

fn voice_gate(text: &str, cfg: &Config, channel: VoiceChannel) -> Result<(), CheckClientError> {
    check_voice_or_error(text, cfg, channel).map_err(|err| match err {
        CaduceusError::Other(message) => CheckClientError::Validation(message),
        other => CheckClientError::Validation(other.to_string()),
    })
}

fn parse_detail(body: &[u8], context: String) -> Result<CheckRunDetail, CheckClientError> {
    serde_json::from_slice(body)
        .map_err(|err| CheckClientError::MalformedResponse(format!("{context}: JSON parse: {err}")))
}
