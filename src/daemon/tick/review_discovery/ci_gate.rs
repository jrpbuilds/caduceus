//! CI gate for eligible heads (shared by the admit arms).

use tracing::warn;

use crate::github::ci_status::{fetch_ci_rollup, CiLookupError, CiRollup};
use crate::github::Client;
use crate::infra::config::AutoReviewConfig;
use crate::infra::error::CaduceusResult;
use crate::review::RepositoryId;
use crate::state::review::ReviewStore;

use super::events::emit_skipped_ci_failed;
use super::types::ReviewDiscoveryStats;

/// Whether the CI gate lets admission continue.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum CiGateOutcome {
    Admit,
    Skipped,
}

/// Run the CI gate for one eligible head. Shared by
/// `Admit` and `AdmitFork` so the two arms cannot drift. Returns
/// `Err` only for step-level failures (rate limit, 401/403).
///
/// Semantics with `require_ci_pass`: the gate holds back only
/// heads whose CI is already known-red (durable rejection).
/// Genuinely pending CI admits immediately — waiting for a green
/// observation loses fast-merged PRs entirely (the ready+green
/// window can be narrower than one poll), and a review of a
/// head whose CI later fails still publishes useful findings
/// (`cancel_if_merged` suppression is unaffected). Ambiguous
/// rollups (`CiRollup::Unknown`: unrecognized states/conclusions,
/// envelopes claiming unseen checks) stay fail-closed — defer
/// admission and re-evaluate next poll, like a Retryable lookup.
///
/// `ci_recheck` marks a head already carrying a durable CI
/// rejection: a non-Failure rollup clears the record before
/// admitting (check runs mutate on rerun — a SHA-keyed rejection
/// must not outlive the red that caused it, #874), while a
/// still-Failure rollup skips without re-recording.
#[allow(clippy::too_many_arguments)]
pub(super) async fn apply_ci_gate(
    client: &Client,
    review_store: &ReviewStore,
    ar: &AutoReviewConfig,
    owner: &str,
    name: &str,
    repo: &str,
    pr_number: u64,
    head_sha: &str,
    ci_recheck: bool,
    stats: &mut ReviewDiscoveryStats,
) -> CaduceusResult<CiGateOutcome> {
    if !ar.require_ci_pass {
        return Ok(CiGateOutcome::Admit);
    }
    match fetch_ci_rollup(client, owner, name, head_sha).await {
        Ok(CiRollup::Absent | CiRollup::Success | CiRollup::Pending) => {
            if ci_recheck {
                let repository = RepositoryId {
                    owner: owner.to_string(),
                    repo: name.to_string(),
                };
                review_store.clear_ci_rejection(&repository, pr_number, head_sha)?;
            }
            Ok(CiGateOutcome::Admit)
        }
        Ok(CiRollup::Unknown) => {
            warn!(
                target: "caduceus",
                repo = repo,
                pr = pr_number,
                head_sha = head_sha,
                "review discovery: CI rollup unknown; skipping target (next poll retries)"
            );
            stats.ci_lookup_failed += 1;
            Ok(CiGateOutcome::Skipped)
        }
        Ok(CiRollup::Failure) => {
            if !ci_recheck {
                let repository = RepositoryId {
                    owner: owner.to_string(),
                    repo: name.to_string(),
                };
                // Persist first, then emit — a store-write failure
                // is step-level and must not look like a durable
                // skip. On recheck the record already exists.
                review_store.record_ci_rejection(&repository, pr_number, head_sha)?;
            }
            emit_skipped_ci_failed(repo, pr_number, head_sha);
            stats.skipped_ci_failed += 1;
            Ok(CiGateOutcome::Skipped)
        }
        Err(CiLookupError::Retryable(msg)) => {
            warn!(
                target: "caduceus",
                error = %msg,
                repo = repo,
                pr = pr_number,
                "review discovery: CI lookup failed; skipping target (next poll retries)"
            );
            stats.ci_lookup_failed += 1;
            Ok(CiGateOutcome::Skipped)
        }
        Err(CiLookupError::RateLimited(err) | CiLookupError::Auth(err)) => {
            warn!(
                target: "caduceus",
                error = %err,
                repo = repo,
                pr = pr_number,
                "review discovery: CI gate step-level failure; aborting discovery"
            );
            Err(err)
        }
    }
}
