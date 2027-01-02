//! Poll GitHub for PR merge status.
//!
//! Uses `GET /repos/{owner}/{repo}/pulls/{number}`. Checks the
//! `merged` boolean and `state` field. Never calls the merge API.

use crate::github::client::Client;
use crate::infra::error::{CaduceusError, CaduceusResult};

// Accept participates in the cache key. All PR detail readers share one representation.
pub const MERGE_DETECT_ACCEPT: &str = crate::github::ACCEPT_VALUE;
pub const MERGE_WATCH_ACCEPT: &str = crate::github::ACCEPT_VALUE;

/// Outcome of polling a PR's merge status.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MergeStatus {
    /// The PR was merged. Carries the merge commit SHA.
    Merged { merge_commit_sha: String },
    /// The PR was closed without being merged.
    ClosedWithoutMerge,
    /// The PR is still open.
    StillOpen,
    /// The PR does not exist (404 or invalid response).
    NotFound,
}

/// Combined merge and head-fork classification from one PR detail GET.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrLifecyclePoll {
    pub merge_status: MergeStatus,
    pub head_fork_status: PrHeadForkStatus,
}

fn parse_merge_status(body: &serde_json::Value) -> CaduceusResult<MergeStatus> {
    let merged = body.get("merged").and_then(|m| m.as_bool());
    let state = body.get("state").and_then(|s| s.as_str());

    match (merged, state) {
        (Some(true), _) => {
            let sha = body
                .get("merge_commit_sha")
                .and_then(|s| s.as_str())
                .unwrap_or("")
                .to_string();
            Ok(MergeStatus::Merged {
                merge_commit_sha: sha,
            })
        }
        (Some(false), Some("closed")) => Ok(MergeStatus::ClosedWithoutMerge),
        (Some(false), Some("open")) => Ok(MergeStatus::StillOpen),
        _ => Err(CaduceusError::Other(format!(
            "unrecognised PR merge payload: merged={merged:?} state={state:?}"
        ))),
    }
}

fn parse_head_fork_status(body: &serde_json::Value) -> PrHeadForkStatus {
    let head_repo = body.get("head").and_then(|h| h.get("repo"));
    let head_full = match head_repo {
        None | Some(serde_json::Value::Null) => return PrHeadForkStatus::HeadRepoMissing,
        Some(repo_obj) => match repo_obj.get("full_name").and_then(|f| f.as_str()) {
            Some(full) => full,
            None => return PrHeadForkStatus::HeadRepoMissing,
        },
    };
    let base_full = body
        .get("base")
        .and_then(|b| b.get("repo"))
        .and_then(|r| r.get("full_name"))
        .and_then(|f| f.as_str());
    match base_full {
        Some(base) if base.eq_ignore_ascii_case(head_full) => PrHeadForkStatus::SameRepo,
        Some(_) => PrHeadForkStatus::Fork,
        None => PrHeadForkStatus::Unknown,
    }
}

/// Poll `GET /repos/{owner}/{repo}/pulls/{pr_number}` once for merge and fork status.
///
/// Maps HTTP 404 to `NotFound` with `Unknown` fork posture; accepts 200 and 304 ETag replays.
pub async fn poll_pr_lifecycle(
    client: &Client,
    owner: &str,
    repo: &str,
    pr_number: u64,
) -> CaduceusResult<PrLifecyclePoll> {
    let path = format!("/repos/{owner}/{repo}/pulls/{pr_number}");
    let resp = match client.get(&path, MERGE_DETECT_ACCEPT).await {
        Ok(resp) => resp,
        Err(CaduceusError::GitHubApi { status: 404, .. }) => {
            return Ok(PrLifecyclePoll {
                merge_status: MergeStatus::NotFound,
                head_fork_status: PrHeadForkStatus::Unknown,
            });
        }
        Err(err) => return Err(err),
    };
    // 304 replays the ETag-cached body byte-for-byte, so parse it like 200.
    if !matches!(resp.status, 200 | 304) {
        return Err(CaduceusError::GitHubApi {
            status: resp.status,
            message: format!("poll pull request failed: {}", resp.status),
        });
    }
    let body: serde_json::Value = serde_json::from_slice(&resp.body)
        .map_err(|err| CaduceusError::Other(format!("malformed PR response: {err}")))?;
    Ok(PrLifecyclePoll {
        merge_status: parse_merge_status(&body)?,
        head_fork_status: parse_head_fork_status(&body),
    })
}

/// Poll the GitHub API for a pull request's merge status.
///
/// Uses `GET /repos/{owner}/{repo}/pulls/{number}`. The
/// response body contains `merged: bool` and `state: String`
/// fields. This function never calls the merge API.
pub async fn poll_pr_merge_status(
    client: &Client,
    owner: &str,
    repo: &str,
    pr_number: u64,
) -> CaduceusResult<MergeStatus> {
    poll_pr_merge_status_with_accept(client, owner, repo, pr_number, MERGE_DETECT_ACCEPT).await
}

pub async fn poll_pr_merge_status_with_accept(
    client: &Client,
    owner: &str,
    repo: &str,
    pr_number: u64,
    accept: &str,
) -> CaduceusResult<MergeStatus> {
    let path = format!("/repos/{owner}/{repo}/pulls/{pr_number}");
    let resp = match client.get(&path, accept).await {
        Ok(resp) => resp,
        // The transport surfaces a 404 as a typed error, not an
        // `Ok` response: map it to the gone-state B input (
        // — PR deleted; quiet skip, never recreate).
        Err(CaduceusError::GitHubApi { status: 404, .. }) => return Ok(MergeStatus::NotFound),
        Err(err) => return Err(err),
    };

    // A 304 is the ETag-cached GET path replaying the cached
    // representation: the client guarantees `body` is the last
    // cached body (byte-identical to the 200 that stored the ETag),
    // and GitHub mints a fresh ETag on any state change, so a 304
    // proves the cached body is current. Parse it like a 200 instead
    // of failing the poll (the finalizer treated this as
    // a publish failure and the sticky comment never posted).
    if !matches!(resp.status, 200 | 304) {
        return Err(CaduceusError::GitHubApi {
            status: resp.status,
            message: format!("poll pull request failed: {}", resp.status),
        });
    }

    let body: serde_json::Value = serde_json::from_slice(&resp.body)
        .map_err(|err| CaduceusError::Other(format!("malformed PR response: {err}")))?;

    parse_merge_status(&body)
}

/// Fork posture of a PR head, for the check-lane gate. Fail-closed
/// for creation: only a proven same-repo head permits check
/// creation on the base repo (fork-head SHA create stays
/// gated); sticky publication is unaffected either way.
/// A failed poll reads [`Unknown`](Self::Unknown), never `Fork`:
/// the caller defers with retry debt instead of settling the row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrHeadForkStatus {
    /// `head.repo.full_name` equals `base.repo.full_name`
    /// (case-insensitive).
    SameRepo,
    /// Head and base repos proven to differ.
    Fork,
    /// `head.repo` null/absent (deleted fork): no create identity.
    HeadRepoMissing,
    /// The poll itself failed (transport, non-200/304, parse):
    /// posture unproven — defer, do not settle.
    Unknown,
}

/// Poll `GET /repos/{owner}/{repo}/pulls/{n}` for the head/base
/// repo identity. Total by design: every transport, status, or
/// parse failure reads as [`PrHeadForkStatus::Unknown`] so a
/// transient fault defers the lane row instead of settling it as
/// a proven fork. Fail-closed for creation either way (only
/// `SameRepo` permits a POST), never for sticky publication.
pub async fn poll_pr_head_fork_status(
    client: &Client,
    owner: &str,
    repo: &str,
    pr_number: u64,
) -> PrHeadForkStatus {
    let path = format!("/repos/{owner}/{repo}/pulls/{pr_number}");
    let resp = match client.get(&path, MERGE_DETECT_ACCEPT).await {
        Ok(resp) => resp,
        Err(_) => return PrHeadForkStatus::Unknown,
    };
    // 304 replays the ETag-cached body (see the merge poll above).
    if !matches!(resp.status, 200 | 304) {
        return PrHeadForkStatus::Unknown;
    }
    let body: serde_json::Value = match serde_json::from_slice(&resp.body) {
        Ok(body) => body,
        Err(_) => return PrHeadForkStatus::Unknown,
    };
    parse_head_fork_status(&body)
}
