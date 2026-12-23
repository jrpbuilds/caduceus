//! P6-2 (#956) terminal disposition pins: in-flight issue
//! entries (queued / claimed / previewed / awaiting-review) are
//! terminally skipped with an operator-visible reason recorded
//! as `last_error`; terminal entries are untouched; the sweep
//! is idempotent. AwaitingReview entries' PRs are left untouched
//! on GitHub (named in the reason).

use std::collections::BTreeMap;
use std::path::PathBuf;

use caduceus::daemon::tick::awaiting_review::dispose_inflight_issue_entries_for_tests;
use caduceus::issue::IssueKey;
use caduceus::queue::{
    serialize_queue_state, FinalizationCheckpoint, FinalizationStage, Phase, QueueEntry,
    QueueState, StateStore, TicketType,
};
use chrono::Utc;

fn key(number: u64) -> IssueKey {
    IssueKey {
        owner: "owner".to_string(),
        repo: "repo".to_string(),
        number,
    }
}

fn entry(key: IssueKey, phase: Phase) -> QueueEntry {
    let now = Utc::now();
    QueueEntry {
        key,
        phase,
        ticket_type: TicketType::Code,
        attempts: 0,
        last_error: None,
        last_run_id: None,
        next_attempt_at: None,
        finalization: None,
        queued_at: now,
        updated_at: now,
        generation: 0,
        blocked_source: None,
        blocked_recovery_hint: None,
    }
}

fn seeded_store() -> (tempfile::TempDir, StateStore, Vec<IssueKey>) {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_dir = dir.path().to_path_buf();

    let mut entries: BTreeMap<String, QueueEntry> = BTreeMap::new();
    let mut insert = |e: QueueEntry| {
        entries.insert(e.key.display_key(), e);
    };

    // Non-terminal: dispositioned to Skipped with a reason.
    insert(entry(key(1), Phase::Queued));
    insert(entry(key(2), Phase::InProgress));
    insert(entry(key(3), Phase::Previewed));
    let mut awaiting = entry(key(4), Phase::AwaitingReview);
    awaiting.finalization = Some(FinalizationCheckpoint {
        run_id: "run-awaiting".to_string(),
        branch_name: "automation/issue-4-run-awaiting".to_string(),
        result_path: PathBuf::from("/tmp/run-awaiting.result.json"),
        stage: FinalizationStage::PrCreated,
        commit_oid: Some("abc123".to_string()),
        pr_number: Some(7),
        pr_url: Some("https://example.invalid/owner/repo/pull/7".to_string()),
    });
    insert(awaiting);

    // Terminal: untouched, reasons preserved.
    insert(entry(key(5), Phase::Done));
    let mut failed = entry(key(6), Phase::Failed);
    failed.last_error = Some("boom".to_string());
    insert(failed);
    let mut skipped = entry(key(7), Phase::Skipped);
    skipped.last_error = Some("operator skip".to_string());
    insert(skipped);
    let mut blocked = entry(key(8), Phase::NeedsAttention);
    blocked.last_error = Some("pr closed".to_string());
    insert(blocked);

    let state = QueueState {
        version: caduceus::queue::QUEUE_FILE_VERSION,
        entries,
    };
    let body = serialize_queue_state(&state).expect("serialise queue");
    std::fs::write(state_dir.join("state.json"), body).expect("write queue");

    let keys: Vec<IssueKey> = (1..=8).map(key).collect();
    let store = StateStore::open(&state_dir).expect("store opens");
    (dir, store, keys)
}

fn phase_and_error(store: &StateStore, key: &IssueKey) -> (Phase, Option<String>) {
    let snap = store.snapshot().expect("snapshot");
    let e = snap.entry(key).expect("entry exists");
    (e.phase, e.last_error.clone())
}

#[test]
fn inflight_issue_entries_are_terminally_skipped_with_reason() {
    let (dir, store, keys) = seeded_store();
    let state_dir = dir.path().to_path_buf();

    dispose_inflight_issue_entries_for_tests(&store, &state_dir);

    for n in [1u64, 2, 3] {
        let (phase, error) = phase_and_error(&store, &keys[(n - 1) as usize]);
        assert_eq!(phase, Phase::Skipped, "issue #{n} dispositioned");
        let error = error.expect("reason recorded");
        assert!(
            error.contains("ticket work removed in 3.0 (Phase 6 P6-2)"),
            "issue #{n} reason names the removal: {error}"
        );
        assert!(
            error.contains("no worker will run"),
            "issue #{n} reason is operator-visible: {error}"
        );
    }

    // AwaitingReview: skipped, and the reason names the untouched PR.
    let (phase, error) = phase_and_error(&store, &keys[3]);
    assert_eq!(phase, Phase::Skipped, "awaiting-review entry dispositioned");
    let error = error.expect("reason recorded");
    assert!(
        error.contains("PR #7"),
        "reason names the PR left for the operator: {error}"
    );
    assert!(
        error.contains("left untouched on GitHub"),
        "reason rules the PR fate: {error}"
    );

    // Terminal entries untouched.
    assert_eq!(phase_and_error(&store, &keys[4]), (Phase::Done, None));
    assert_eq!(
        phase_and_error(&store, &keys[5]),
        (Phase::Failed, Some("boom".to_string()))
    );
    assert_eq!(
        phase_and_error(&store, &keys[6]),
        (Phase::Skipped, Some("operator skip".to_string()))
    );
    assert_eq!(
        phase_and_error(&store, &keys[7]),
        (Phase::NeedsAttention, Some("pr closed".to_string()))
    );

    // Idempotent: a second sweep changes nothing.
    let before: Vec<(Phase, Option<String>)> =
        keys.iter().map(|k| phase_and_error(&store, k)).collect();
    dispose_inflight_issue_entries_for_tests(&store, &state_dir);
    let after: Vec<(Phase, Option<String>)> =
        keys.iter().map(|k| phase_and_error(&store, k)).collect();
    assert_eq!(before, after, "second sweep is a no-op");
}
