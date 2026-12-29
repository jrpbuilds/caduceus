//! Concurrent claim ownership must agree across the queue, token and on-disk claim.

use std::path::Path;
use std::sync::{mpsc, Arc, Barrier};
use std::thread;
use std::time::Duration;

use caduceus::error::CaduceusResult;
use caduceus::review::{RepositoryId, ReviewTarget};
use caduceus::state::review::{
    review_claim_digest, review_queue_key, ReviewClaimFileBody, ReviewPhase, ReviewStore,
    REVIEW_CLAIMS_DIRNAME, REVIEW_CLAIM_FILE_VERSION,
};

#[path = "../fixtures/mod.rs"]
mod fixtures;
use fixtures::tempdir;

fn repo() -> RepositoryId {
    RepositoryId {
        owner: "octocat".to_string(),
        repo: "hello-world".to_string(),
    }
}

fn target(sha: &str) -> ReviewTarget {
    ReviewTarget {
        repository: repo(),
        pull_request: 42,
        head_sha: sha.to_string(),
        base_sha: "b".repeat(40),
        base_ref: "main".to_string(),
        merge_base: "m".repeat(40),
    }
}

fn seed_entry(store: &ReviewStore, sha: &str) {
    store
        .enqueue_review(&target(sha))
        .expect("seed entry through admission");
}

fn claim_file_count(dir: &Path) -> usize {
    std::fs::read_dir(dir.join(REVIEW_CLAIMS_DIRNAME))
        .expect("read review-claims dir")
        .try_fold(0, |count, entry| entry.map(|_| count + 1))
        .expect("read claim entry")
}

fn race_for_one_target(label: &str, open: fn(&Path) -> CaduceusResult<ReviewStore>) {
    let dir = tempdir(label);
    let target = target(&"a".repeat(40));
    open(&dir).unwrap().enqueue_review(&target).unwrap();

    let stores = [0, 1, 2, 3].map(|id| (id, open(&dir).expect("open independent handle")));
    let barrier = Arc::new(Barrier::new(stores.len()));
    let callers = stores.map(|(id, store)| {
        let barrier = Arc::clone(&barrier);
        thread::spawn(move || {
            let run_id = format!("run-{id}");
            let pid = 1000 + id;
            barrier.wait();
            let now = chrono::Utc::now();
            let result = store.acquire_next_review(&run_id, pid, now);
            (run_id, pid, now, result)
        })
    });

    // Bound even a stuck store lock. Join all callers before inspecting any panic or error.
    let (tx, rx) = mpsc::channel();
    let supervisor = thread::spawn(move || {
        let results = callers.map(|caller| caller.join());
        let _ = tx.send(results);
    });
    let results = rx
        .recv_timeout(Duration::from_secs(15))
        .expect("claim race timed out");
    supervisor.join().unwrap();

    let mut winners = Vec::new();
    let mut empty = 0;
    for result in results {
        let (run_id, pid, now, outcome) = result.expect("caller panicked");
        match outcome.expect("claim acquisition failed") {
            Some(winner) => winners.push((run_id, pid, now, winner)),
            None => empty += 1,
        }
    }
    assert_eq!(winners.len(), 1, "exactly one caller owns the target");
    assert_eq!(empty, 3, "all other callers returned clean None");
    let (run_id, pid, now, winner) = winners.pop().unwrap();
    let key = review_queue_key(&target);
    let digest = review_claim_digest(&key);
    assert_eq!(winner.claim.run_id(), run_id);
    assert_eq!(winner.claim.digest(), digest);

    assert_eq!(claim_file_count(&dir), 1);
    let path = dir
        .join(REVIEW_CLAIMS_DIRNAME)
        .join(format!("{digest}.claim"));
    let body: ReviewClaimFileBody =
        serde_json::from_slice(&std::fs::read(path).unwrap()).expect("complete claim body");
    assert_eq!(body.version, REVIEW_CLAIM_FILE_VERSION);
    assert_eq!(body.target, target);
    assert_eq!(body.run_id, run_id);
    assert_eq!(body.pid, pid);
    assert_eq!(body.started_at, now);
    assert!(!body.process_start_identity.is_empty());
    assert_eq!(body.worktree_path, None);

    let queue = open(&dir).unwrap().review_queue_snapshot().unwrap();
    assert_eq!(queue.entries.len(), 1);
    let entry = &queue.entries[&key];
    assert_eq!(entry, &winner.entry);
    assert_eq!(entry.target, target);
    assert_eq!(entry.phase, ReviewPhase::InProgress);
    assert_eq!(entry.last_run_id.as_deref(), Some(run_id.as_str()));
}

#[test]
fn json_claim_race_has_one_owner() {
    race_for_one_target("json-claim-race", ReviewStore::open);
}

#[test]
fn sqlite_claim_race_has_one_owner() {
    race_for_one_target("sqlite-claim-race", ReviewStore::open_sqlite);
}

#[test]
fn loser_requeues_cleanly_no_partial_claim_file() {
    let dir = tempdir("claim-clean-loser");
    let store = ReviewStore::open(&dir).expect("open store");
    seed_entry(&store, &"c".repeat(40));

    let w1 = store
        .acquire_next_review("run-1", 1, chrono::Utc::now())
        .unwrap();
    let w2 = store
        .acquire_next_review("run-2", 2, chrono::Utc::now())
        .unwrap();
    assert!(w1.is_some(), "first caller wins");
    assert!(w2.is_none(), "second caller loses cleanly");

    assert_eq!(
        claim_file_count(&dir),
        1,
        "only the winner's claim file exists"
    );
}

#[test]
fn distinct_revisions_of_one_pr_are_each_claimed_once() {
    let dir = tempdir("claim-many");
    let store = ReviewStore::open(&dir).expect("open store");
    let mut remaining: std::collections::BTreeSet<_> =
        (1..=8).map(|k| format!("{k:040x}")).collect();
    for sha in &remaining {
        seed_entry(&store, sha);
    }
    for i in 0..8u32 {
        let claimed = store
            .acquire_next_review(&format!("run-{i}"), i, chrono::Utc::now())
            .unwrap()
            .expect("each revision is independently claimable");
        assert!(remaining.remove(&claimed.entry.target.head_sha));
    }
    assert!(remaining.is_empty());
    assert!(store
        .acquire_next_review("extra", 9, chrono::Utc::now())
        .unwrap()
        .is_none());

    let queue = store.review_queue_snapshot().unwrap();
    let in_progress = queue
        .entries
        .values()
        .filter(|e| e.phase == ReviewPhase::InProgress)
        .count();
    assert_eq!(in_progress, 8);
    assert_eq!(claim_file_count(&dir), 8, "one claim file per target");
}
