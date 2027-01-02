//! Durable CI-failure rejection set for Auto Review.
//!
//! A head SHA that failed the CI gate is recorded so later polls
//! know the head was already seen red. The record is NOT permanent:
//! a SHA's check runs mutate on rerun (`filter=latest`), so a
//! rejected head is re-fetched at the CI gate each poll and its
//! record cleared as soon as the rollup is no longer Failure
//! (mutating on rerun). Rechecks of a still-red head back off on a
//! failure-only schedule; Unknown/Retryable lookups never advance
//! that schedule. This is a sibling of the three review-era files —
//! never written onto `ReviewState.last_reviewed_head_sha` (that
//! field means a review finished and would bump generation on the
//! first real review).

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

use crate::review::RepositoryId;
use crate::state::review::review_state_key;

/// Cap on retained red head SHAs per `(owner, repo, pr)`.
/// Older entries are dropped on insert so the set cannot grow
/// without bound across force-push cycles.
pub const MAX_CI_REJECTIONS_PER_PR: usize = 32;

/// One rejected `(repo, pr, head_sha)` triple.
///
/// JSON v1 rows with only the original four identity fields still
/// parse: the backoff fields default and are omitted when empty.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CiRejection {
    pub repository: RepositoryId,
    pub pull_request: u64,
    pub head_sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_rejected_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_checked_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub recheck_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_recheck_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_updated_at: Option<DateTime<Utc>>,
}

/// Versioned `review_ci_rejections.json` envelope.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CiRejectionFile {
    pub version: u32,
    pub rejections: Vec<CiRejection>,
}

/// Delay after a still-red recheck, keyed by the post-increment count.
pub fn ci_recheck_delay(recheck_count: u32) -> Duration {
    match recheck_count {
        0 => Duration::minutes(2),
        1 => Duration::minutes(5),
        2 => Duration::minutes(15),
        _ => Duration::minutes(30),
    }
}

impl CiRejection {
    /// True when a recorded `next_recheck_at` is still in the future.
    /// Legacy rows with `None` stay immediately eligible.
    pub fn backoff_active(&self, now: DateTime<Utc>) -> bool {
        self.next_recheck_at.is_some_and(|at| at > now)
    }

    pub fn backoff_active_for(
        &self,
        now: DateTime<Utc>,
        observed_pr_updated_at: Option<DateTime<Utc>>,
    ) -> bool {
        if !self.backoff_active(now) {
            return false;
        }
        if let Some(observed) = observed_pr_updated_at {
            if let Some(previous) = self.pr_updated_at.or(self.last_checked_at) {
                if observed > previous {
                    return false;
                }
            }
        }
        true
    }
}

impl CiRejectionFile {
    pub fn empty() -> Self {
        Self {
            version: crate::state::review::REVIEW_CI_REJECTIONS_FILE_VERSION,
            rejections: Vec::new(),
        }
    }

    /// Head SHAs recorded as CI-failed for one `(repo, pr)`.
    pub fn head_shas_for(&self, repository: &RepositoryId, pull_request: u64) -> BTreeSet<String> {
        let want = review_state_key(repository, pull_request);
        self.rejections
            .iter()
            .filter(|r| review_state_key(&r.repository, r.pull_request) == want)
            .map(|r| r.head_sha.clone())
            .collect()
    }

    /// Lookup one `(repo, pr, head_sha)` record.
    pub fn get(
        &self,
        repository: &RepositoryId,
        pull_request: u64,
        head_sha: &str,
    ) -> Option<&CiRejection> {
        self.rejections.iter().find(|r| {
            r.pull_request == pull_request
                && r.head_sha == head_sha
                && r.repository.owner.eq_ignore_ascii_case(&repository.owner)
                && r.repository.repo.eq_ignore_ascii_case(&repository.repo)
        })
    }

    /// Insert if absent. Caps retained SHAs per `(repo, pr)` at
    /// [`MAX_CI_REJECTIONS_PER_PR`], dropping the oldest for that
    /// key when the cap would be exceeded.
    pub fn insert(&mut self, rejection: CiRejection) {
        if self
            .rejections
            .iter()
            .any(|r| same_rejection_key(r, &rejection))
        {
            return;
        }
        self.push_capped(rejection);
    }

    /// Record a CI Failure for `(repo, pr, head_sha)`.
    ///
    /// First observation stamps `recheck_count = 0` and a 2-minute
    /// backoff. A later Failure on the same key keeps
    /// `first_rejected_at`, increments `recheck_count` (saturating),
    /// and schedules the next recheck from the post-increment count.
    /// Unlike [`Self::insert`], an existing key is updated in place
    /// so re-failures persist.
    pub fn record_failure(&mut self, mut rejection: CiRejection, now: DateTime<Utc>) {
        if let Some(existing) = self
            .rejections
            .iter_mut()
            .find(|r| same_rejection_key(r, &rejection))
        {
            existing.first_rejected_at = existing.first_rejected_at.or(Some(now));
            if let Some(observed) = rejection.pr_updated_at {
                existing.pr_updated_at = Some(
                    existing
                        .pr_updated_at
                        .map_or(observed, |previous| previous.max(observed)),
                );
            }
            existing.last_checked_at = Some(now);
            existing.recheck_count = existing.recheck_count.saturating_add(1);
            existing.next_recheck_at = Some(now + ci_recheck_delay(existing.recheck_count));
            return;
        }
        rejection.first_rejected_at = Some(now);
        rejection.last_checked_at = Some(now);
        rejection.recheck_count = 0;
        rejection.next_recheck_at = Some(now + ci_recheck_delay(0));
        self.push_capped(rejection);
    }

    fn push_capped(&mut self, rejection: CiRejection) {
        let want = review_state_key(&rejection.repository, rejection.pull_request);
        let mut for_pr = 0usize;
        for r in &self.rejections {
            if review_state_key(&r.repository, r.pull_request) == want {
                for_pr += 1;
            }
        }
        while for_pr >= MAX_CI_REJECTIONS_PER_PR {
            if let Some(idx) = self
                .rejections
                .iter()
                .position(|r| review_state_key(&r.repository, r.pull_request) == want)
            {
                self.rejections.remove(idx);
                for_pr -= 1;
            } else {
                break;
            }
        }
        self.rejections.push(rejection);
    }

    /// Remove the `(repo, pr, head_sha)` record if present.
    /// Returns true when an entry was dropped. Matching mirrors
    /// [`Self::insert`]: owner/repo case-insensitively via
    /// `review_state_key`, head SHA exactly.
    pub fn remove(&mut self, repository: &RepositoryId, pull_request: u64, head_sha: &str) -> bool {
        let want = review_state_key(repository, pull_request);
        let before = self.rejections.len();
        self.rejections.retain(|r| {
            !(review_state_key(&r.repository, r.pull_request) == want && r.head_sha == head_sha)
        });
        self.rejections.len() != before
    }

    pub fn prune_for_repo_open_prs(
        &mut self,
        repository: &RepositoryId,
        open_pr_heads: &BTreeMap<u64, Option<String>>,
        allow_prune_missing_prs: bool,
    ) -> usize {
        let before = self.rejections.len();
        self.rejections.retain(|row| {
            let same_repo = row.repository.owner.eq_ignore_ascii_case(&repository.owner)
                && row.repository.repo.eq_ignore_ascii_case(&repository.repo);
            if !same_repo {
                return true;
            }
            match open_pr_heads.get(&row.pull_request) {
                None => !allow_prune_missing_prs,
                Some(Some(head)) => row.head_sha == *head,
                Some(None) => true,
            }
        });
        before - self.rejections.len()
    }

    pub fn prune_expired(&mut self, cutoff: DateTime<Utc>) -> usize {
        let before = self.rejections.len();
        self.rejections.retain(|row| {
            row.last_checked_at
                .or(row.first_rejected_at)
                .is_none_or(|ts| ts >= cutoff)
        });
        before - self.rejections.len()
    }
}

fn same_rejection_key(left: &CiRejection, right: &CiRejection) -> bool {
    left.pull_request == right.pull_request
        && left.head_sha == right.head_sha
        && left
            .repository
            .owner
            .eq_ignore_ascii_case(&right.repository.owner)
        && left
            .repository
            .repo
            .eq_ignore_ascii_case(&right.repository.repo)
}
