//! `caduceus review` matchers and guards: repo parsing/matching, display
//! keys, unique-entry lookup, claim-file refusal, and the daemon lock.

use std::path::Path;

use caduceus::error::{CaduceusError, CaduceusResult};
use caduceus::review::RepositoryId;
use caduceus::state::review::{ReviewQueueEntry, ReviewStore};
use caduceus::DaemonLock;

/// Parse the `owner/repo` positional into a [`RepositoryId`]. No case
/// normalisation — matching against store rows is case-insensitive.
pub(super) fn parse_repo(text: &str) -> CaduceusResult<RepositoryId> {
    let (owner, repo) = text.split_once('/').ok_or_else(|| {
        CaduceusError::Config(format!("invalid repository {text:?}: expected owner/repo"))
    })?;
    if owner.is_empty() || repo.is_empty() || repo.contains('/') {
        return Err(CaduceusError::Config(format!(
            "invalid repository {text:?}: expected owner/repo"
        )));
    }
    Ok(RepositoryId {
        owner: owner.to_string(),
        repo: repo.to_string(),
    })
}

pub(super) fn entry_matches_repo(entry: &ReviewQueueEntry, repo: &RepositoryId) -> bool {
    entry
        .target
        .repository
        .owner
        .eq_ignore_ascii_case(&repo.owner)
        && entry
            .target
            .repository
            .repo
            .eq_ignore_ascii_case(&repo.repo)
}

pub(super) fn entry_matches_repo_pr(
    entry: &ReviewQueueEntry,
    repo: &RepositoryId,
    pr: u64,
) -> bool {
    entry.target.pull_request == pr && entry_matches_repo(entry, repo)
}

/// Compact queue-entry display key: `owner/repo#pr@<sha12>` (the repo
/// is rendered in its canonical lowercase form so both backends agree).
pub(super) fn display_key(entry: &ReviewQueueEntry) -> String {
    format!(
        "{}#{}@{}",
        canonical_repo(&entry.target.repository),
        entry.target.pull_request,
        short_sha(&entry.target.head_sha)
    )
}

/// Full canonical queue key (`owner/repo#pr@sha`) used in mutation
/// reports — matches the store map key form after lowercasing.
pub(super) fn review_queue_display_key(entry: &ReviewQueueEntry) -> String {
    format!(
        "{}#{}@{}",
        canonical_repo(&entry.target.repository),
        entry.target.pull_request,
        entry.target.head_sha
    )
}

/// Read-only unique-entry lookup mirroring the store mutation guard.
pub(super) fn find_unique_entry<'a>(
    queue: &'a caduceus::state::review::ReviewQueueState,
    repo: &RepositoryId,
    pr: u64,
    context: &'static str,
) -> CaduceusResult<&'a ReviewQueueEntry> {
    let matching: Vec<&ReviewQueueEntry> = queue
        .entries
        .values()
        .filter(|entry| entry_matches_repo_pr(entry, repo, pr))
        .collect();
    match matching.as_slice() {
        [] => Err(CaduceusError::Queue {
            context,
            stderr: format!("no entry for {}#{pr}", canonical_repo(repo)),
        }),
        [entry] => Ok(*entry),
        many => Err(CaduceusError::Queue {
            context,
            stderr: format!(
                "ambiguous {context} for {}#{pr}: {} queue entries ({}); remove extras or wait for a single terminal entry",
                canonical_repo(repo),
                many.len(),
                many.iter()
                    .map(|e| review_queue_display_key(e))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }),
    }
}

pub(super) fn refuse_claim_for_entry(
    store: &ReviewStore,
    entry: &ReviewQueueEntry,
    context: &'static str,
) -> CaduceusResult<()> {
    let key = caduceus::state::review::review_queue_key(&entry.target);
    let digest = caduceus::state::review::review_claim_digest(&key);
    let claim_path = store.claims_dir().join(format!("{digest}.claim"));
    if claim_path.is_file() {
        return Err(CaduceusError::Queue {
            context,
            stderr: format!(
                "refusing to {context} entry {}: active claim file exists",
                review_queue_display_key(entry)
            ),
        });
    }
    Ok(())
}

pub(super) fn acquire_daemon_lock(
    state_dir: &Path,
    context: &'static str,
) -> CaduceusResult<DaemonLock> {
    match DaemonLock::try_acquire(state_dir)? {
        Some(lock) => Ok(lock),
        None => {
            eprintln!(
                "caduceus: another tick holds {}/daemon.lock; refusing to {context}",
                caduceus::ui::sanitize::neutralize_controls(&state_dir.display().to_string())
            );
            Err(CaduceusError::Queue {
                context,
                stderr: format!("another tick is in progress; refusing to {context}"),
            })
        }
    }
}

/// Canonical lowercase `owner/repo` display form, matching the store's
/// lowercase identity keys and the issue queue CLI's display keys.
pub(super) fn canonical_repo(repository: &RepositoryId) -> String {
    format!(
        "{}/{}",
        repository.owner.to_lowercase(),
        repository.repo.to_lowercase()
    )
}

/// First 12 characters of a SHA, or the whole string when shorter.
/// Char-boundary safe: head SHAs are validated as ≤64-byte non-empty
/// strings at the store layer (hex from git in practice), so a
/// multi-byte value must never panic the CLI.
pub(super) fn short_sha(sha: &str) -> &str {
    if sha.len() > 12 && sha.is_char_boundary(12) {
        &sha[..12]
    } else {
        sha
    }
}
