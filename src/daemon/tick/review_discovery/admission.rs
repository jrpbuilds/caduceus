//! Admission: mirror fetch + merge-base + atomic enqueue, plus
//! the quarantine fork-admission path.

use crate::infra::error::CaduceusResult;
use crate::repo::fork_quarantine::ForkQuarantine;
use crate::repo::mirror::BareMirror;
use crate::review::{RepositoryId, ReviewTarget};
use crate::state::review::{ReviewEnqueueOutcome, ReviewStore};
use crate::worktree::git_runner::GitRunner;

/// Prepare a full [`ReviewTarget`] for one PR revision: SHA-anchored
/// fetch of head + base into the mirror, then merge-base computation
///. Git errors propagate as per-target (caller logs +
/// continues). Shared by auto-discovery (`admit_target`) and the
/// trusted-comment re-review listener so the mirror
/// fetch + merge-base logic cannot diverge between the two paths.
#[allow(clippy::too_many_arguments)] // fixed 7-arg preparation contract
pub(crate) async fn prepare_review_target(
    runner: &GitRunner,
    mirror: &BareMirror,
    repository: &RepositoryId,
    pull_request: u64,
    head_sha: &str,
    base_sha: &str,
    base_ref: &str,
) -> CaduceusResult<ReviewTarget> {
    // 2. SHA-anchored head fetch (unavailable -> skip, no event;
    //     The skip routing).
    mirror.fetch_sha(runner, head_sha).await?;
    // 3. Base fetch - both objects are then guaranteed present
    //    locally (do NOT rely on the base-branch fetch having
    //    landed the wire's base.sha).
    mirror.fetch_sha(runner, base_sha).await?;
    // 4. Merge base. Unrelated histories fail as
    //    `CaduceusError::Git` -> per-target log-and-skip (caller).
    let merge_base = mirror.merge_base(runner, base_sha, head_sha).await?;
    // 5. Build the full ReviewTarget (merge_base populated; validation
    //    happens inside enqueue_review).
    Ok(ReviewTarget {
        repository: repository.clone(),
        pull_request,
        head_sha: head_sha.to_string(),
        base_sha: base_sha.to_string(),
        base_ref: base_ref.to_string(),
        merge_base,
    })
}

/// One admission: prepare the target, enqueue atomically. Git
/// errors are per-target (caller logs + continues); store-write
/// errors propagate as step-level. Returns `Ok(true)` when the
/// target was inserted, `Ok(false)` when a concurrent admission
/// already held it or the SHAs were unavailable.
#[allow(clippy::too_many_arguments)] // fixed 8-arg admission contract
pub(crate) async fn admit_target(
    runner: &GitRunner,
    mirror: &BareMirror,
    review_store: &ReviewStore,
    repository: &RepositoryId,
    pull_request: u64,
    head_sha: &str,
    base_sha: &str,
    base_ref: &str,
) -> CaduceusResult<bool> {
    let target = prepare_review_target(
        runner,
        mirror,
        repository,
        pull_request,
        head_sha,
        base_sha,
        base_ref,
    )
    .await?;
    // 6. Atomic generation + queue write.
    match review_store.enqueue_review(&target)? {
        ReviewEnqueueOutcome::Inserted => Ok(true),
        ReviewEnqueueOutcome::AlreadyPresent => Ok(false),
    }
}

/// One quarantine-path admission for an ALLOWED fork PR.
/// Analogue of [`admit_target`] with the fork fetch story
/// swapped in: the base objects come from `git clone --bare
/// --no-tags <base_url>` (the TRUSTED origin), the fork head SHA is
/// fetched SHA-anchored from the fork URL into the quarantine clone,
/// and the merge base is computed INSIDE the quarantine — the
/// production mirror is never consulted for fork runs. The
/// enqueued `ReviewTarget` is the same shape, so downstream
/// review-worktree creation reuses the existing code with the
/// quarantine clone as its `BareMirror`.
///
/// Cleanup: on failure here (fetch, merge-base, enqueue), the
/// quarantine clone is removed immediately ONLY when this call
/// created it and no active queue entry holds the target. An
/// adopted clone may be serving an in-flight review (its worktree
/// lives inside it), so deleting it on a sibling admission's
/// failure would destroy the running review's mirror — the
/// per-tick orphan sweep (with its `created_at` grace window) is
/// the crash backstop for adopted clones.
/// Credential scope for a fork fetch: the fork's own owner/repo,
/// parsed from `head_repo` ("owner/repo" — the same identity
/// `resolve_fork_remote` built the fork URL from). Anything that
/// is not exactly two non-empty path segments yields the empty
/// identity — fail-closed under App auth (the credential is
/// denied), seeded broker without (unchanged legacy behaviour).
fn fork_credential_identity(head_repo: &str) -> RepositoryId {
    match head_repo.split_once('/') {
        Some((owner, repo)) if !owner.is_empty() && !repo.is_empty() && !repo.contains('/') => {
            RepositoryId {
                owner: owner.to_string(),
                repo: repo.to_string(),
            }
        }
        _ => RepositoryId {
            owner: String::new(),
            repo: String::new(),
        },
    }
}

/// Prepared quarantine admission: the review target plus the clone
/// handle so a later enqueue failure can still tear down a clone
/// this call created.
pub(crate) struct PreparedForkTarget {
    pub target: ReviewTarget,
    pub quarantine: ForkQuarantine,
    pub adopted: bool,
}

/// Fetch the fork head into quarantine and compute merge-base.
/// Does not enqueue — discovery and the rerun listener share this
/// so fork SHAs never enter the production mirror.
#[allow(clippy::too_many_arguments)] // fixed fork preparation contract
pub(crate) async fn prepare_fork_review_target(
    runner: &GitRunner,
    review_store: &ReviewStore,
    repository: &RepositoryId,
    pull_request: u64,
    head_sha: &str,
    base_sha: &str,
    base_ref: &str,
    head_repo: &str,
    fork_url: &str,
    base_url: &str,
) -> CaduceusResult<PreparedForkTarget> {
    let state_dir = review_store.state_dir().to_path_buf();
    // Adopted vs created decides both the base refresh (an adopted
    // clone predates a possibly-moved base) and error cleanup (an
    // adopted clone may be serving an in-flight review).
    let adopted = ForkQuarantine::clone_exists(
        &state_dir,
        &repository.owner,
        &repository.repo,
        pull_request,
        head_sha,
    );
    let quarantine = ForkQuarantine::create(
        runner,
        &state_dir,
        &repository.owner,
        &repository.repo,
        pull_request,
        head_sha,
        base_sha,
        base_url,
        head_repo,
    )
    .await?;

    // Credential scope for the fork fetch: the fork's
    // own owner/repo, never the base repository's identity.
    let fork_identity = fork_credential_identity(head_repo);
    if let Err(err) = quarantine
        .fetch_fork_sha(runner, fork_url, head_sha, &fork_identity)
        .await
    {
        cleanup_failed_fork_admission(
            runner,
            review_store,
            &quarantine,
            adopted,
            repository,
            pull_request,
            head_sha,
        )
        .await;
        return Err(err);
    }

    // An adopted clone may predate the current base_sha (the base
    // branch moved after it was cloned); refresh it from the
    // trusted base URL before merge-base so missing objects do
    // not fail an otherwise valid admission.
    if adopted {
        if let Err(err) = quarantine
            .fetch_base_sha(runner, base_url, base_sha, repository)
            .await
        {
            cleanup_failed_fork_admission(
                runner,
                review_store,
                &quarantine,
                adopted,
                repository,
                pull_request,
                head_sha,
            )
            .await;
            return Err(err);
        }
    }

    let merge_base = match quarantine.merge_base(runner, base_sha, head_sha).await {
        Ok(mb) => mb,
        Err(err) => {
            cleanup_failed_fork_admission(
                runner,
                review_store,
                &quarantine,
                adopted,
                repository,
                pull_request,
                head_sha,
            )
            .await;
            return Err(err);
        }
    };

    Ok(PreparedForkTarget {
        target: ReviewTarget {
            repository: repository.clone(),
            pull_request,
            head_sha: head_sha.to_string(),
            base_sha: base_sha.to_string(),
            base_ref: base_ref.to_string(),
            merge_base,
        },
        quarantine,
        adopted,
    })
}

#[allow(clippy::too_many_arguments)] // fixed fork admission contract
pub(crate) async fn admit_fork_target(
    runner: &GitRunner,
    review_store: &ReviewStore,
    repository: &RepositoryId,
    pull_request: u64,
    head_sha: &str,
    base_sha: &str,
    base_ref: &str,
    head_repo: &str,
    fork_url: &str,
    base_url: &str,
) -> CaduceusResult<bool> {
    let prepared = prepare_fork_review_target(
        runner,
        review_store,
        repository,
        pull_request,
        head_sha,
        base_sha,
        base_ref,
        head_repo,
        fork_url,
        base_url,
    )
    .await?;

    match review_store.enqueue_review(&prepared.target) {
        Ok(ReviewEnqueueOutcome::Inserted) => Ok(true),
        Ok(ReviewEnqueueOutcome::AlreadyPresent) => {
            // The run may already be claimed/in-flight and still
            // needs the quarantine mirror for its worktree; leave the
            // clone in place (the guard tears it down at terminal
            // status, the orphan sweep is the crash backstop).
            Ok(false)
        }
        Err(err) => {
            cleanup_failed_fork_admission(
                runner,
                review_store,
                &prepared.quarantine,
                prepared.adopted,
                repository,
                pull_request,
                head_sha,
            )
            .await;
            Err(err)
        }
    }
}

/// Error cleanup for fork admission: remove the quarantine clone
/// only when THIS call created it (`adopted == false`) and no
/// active queue entry holds the same target. An adopted clone is
/// never deleted here — a concurrent in-flight review may be
/// running from it. Best-effort; the orphan sweep is the backstop.
#[allow(clippy::too_many_arguments)] // fixed cleanup contract
pub(crate) async fn cleanup_failed_fork_admission(
    runner: &GitRunner,
    review_store: &ReviewStore,
    quarantine: &ForkQuarantine,
    adopted: bool,
    repository: &RepositoryId,
    pull_request: u64,
    head_sha: &str,
) {
    if adopted {
        return;
    }
    // Unreadable queue: cannot prove no active holder, so keep
    // the clone (the sweep reclaims it once the grace passes).
    let held_active = match review_store.review_queue_snapshot() {
        Ok(snapshot) => snapshot.entries.values().any(|entry| {
            entry.phase.is_active()
                && entry.target.repository.owner == repository.owner
                && entry.target.repository.repo == repository.repo
                && entry.target.pull_request == pull_request
                && entry.target.head_sha == head_sha
        }),
        Err(_) => true,
    };
    if held_active {
        return;
    }
    let _ = quarantine.remove(runner).await;
}

#[cfg(test)]
#[path = "../../../../tests/daemon/review_discovery_admission_test.rs"]
mod tests;
