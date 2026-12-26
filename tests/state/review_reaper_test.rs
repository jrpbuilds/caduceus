//! Unit tests for the review-claim stale reaper.
//!
//! `caduceus::state::review::reap_stale_review_claims` is the sibling
//! of the issue-claim reaper: identical liveness rule
//! (`IDENTITY.is_alive` + `process_start_identity` match + age
//! cutoff), identical symlink rejection / `corrupt/` subdir skip /
//! non-`.claim` skip, and malformed/future-stamp quarantine into
//! `review-claims/corrupt/`. The queue revert returns an
//! `InProgress` entry to `Queued` with `next_attempt_at = now` and
//! NEVER touches `attempts` (no retry-budget burn).
//!
//! Covered here: symlink skip, malformed-body quarantine,
//! liveness-rule miss (a live pid is not reaped), and attempt-burn
//! absence. The end-to-end restart assertion lives in
//! `tests/review/crash_recovery_test.rs`.

use caduceus::config::Config;
use caduceus::review::{RepositoryId, ReviewTarget};
use caduceus::state::review::{
    review_claim_digest, review_queue_key, ReviewClaimFileBody, ReviewPhase, ReviewStore,
    REVIEW_CLAIM_FILE_VERSION,
};
use chrono::{Duration, Utc};

#[path = "../fixtures/mod.rs"]
mod fixtures;
use fixtures::tempdir;

const OWNER: &str = "octocat";
const REPO: &str = "hello-world";
const PR: u64 = 42;
const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn target() -> ReviewTarget {
    ReviewTarget {
        repository: RepositoryId {
            owner: OWNER.to_string(),
            repo: REPO.to_string(),
        },
        pull_request: PR,
        head_sha: SHA.to_string(),
        base_sha: "b".repeat(40),
        base_ref: "main".to_string(),
        merge_base: "m".repeat(40),
    }
}

/// Seed an `InProgress` review entry through the real claim path
/// (`enqueue_review` + `acquire_next_review`) and return the claim
/// file path. The claim the store writes carries the LIVE test
/// process's pid/identity and a recent `started_at`.
fn seed_in_progress(dir: &std::path::Path) -> std::path::PathBuf {
    let store = ReviewStore::open(dir).expect("open store");
    store.enqueue_review(&target()).expect("seed entry");
    let claimed = store
        .acquire_next_review("run-1", std::process::id(), Utc::now())
        .expect("acquire succeeds")
        .expect("one eligible entry");
    assert_eq!(claimed.entry.phase, ReviewPhase::InProgress);
    let key = review_queue_key(&target());
    let digest = review_claim_digest(&key);
    dir.join("review-claims").join(format!("{digest}.claim"))
}

/// Overwrite a claim file with a deliberately stale body (dead pid,
/// mismatched identity, `started_at` older than `stale_run_hours`).
fn write_stale_claim(
    dir: &std::path::Path,
    claim_path: &std::path::Path,
    run_id: &str,
    started_at: chrono::DateTime<Utc>,
) {
    let body = ReviewClaimFileBody {
        version: REVIEW_CLAIM_FILE_VERSION,
        target: target(),
        run_id: run_id.to_string(),
        // Definitively dead on Linux (pid_max is far smaller).
        pid: 999_999_999,
        // Never matches the live daemon's identity string.
        process_start_identity: "container-killed-daemon".to_string(),
        started_at,
        worktree_path: None,
    };
    std::fs::write(
        claim_path,
        serde_json::to_string(&body).expect("serialize claim"),
    )
    .expect("write stale claim");
    let _ = dir;
}

fn entry_phase(dir: &std::path::Path) -> ReviewPhase {
    let reopened = ReviewStore::open(dir).expect("re-open store");
    let queue = reopened.review_queue_snapshot().expect("load queue");
    queue.entries.values().next().expect("entry survives").phase
}

// ---------------------------------------------------------------------------
// Symlink skip
// ---------------------------------------------------------------------------

#[tokio::test]
async fn symlink_in_review_claims_is_reported_and_never_followed() {
    let dir = tempdir("review-reaper-symlink");
    let cfg = Config::test_defaults(&dir);
    let claim_path = seed_in_progress(&dir);

    // A symlink inside `review-claims/` pointing at a stale-shaped
    // body OUTSIDE the dir. Following it would reap an unrelated
    // file; the reaper must report it and move on.
    let outside = dir.join("outside-stale.claim");
    write_stale_claim(&dir, &outside, "run-1", Utc::now() - Duration::hours(2));
    let link = dir.join("review-claims").join("evil.claim");
    std::os::unix::fs::symlink(&outside, &link).expect("create symlink");

    let report = caduceus::state::review::reap_stale_review_claims(
        &dir,
        Utc::now(),
        cfg.stale_run_hours,
        false,
    )
    .await
    .expect("reap succeeds");

    assert_eq!(report.count, 0, "no claim file acted on: {report:?}");
    assert!(
        report
            .errors
            .iter()
            .any(|e| e.contains("refusing to act on symlink")),
        "symlink must be reported in errors: {report:?}"
    );
    assert!(
        std::fs::symlink_metadata(&link).is_ok(),
        "symlink untouched"
    );
    assert!(claim_path.exists(), "recent live claim not reaped");
    assert_eq!(entry_phase(&dir), ReviewPhase::InProgress);
}

// ---------------------------------------------------------------------------
// Malformed-body quarantine
// ---------------------------------------------------------------------------

#[tokio::test]
async fn malformed_review_claim_is_quarantined_not_reaped() {
    let dir = tempdir("review-reaper-malformed");
    let cfg = Config::test_defaults(&dir);
    let claim_path = seed_in_progress(&dir);

    std::fs::write(&claim_path, b"this is not json {").expect("write garbage claim");

    let report = caduceus::state::review::reap_stale_review_claims(
        &dir,
        Utc::now(),
        cfg.stale_run_hours,
        false,
    )
    .await
    .expect("reap succeeds");

    assert_eq!(report.quarantined, 1, "{report:?}");
    assert_eq!(report.count, 1, "{report:?}");
    assert!(!claim_path.exists(), "original claim moved to corrupt/");
    let corrupt = dir.join("review-claims").join("corrupt");
    let artefacts: Vec<_> = std::fs::read_dir(&corrupt)
        .expect("corrupt dir")
        .filter_map(Result::ok)
        .collect();
    assert_eq!(artefacts.len(), 1, "one quarantined artefact");
    assert!(
        artefacts[0]
            .file_name()
            .to_string_lossy()
            .ends_with(".corrupt"),
        "quarantine suffix"
    );

    // Quarantine does NOT revert the phase — the claim is corrupt,
    // not confirmed stale.
    assert_eq!(entry_phase(&dir), ReviewPhase::InProgress);
}

// ---------------------------------------------------------------------------
// Liveness-rule miss: a live pid is not reaped
// ---------------------------------------------------------------------------

#[tokio::test]
async fn live_pid_claim_is_not_reaped() {
    let dir = tempdir("review-reaper-live");
    let cfg = Config::test_defaults(&dir);
    let claim_path = seed_in_progress(&dir);

    // Age the claim (old `started_at`) while KEEPING the live test
    // process's pid and the identity the store recorded. The age
    // check passes, but the liveness rule must skip it: the recorded
    // pid is alive and the start identity matches.
    let body: ReviewClaimFileBody =
        serde_json::from_str(&std::fs::read_to_string(&claim_path).expect("read claim"))
            .expect("parse claim body");
    let aged = ReviewClaimFileBody {
        started_at: Utc::now() - Duration::hours(2),
        ..body
    };
    std::fs::write(
        &claim_path,
        serde_json::to_string(&aged).expect("serialize"),
    )
    .expect("rewrite aged claim");

    let report = caduceus::state::review::reap_stale_review_claims(
        &dir,
        Utc::now(),
        cfg.stale_run_hours,
        false,
    )
    .await
    .expect("reap succeeds");

    assert_eq!(
        report.stale_reaped, 0,
        "live pid must not be reaped: {report:?}"
    );
    assert!(claim_path.exists(), "claim untouched for a live worker");
    assert_eq!(entry_phase(&dir), ReviewPhase::InProgress);
}

// ---------------------------------------------------------------------------
// Attempt-burn absence: InProgress → Queued without touching attempts
// ---------------------------------------------------------------------------

#[tokio::test]
async fn reaped_entry_returns_to_queued_without_burning_attempts() {
    let dir = tempdir("review-reaper-attempts");
    let cfg = Config::test_defaults(&dir);
    let store = ReviewStore::open(&dir).expect("open store");
    store.enqueue_review(&target()).expect("seed entry");

    // Burn one attempt through the real API so the pre-reap value is
    // non-zero: retry_or_fail moves InProgress → Queued with
    // attempts = 1, then re-acquire claims it again (attempts stays 1).
    let claimed = store
        .acquire_next_review("run-1", std::process::id(), Utc::now())
        .expect("acquire succeeds")
        .expect("one eligible entry");
    let phase = store
        .retry_or_fail_review(claimed.claim, "simulated failure", 5)
        .expect("retry succeeds");
    assert_eq!(phase, ReviewPhase::Queued);
    let claimed = store
        .acquire_next_review(
            "run-2",
            std::process::id(),
            Utc::now() + Duration::seconds(301),
        )
        .expect("re-acquire succeeds")
        .expect("one eligible entry");
    assert_eq!(claimed.entry.attempts, 1, "pre-reap attempts");

    let key = review_queue_key(&target());
    let digest = review_claim_digest(&key);
    let claim_path = dir.join("review-claims").join(format!("{digest}.claim"));
    write_stale_claim(&dir, &claim_path, "run-2", Utc::now() - Duration::hours(2));

    let report = caduceus::state::review::reap_stale_review_claims(
        &dir,
        Utc::now(),
        cfg.stale_run_hours,
        false,
    )
    .await
    .expect("reap succeeds");
    assert_eq!(report.stale_reaped, 1, "{report:?}");
    assert!(!claim_path.exists(), "orphan claim unlinked");

    let reopened = ReviewStore::open(&dir).expect("re-open store");
    let queue = reopened.review_queue_snapshot().expect("load queue");
    let entry = queue.entries.values().next().expect("entry survives");
    assert_eq!(entry.phase, ReviewPhase::Queued, "InProgress → Queued");
    assert_eq!(entry.attempts, 1, "attempts NOT incremented by the reaper");
    assert!(
        entry.next_attempt_at.is_some(),
        "re-claimable immediately (next_attempt_at = now)"
    );
}

// ---------------------------------------------------------------------------
// Symlinked corrupt dir: quarantine must refuse, never follow
// ---------------------------------------------------------------------------

#[tokio::test]
async fn symlinked_corrupt_dir_is_refused_and_never_followed_for_quarantine() {
    let dir = tempdir("review-reaper-symlink-corrupt");
    let cfg = Config::test_defaults(&dir);
    let claim_path = seed_in_progress(&dir);
    std::fs::write(&claim_path, b"this is not json {").expect("write garbage claim");

    // A pre-planted `corrupt` symlink pointing outside the claims
    // dir. Quarantining through it would write the artefact (and, on
    // the legacy path, remove the claim) based on a followed link.
    let outside = dir.join("outside-corrupt-victim");
    std::fs::create_dir_all(&outside).expect("create outside dir");
    let sentinel = outside.join("sentinel.txt");
    std::fs::write(&sentinel, b"sentinel").expect("seed sentinel");
    let corrupt_link = dir.join("review-claims").join("corrupt");
    std::os::unix::fs::symlink(&outside, &corrupt_link).expect("plant corrupt symlink");

    let report = caduceus::state::review::reap_stale_review_claims(
        &dir,
        Utc::now(),
        cfg.stale_run_hours,
        false,
    )
    .await
    .expect("reap succeeds");

    assert_eq!(report.quarantined, 0, "nothing quarantined: {report:?}");
    assert_eq!(report.count, 0, "no claim file acted on: {report:?}");
    assert!(
        report
            .errors
            .iter()
            .any(|e| e.contains("refusing") && e.contains("corrupt")),
        "refusal must be reported: {report:?}"
    );
    assert_eq!(
        std::fs::read(&claim_path).expect("malformed claim survives a refused quarantine"),
        b"this is not json {",
        "claim left untouched when quarantine is refused"
    );
    let outside_entries: Vec<_> = std::fs::read_dir(&outside)
        .expect("read outside dir")
        .filter_map(Result::ok)
        .map(|e| e.file_name())
        .collect();
    assert_eq!(
        outside_entries,
        vec![std::ffi::OsString::from("sentinel.txt")],
        "no artefact written through the symlinked corrupt dir"
    );
    assert_eq!(
        std::fs::read(&sentinel).expect("read sentinel"),
        b"sentinel"
    );
    assert!(
        std::fs::symlink_metadata(&corrupt_link)
            .expect("metadata")
            .file_type()
            .is_symlink(),
        "planted corrupt symlink itself untouched"
    );
    assert_eq!(entry_phase(&dir), ReviewPhase::InProgress);
}

// ---------------------------------------------------------------------------
// Batching: many stale claims reaped correctly in a single pass
// ---------------------------------------------------------------------------

fn target_for(pull_request: u64, head_sha: &str) -> ReviewTarget {
    ReviewTarget {
        repository: RepositoryId {
            owner: OWNER.to_string(),
            repo: REPO.to_string(),
        },
        pull_request,
        head_sha: head_sha.to_string(),
        base_sha: "b".repeat(40),
        base_ref: "main".to_string(),
        merge_base: "m".repeat(40),
    }
}

fn claim_path_for(dir: &std::path::Path, target: &ReviewTarget) -> std::path::PathBuf {
    let digest = review_claim_digest(&review_queue_key(target));
    dir.join("review-claims").join(format!("{digest}.claim"))
}

fn write_stale_claim_for(
    claim_path: &std::path::Path,
    target: &ReviewTarget,
    run_id: &str,
    started_at: chrono::DateTime<Utc>,
) {
    let body = ReviewClaimFileBody {
        version: REVIEW_CLAIM_FILE_VERSION,
        target: target.clone(),
        run_id: run_id.to_string(),
        pid: 999_999_999,
        process_start_identity: "container-killed-daemon".to_string(),
        started_at,
        worktree_path: None,
    };
    std::fs::write(
        claim_path,
        serde_json::to_string(&body).expect("serialize claim"),
    )
    .expect("write stale claim");
}

#[tokio::test]
async fn multiple_stale_claims_reaped_in_single_batched_pass() {
    let dir = tempdir("review-reaper-batch");
    let cfg = Config::test_defaults(&dir);
    let in_progress_targets = [
        target_for(42, &"a".repeat(40)),
        target_for(43, &"c".repeat(40)),
        target_for(44, &"d".repeat(40)),
    ];
    let residue_target = target_for(45, &"e".repeat(40));
    let orphan_target = target_for(99, &"f".repeat(40));

    let store = ReviewStore::open(&dir).expect("open store");
    for target in &in_progress_targets {
        store.enqueue_review(target).expect("seed entry");
    }
    store
        .enqueue_review(&residue_target)
        .expect("seed residue entry");
    for _ in &in_progress_targets {
        let claimed = store
            .acquire_next_review("run-1", std::process::id(), Utc::now())
            .expect("acquire succeeds")
            .expect("one eligible entry");
        assert_eq!(claimed.entry.phase, ReviewPhase::InProgress);
    }
    drop(store);

    let stale_at = Utc::now() - Duration::hours(2);
    let mut stale_paths = Vec::new();
    for target in &in_progress_targets {
        let path = claim_path_for(&dir, target);
        write_stale_claim_for(&path, target, "run-1", stale_at);
        stale_paths.push(path);
    }
    // Residue: a Queued entry carrying a stale claim file. The phase
    // must be left alone; only the claim file is unlinked.
    let residue_path = claim_path_for(&dir, &residue_target);
    write_stale_claim_for(&residue_path, &residue_target, "run-residue", stale_at);
    stale_paths.push(residue_path);
    // Orphan: a stale claim whose target has no queue entry at all.
    let orphan_path = dir.join("review-claims").join("orphan.claim");
    write_stale_claim_for(&orphan_path, &orphan_target, "run-orphan", stale_at);
    stale_paths.push(orphan_path);

    let report = caduceus::state::review::reap_stale_review_claims(
        &dir,
        Utc::now(),
        cfg.stale_run_hours,
        false,
    )
    .await
    .expect("reap succeeds");

    assert_eq!(report.stale_reaped, 5, "{report:?}");
    assert_eq!(report.count, 5, "{report:?}");
    assert_eq!(report.quarantined, 0, "{report:?}");
    for path in &stale_paths {
        assert!(!path.exists(), "stale claim unlinked: {}", path.display());
    }

    let reopened = ReviewStore::open(&dir).expect("re-open store");
    let queue = reopened.review_queue_snapshot().expect("load queue");
    for target in &in_progress_targets {
        let entry = queue
            .entries
            .get(&review_queue_key(target))
            .expect("in-progress entry survives");
        assert_eq!(entry.phase, ReviewPhase::Queued, "InProgress → Queued");
        assert_eq!(entry.attempts, 0, "attempts NOT incremented by the reaper");
        assert!(entry.next_attempt_at.is_some(), "re-claimable immediately");
        assert!(
            entry
                .last_error
                .as_deref()
                .is_some_and(|e| e.contains("reaper: stale claim for run run-1")),
            "revert recorded: {entry:?}"
        );
    }
    let residue = queue
        .entries
        .get(&review_queue_key(&residue_target))
        .expect("residue entry survives");
    assert_eq!(
        residue.phase,
        ReviewPhase::Queued,
        "residue phase left alone"
    );
    assert_eq!(residue.attempts, 0);
    assert_eq!(
        residue.last_error, None,
        "residue entry must not be reverted"
    );
    assert!(
        !queue
            .entries
            .contains_key(&review_queue_key(&orphan_target)),
        "orphan target never materialises an entry"
    );
}
