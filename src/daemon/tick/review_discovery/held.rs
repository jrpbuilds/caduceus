//! Held-SHA snapshot reads for the dedup classifier.

use crate::infra::error::CaduceusResult;
use crate::review::RepositoryId;
use crate::state::review::ReviewStore;

use super::types::HeldShas;

/// Read the held SHAs for one `(repo, pr)`: active queue
/// entries' head SHAs + `ReviewState.last_reviewed_head_sha` +
/// terminal queue entries' head SHAs + (when `require_ci_pass`)
/// CI-rejected SHAs. Store-read errors propagate as step-level.
pub(super) fn read_held_shas(
    review_store: &ReviewStore,
    owner: &str,
    name: &str,
    pr_number: u64,
    require_ci_pass: bool,
) -> CaduceusResult<HeldShas> {
    let repository = RepositoryId {
        owner: owner.to_string(),
        repo: name.to_string(),
    };
    let snapshot = review_store.review_queue_snapshot()?;
    let same_pr = |entry: &crate::state::review::ReviewQueueEntry| {
        entry.target.repository.owner == repository.owner
            && entry.target.repository.repo == repository.repo
            && entry.target.pull_request == pr_number
    };
    let active: Vec<String> = snapshot
        .entries
        .values()
        .filter(|entry| entry.phase.is_active() && same_pr(entry))
        .map(|entry| entry.target.head_sha.clone())
        .collect();
    let terminal: Vec<String> = snapshot
        .entries
        .values()
        .filter(|entry| entry.phase.is_terminal() && same_pr(entry))
        .map(|entry| entry.target.head_sha.clone())
        .collect();
    let state = review_store.review_state(&repository, pr_number)?;
    let last_reviewed = state.and_then(|s| s.last_reviewed_head_sha);
    let ci_rejected = if require_ci_pass {
        review_store.ci_rejected_head_shas(&repository, pr_number)?
    } else {
        Vec::new()
    };
    Ok(HeldShas {
        active,
        last_reviewed,
        terminal,
        ci_rejected,
    })
}
