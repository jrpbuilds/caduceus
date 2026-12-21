//! `caduceus review reset|reprocess|remove` — operator recovery CLI.
//!
//! Drives the binary against BOTH backends and checks dry-run
//! locklessness, daemon.lock contention, claim-file refusal, phase
//! guards, generation/publication semantics, envelope version, and
//! (CAD-56 S2 / #476) multi-entry ambiguity refusal plus
//! NeedsAttention recovery.

use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

use chrono::Utc;

use caduceus::review::{PublicationState, RepositoryId, ReviewState, ReviewTarget};
use caduceus::state::review::{review_claim_digest, review_queue_key, ReviewPhase, ReviewStore};
use caduceus::DaemonLock;

#[path = "../fixtures/mod.rs"]
mod fixtures;
use fixtures::tempdir;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Backend {
    Json,
    Sqlite,
}

fn open_store(dir: &Path, backend: Backend) -> ReviewStore {
    match backend {
        Backend::Json => ReviewStore::open(dir).unwrap(),
        Backend::Sqlite => ReviewStore::open_sqlite(dir).unwrap(),
    }
}

fn repo(owner: &str, name: &str) -> RepositoryId {
    RepositoryId {
        owner: owner.to_string(),
        repo: name.to_string(),
    }
}

fn target(repository: &RepositoryId, pr: u64, sha: &str) -> ReviewTarget {
    ReviewTarget {
        repository: repository.clone(),
        pull_request: pr,
        head_sha: sha.to_string(),
        base_sha: "b".repeat(40),
        base_ref: "main".to_string(),
        merge_base: "m".repeat(40),
    }
}

fn seed_failed(store: &ReviewStore, repository: &RepositoryId, pr: u64, sha: &str) {
    store.enqueue_review(&target(repository, pr, sha)).unwrap();
    let claimed = store
        .acquire_next_review("RUN-FAIL", std::process::id(), Utc::now())
        .unwrap()
        .unwrap();
    let phase = store
        .retry_or_fail_review(claimed.claim, "boom", 1)
        .unwrap();
    assert_eq!(phase, ReviewPhase::Failed);
    // Leave a Published sidecar so reset can prove publication is preserved
    // and reprocess can prove it is re-armed.
    let generation = store
        .review_state(repository, pr)
        .unwrap()
        .map(|s| s.review_generation)
        .unwrap_or(1);
    store
        .save_review_state(&ReviewState {
            repository: repository.clone(),
            pull_request: pr,
            last_reviewed_head_sha: Some(sha.to_string()),
            last_verdict: None,
            last_published_verdict: None,
            last_reviewed_at: Some(Utc::now()),
            sticky_comment_id: Some(pr),
            last_run_id: Some("RUN-FAIL".to_string()),
            review_generation: generation,
            publication_state: PublicationState::Published,
            publication_attempt_count: 2,
            next_publish_at: None,
            last_publish_error: None,
            check_state: Default::default(),
            check_head_sha: None,
            check_run_id: None,
            check_review_generation: None,
            check_conclusion: None,
            check_last_error: None,
            check_last_error_class: None,
            check_attempt_count: 0,
            check_next_attempt_at: None,
        })
        .unwrap();
}

fn seed_skipped(store: &ReviewStore, repository: &RepositoryId, pr: u64, sha: &str) {
    store.enqueue_review(&target(repository, pr, sha)).unwrap();
    let claimed = store
        .acquire_next_review("RUN-SKIP", std::process::id(), Utc::now())
        .unwrap()
        .unwrap();
    store.skip_review(claimed.claim, "merged").unwrap();
}

fn seed_done(store: &ReviewStore, repository: &RepositoryId, pr: u64, sha: &str) {
    store.enqueue_review(&target(repository, pr, sha)).unwrap();
    let claimed = store
        .acquire_next_review("RUN-DONE", std::process::id(), Utc::now())
        .unwrap()
        .unwrap();
    let generation = claimed.entry.review_generation;
    store.complete_review(claimed.claim).unwrap();
    store
        .save_review_state(&ReviewState {
            repository: repository.clone(),
            pull_request: pr,
            last_reviewed_head_sha: Some(sha.to_string()),
            last_verdict: None,
            last_published_verdict: None,
            last_reviewed_at: Some(Utc::now()),
            sticky_comment_id: Some(pr),
            last_run_id: Some("RUN-DONE".to_string()),
            review_generation: generation,
            publication_state: PublicationState::Published,
            publication_attempt_count: 1,
            next_publish_at: None,
            last_publish_error: None,
            check_state: Default::default(),
            check_head_sha: None,
            check_run_id: None,
            check_review_generation: None,
            check_conclusion: None,
            check_last_error: None,
            check_last_error_class: None,
            check_attempt_count: 0,
            check_next_attempt_at: None,
        })
        .unwrap();
}

fn run_cli(dir: &Path, backend: Backend, args: &[&str]) -> std::process::Output {
    let hermes_home = dir.join("hermes");
    fs::create_dir_all(&hermes_home).unwrap();
    let config_path = dir.join("config.yaml");
    let backend_yaml = match backend {
        Backend::Json => "",
        Backend::Sqlite => "  state_backend: \"sqlite\"\n",
    };
    let yaml = format!(
        "caduceus:\n  state_dir: \"{}\"\n{backend_yaml}  worker_command:\n    - \"python3\"\n    - \"{}/bridge.py\"\n  reduced_containment_acknowledged: true\n",
        dir.display(),
        dir.display()
    );
    fs::write(&config_path, yaml).unwrap();
    Command::new(env!("CARGO_BIN_EXE_caduceus"))
        .env("CADUCEUS_CONFIG", &config_path)
        .env("HERMES_HOME", &hermes_home)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("spawn caduceus")
}

fn parse_json(output: &std::process::Output) -> serde_json::Value {
    serde_json::from_str(&String::from_utf8_lossy(&output.stdout)).expect("stdout must be JSON")
}

fn assert_success(output: &std::process::Output) {
    assert!(
        output.status.success(),
        "expected success; got {:?}\nstdout: {}\nstderr: {}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn combined(output: &std::process::Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn reset_failed_to_queued_preserves_generation_and_publication() {
    for backend in [Backend::Json, Backend::Sqlite] {
        let dir = tempdir(&format!("review-reset-failed-{backend:?}"));
        let store = open_store(&dir, backend);
        let repository = repo("Owner", "Repo");
        let sha = "a".repeat(40);
        seed_failed(&store, &repository, 9, &sha);
        let before = store.review_state(&repository, 9).unwrap().unwrap();
        assert_eq!(before.publication_state, PublicationState::Published);
        let gen = before.review_generation;

        let output = run_cli(
            &dir,
            backend,
            &["review", "reset", "Owner/Repo", "9", "--json"],
        );
        assert_success(&output);
        let envelope = parse_json(&output);
        assert_eq!(envelope["schema"], "review/1.2");
        assert_eq!(envelope["payload"]["action"], "reset");
        assert_eq!(envelope["payload"]["dry_run"], false);
        assert_eq!(envelope["payload"]["previous_phase"], "failed");
        assert_eq!(envelope["payload"]["review_generation"], gen);

        let store = open_store(&dir, backend);
        let snap = store.review_queue_snapshot().unwrap();
        let entry = snap.entries.values().next().unwrap();
        assert_eq!(entry.phase, ReviewPhase::Queued);
        assert_eq!(entry.review_generation, gen);
        assert_eq!(entry.attempts, 0);
        let state = store.review_state(&repository, 9).unwrap().unwrap();
        assert_eq!(state.publication_state, PublicationState::Published);
        assert_eq!(state.publication_attempt_count, 2);
        assert_eq!(state.review_generation, gen);
    }
}

#[test]
fn reset_refuses_non_terminal() {
    for backend in [Backend::Json, Backend::Sqlite] {
        let dir = tempdir(&format!("review-reset-queued-{backend:?}"));
        let store = open_store(&dir, backend);
        let repository = repo("Owner", "Repo");
        store
            .enqueue_review(&target(&repository, 1, &"c".repeat(40)))
            .unwrap();
        let output = run_cli(&dir, backend, &["review", "reset", "Owner/Repo", "1"]);
        assert!(!output.status.success());
        assert!(
            combined(&output).to_lowercase().contains("refusing"),
            "got {}",
            combined(&output)
        );
    }
}

#[test]
fn reset_dry_run_does_not_mutate_or_take_daemon_lock() {
    for backend in [Backend::Json, Backend::Sqlite] {
        let dir = tempdir(&format!("review-reset-dry-{backend:?}"));
        let store = open_store(&dir, backend);
        let repository = repo("Owner", "Repo");
        seed_skipped(&store, &repository, 3, &"d".repeat(40));
        let _held = DaemonLock::try_acquire(&dir).unwrap().expect("daemon lock");
        let output = run_cli(
            &dir,
            backend,
            &["review", "reset", "Owner/Repo", "3", "--dry-run", "--json"],
        );
        assert_success(&output);
        let envelope = parse_json(&output);
        assert_eq!(envelope["payload"]["action"], "reset");
        assert_eq!(envelope["payload"]["dry_run"], true);
        let store = open_store(&dir, backend);
        let phase = store
            .review_queue_snapshot()
            .unwrap()
            .entries
            .values()
            .next()
            .unwrap()
            .phase;
        assert_eq!(phase, ReviewPhase::Skipped);
    }
}

#[test]
fn reset_refuses_when_daemon_lock_held() {
    let dir = tempdir("review-reset-lock");
    let store = open_store(&dir, Backend::Json);
    let repository = repo("Owner", "Repo");
    seed_failed(&store, &repository, 4, &"e".repeat(40));
    let _held = DaemonLock::try_acquire(&dir).unwrap().expect("daemon lock");
    let output = run_cli(&dir, Backend::Json, &["review", "reset", "Owner/Repo", "4"]);
    assert!(!output.status.success());
    assert!(
        combined(&output).contains("daemon.lock"),
        "got {}",
        combined(&output)
    );
}

#[test]
fn reprocess_bumps_generation_and_rearms_publication() {
    for backend in [Backend::Json, Backend::Sqlite] {
        let dir = tempdir(&format!("review-reprocess-{backend:?}"));
        let store = open_store(&dir, backend);
        let repository = repo("Owner", "Repo");
        seed_failed(&store, &repository, 11, &"f".repeat(40));
        let before = store.review_state(&repository, 11).unwrap().unwrap();
        let prev = before.review_generation;

        let output = run_cli(
            &dir,
            backend,
            &["review", "reprocess", "Owner/Repo", "11", "--json"],
        );
        assert_success(&output);
        let envelope = parse_json(&output);
        assert_eq!(envelope["schema"], "review/1.2");
        assert_eq!(envelope["payload"]["action"], "reprocess");
        assert_eq!(envelope["payload"]["dry_run"], false);
        assert_eq!(envelope["payload"]["previous_generation"], prev);
        assert_eq!(envelope["payload"]["new_generation"], prev + 1);

        let store = open_store(&dir, backend);
        let entry = store
            .review_queue_snapshot()
            .unwrap()
            .entries
            .values()
            .next()
            .unwrap()
            .clone();
        assert_eq!(entry.phase, ReviewPhase::Queued);
        assert_eq!(entry.review_generation, prev + 1);
        let state = store.review_state(&repository, 11).unwrap().unwrap();
        assert_eq!(state.review_generation, prev + 1);
        assert_eq!(state.publication_state, PublicationState::Pending);
        assert_eq!(state.publication_attempt_count, 0);
        assert!(state.next_publish_at.is_none());
        assert!(state.last_publish_error.is_none());
    }
}

#[test]
fn reprocess_done_entry_succeeds() {
    for backend in [Backend::Json, Backend::Sqlite] {
        let dir = tempdir(&format!("review-reprocess-done-{backend:?}"));
        let store = open_store(&dir, backend);
        let repository = repo("Owner", "Repo");
        seed_done(&store, &repository, 12, &"g".repeat(40));
        let output = run_cli(&dir, backend, &["review", "reprocess", "Owner/Repo", "12"]);
        assert_success(&output);
        let store = open_store(&dir, backend);
        let entry = store
            .review_queue_snapshot()
            .unwrap()
            .entries
            .values()
            .next()
            .unwrap()
            .clone();
        assert_eq!(entry.phase, ReviewPhase::Queued);
        assert_eq!(entry.review_generation, 2);
    }
}

#[test]
fn reprocess_succeeds_while_daemon_lock_held() {
    // Unlike reset/remove, reprocess deliberately does not take
    // daemon.lock (mirrors queue reprocess). Hold the lock in-process
    // and assert the live path still succeeds.
    for backend in [Backend::Json, Backend::Sqlite] {
        let dir = tempdir(&format!("review-reprocess-lock-{backend:?}"));
        let store = open_store(&dir, backend);
        let repository = repo("Owner", "Repo");
        seed_failed(&store, &repository, 13, &"l".repeat(40));
        let prev = store
            .review_state(&repository, 13)
            .unwrap()
            .unwrap()
            .review_generation;
        let _held = DaemonLock::try_acquire(&dir).unwrap().expect("daemon lock");
        let output = run_cli(
            &dir,
            backend,
            &["review", "reprocess", "Owner/Repo", "13", "--json"],
        );
        assert_success(&output);
        let envelope = parse_json(&output);
        assert_eq!(envelope["payload"]["previous_generation"], prev);
        assert_eq!(envelope["payload"]["new_generation"], prev + 1);
        let store = open_store(&dir, backend);
        let entry = store
            .review_queue_snapshot()
            .unwrap()
            .entries
            .values()
            .next()
            .unwrap()
            .clone();
        assert_eq!(entry.phase, ReviewPhase::Queued);
        assert_eq!(entry.review_generation, prev + 1);
    }
}

#[test]
fn remove_drops_queue_and_state_keeps_history() {
    for backend in [Backend::Json, Backend::Sqlite] {
        let dir = tempdir(&format!("review-remove-{backend:?}"));
        let store = open_store(&dir, backend);
        let repository = repo("Owner", "Repo");
        let sha = "h".repeat(40);
        seed_done(&store, &repository, 15, &sha);
        // Append a history row via the completed-run helpers already
        // exercised by seed_done's state; write one explicitly too.
        store
            .append_history(caduceus::state::review::ReviewHistoryRow {
                review_run_id: "HIST-1".to_string(),
                repository: repository.clone(),
                pull_request: 15,
                head_sha: sha.clone(),
                review_generation: 1,
                completed_at: Utc::now(),
                result_json: serde_json::json!({
                    "schema_version": caduceus::review::REVIEW_SCHEMA_VERSION,
                    "status": "success",
                    "review": { "verdict": "pass", "summary": "ok", "findings": [] }
                })
                .to_string(),
            })
            .unwrap();

        let t = target(&repository, 15, &sha);
        assert!(store.is_active_or_reviewed(&t).unwrap());

        let output = run_cli(
            &dir,
            backend,
            &["review", "remove", "Owner/Repo", "15", "--json"],
        );
        assert_success(&output);
        let envelope = parse_json(&output);
        assert_eq!(envelope["schema"], "review/1.2");
        assert_eq!(envelope["payload"]["action"], "remove");
        assert_eq!(envelope["payload"]["dry_run"], false);
        assert_eq!(envelope["payload"]["dropped_state"], true);
        assert_eq!(envelope["payload"]["phase"], "done");

        let store = open_store(&dir, backend);
        assert!(store.review_queue_snapshot().unwrap().entries.is_empty());
        assert!(store.review_state(&repository, 15).unwrap().is_none());
        assert_eq!(
            store
                .history_for_pull_request(&repository, 15)
                .unwrap()
                .len(),
            1
        );
        assert!(
            !store.is_active_or_reviewed(&t).unwrap(),
            "PR must be re-admissible after remove"
        );
    }
}

/// CAD-88 S4 (#475): every review mutation `--json` payload —
/// dry-run or live — carries `action` + `dry_run` alongside the
/// outcome fields under schema `review/1.2`, on both backends.
/// Dropping the envelope merge (or either key) reddens the
/// affected combo; outcome fields must survive the merge.
#[test]
fn mutation_json_envelopes_uniform_all_commands() {
    for backend in [Backend::Json, Backend::Sqlite] {
        for (command, dry_run) in [
            ("reset", true),
            ("reset", false),
            ("reprocess", true),
            ("reprocess", false),
            ("remove", true),
            ("remove", false),
        ] {
            let dir = tempdir(&format!("review-uniform-{command}-{dry_run}-{backend:?}"));
            let store = open_store(&dir, backend);
            let repository = repo("Owner", "Repo");
            let pr: u64 = 41;
            let sha = "u".repeat(40);
            match command {
                "remove" => seed_done(&store, &repository, pr, &sha),
                _ => seed_failed(&store, &repository, pr, &sha),
            }
            let prev_gen = store
                .review_state(&repository, pr)
                .unwrap()
                .unwrap()
                .review_generation;
            let mut args: Vec<&str> = vec!["review", command, "Owner/Repo", "41", "--json"];
            if dry_run {
                args.push("--dry-run");
            }
            let output = run_cli(&dir, backend, &args);
            assert_success(&output);
            let envelope = parse_json(&output);
            let payload = &envelope["payload"];
            assert_eq!(
                envelope["schema"], "review/1.2",
                "{command} dry_run={dry_run} schema"
            );
            assert_eq!(payload["action"], command, "{command} dry_run={dry_run}");
            assert_eq!(payload["dry_run"], dry_run, "{command} dry_run={dry_run}");
            let key = payload["key"].as_str().expect("key field present");
            assert!(key.contains("owner/repo#41"), "key shape: {key}");
            match command {
                "reset" => {
                    assert_eq!(payload["previous_phase"], "failed");
                    assert_eq!(payload["review_generation"], prev_gen);
                }
                "reprocess" => {
                    assert_eq!(payload["previous_generation"], prev_gen);
                    assert_eq!(payload["new_generation"], prev_gen + 1);
                }
                _ => {
                    assert_eq!(payload["phase"], "done");
                    assert_eq!(payload["dropped_state"], true);
                    assert_eq!(
                        payload["removed_queue_keys"].as_array().unwrap().len(),
                        1,
                        "the one seeded entry is the removed key"
                    );
                }
            }
        }
    }
}

#[test]
fn remove_refuses_in_progress_without_force() {
    for backend in [Backend::Json, Backend::Sqlite] {
        let dir = tempdir(&format!("review-remove-ip-{backend:?}"));
        let store = open_store(&dir, backend);
        let repository = repo("Owner", "Repo");
        store
            .enqueue_review(&target(&repository, 20, &"i".repeat(40)))
            .unwrap();
        let _claimed = store
            .acquire_next_review("RUN-IP", std::process::id(), Utc::now())
            .unwrap()
            .unwrap();
        // Drop the claim file so the phase guard (not claim) is what refuses.
        let key = review_queue_key(&target(&repository, 20, &"i".repeat(40)));
        let digest = review_claim_digest(&key);
        let claim_path = store.claims_dir().join(format!("{digest}.claim"));
        let _ = fs::remove_file(&claim_path);

        let output = run_cli(&dir, backend, &["review", "remove", "Owner/Repo", "20"]);
        assert!(!output.status.success());
        assert!(
            combined(&output).contains("--force"),
            "got {}",
            combined(&output)
        );
    }
}

#[test]
fn remove_always_refuses_active_claim_even_with_force() {
    for backend in [Backend::Json, Backend::Sqlite] {
        let dir = tempdir(&format!("review-remove-claim-{backend:?}"));
        let store = open_store(&dir, backend);
        let repository = repo("Owner", "Repo");
        store
            .enqueue_review(&target(&repository, 21, &"j".repeat(40)))
            .unwrap();
        let _claimed = store
            .acquire_next_review("RUN-CLAIM", std::process::id(), Utc::now())
            .unwrap()
            .unwrap();
        let output = run_cli(
            &dir,
            backend,
            &["review", "remove", "Owner/Repo", "21", "--force"],
        );
        assert!(!output.status.success());
        assert!(
            combined(&output).contains("active claim"),
            "got {}",
            combined(&output)
        );
    }
}

#[test]
fn remove_refuses_when_daemon_lock_held() {
    let dir = tempdir("review-remove-lock");
    let store = open_store(&dir, Backend::Json);
    let repository = repo("Owner", "Repo");
    seed_skipped(&store, &repository, 22, &"k".repeat(40));
    let _held = DaemonLock::try_acquire(&dir).unwrap().expect("daemon lock");
    let output = run_cli(
        &dir,
        Backend::Json,
        &["review", "remove", "Owner/Repo", "22"],
    );
    assert!(!output.status.success());
    assert!(
        combined(&output).contains("daemon.lock"),
        "got {}",
        combined(&output)
    );
}

#[test]
fn bare_queue_defaults_to_list() {
    let dir = tempdir("queue-bare-list");
    // Empty issue queue is fine — bare queue should still succeed.
    let hermes_home = dir.join("hermes");
    fs::create_dir_all(&hermes_home).unwrap();
    let config_path = dir.join("config.yaml");
    let yaml = format!(
        "caduceus:\n  state_dir: \"{}\"\n  worker_command:\n    - \"python3\"\n    - \"{}/bridge.py\"\n  reduced_containment_acknowledged: true\n",
        dir.display(),
        dir.display()
    );
    fs::write(&config_path, yaml).unwrap();
    // Seed an empty JSON queue so StateStore::open succeeds.
    let _ = caduceus::queue::StateStore::open(&dir).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_caduceus"))
        .env("CADUCEUS_CONFIG", &config_path)
        .env("HERMES_HOME", &hermes_home)
        .args(["queue"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert_success(&output);
}

fn seed_needs_attention(store: &ReviewStore, repository: &RepositoryId, pr: u64, sha: &str) {
    store.enqueue_review(&target(repository, pr, sha)).unwrap();
    let claimed = store
        .acquire_next_review("RUN-NA", std::process::id(), Utc::now())
        .unwrap()
        .unwrap();
    store
        .route_review_to_needs_attention(
            claimed.claim,
            "mutation violation",
            "test-seed",
            "operator review required",
        )
        .unwrap();
    let snap = store.review_queue_snapshot().unwrap();
    assert_eq!(snap.entries.len(), 1, "exactly one seeded entry");
    let entry = snap.entries.values().next().unwrap();
    assert_eq!(entry.phase, ReviewPhase::NeedsAttention);
}

fn seed_two_failed(store: &ReviewStore, repository: &RepositoryId, pr: u64) {
    seed_failed(store, repository, pr, &"a".repeat(40));
    seed_failed(store, repository, pr, &"b".repeat(40));
    let snap = store.review_queue_snapshot().unwrap();
    assert_eq!(snap.entries.len(), 2, "two terminal entries seeded");
    assert!(snap
        .entries
        .values()
        .all(|entry| entry.phase == ReviewPhase::Failed));
}

#[test]
fn ambiguous_entries_refuse_reset_and_reprocess_cli() {
    // CAD-56 S2 (#476): two terminal entries for one (repo, pr)
    // must refuse through the CLI matcher (`find_unique_entry`) on
    // both commands, in dry-run and live modes, on both backends.
    // Degrading the matcher to first-match-wins fails this pin.
    for backend in [Backend::Json, Backend::Sqlite] {
        for (command, pr) in [("reset", 30_u64), ("reprocess", 31_u64)] {
            let dir = tempdir(&format!("review-ambig-{command}-{backend:?}"));
            let store = open_store(&dir, backend);
            let repository = repo("Owner", "Repo");
            seed_two_failed(&store, &repository, pr);
            let pr_text = pr.to_string();
            for dry_run in [true, false] {
                let mut args: Vec<&str> = vec!["review", command, "Owner/Repo", pr_text.as_str()];
                if dry_run {
                    args.push("--dry-run");
                }
                let output = run_cli(&dir, backend, &args);
                assert!(
                    !output.status.success(),
                    "ambiguous {command} must refuse (dry_run={dry_run}); got {}",
                    combined(&output)
                );
                assert!(
                    combined(&output).contains(&format!(
                        "ambiguous {command} for owner/repo#{pr}: 2 queue entries"
                    )),
                    "got {}",
                    combined(&output)
                );
            }
            // Refusals mutated nothing.
            let store = open_store(&dir, backend);
            let snap = store.review_queue_snapshot().unwrap();
            assert_eq!(snap.entries.len(), 2);
            assert!(snap
                .entries
                .values()
                .all(|entry| entry.phase == ReviewPhase::Failed));
        }
    }
}

#[test]
fn ambiguous_entries_refuse_store_reset_and_reprocess() {
    // Store-level twins (#476): direct `reset_review` /
    // `reprocess_review` calls refuse through
    // `find_unique_entry_mut` with the identical ambiguity message.
    for backend in [Backend::Json, Backend::Sqlite] {
        let dir = tempdir(&format!("review-ambig-store-{backend:?}"));
        let store = open_store(&dir, backend);
        let repository = repo("Owner", "Repo");
        seed_two_failed(&store, &repository, 32);
        // #605: full-string equality on the store stderr field —
        // formatting drift in the shared ambiguity message (incl.
        // the joined key listing) must fail this pin.
        let key_a = review_queue_key(&target(&repository, 32, &"a".repeat(40)));
        let key_b = review_queue_key(&target(&repository, 32, &"b".repeat(40)));
        let expected_stderr = |context: &str| {
            format!(
                "ambiguous {context} for owner/repo#32: 2 queue entries ({key_a}, {key_b}); \
                 remove extras or wait for a single terminal entry"
            )
        };
        match store.reset_review(&repository, 32) {
            Ok(_) => panic!("ambiguous store reset must refuse"),
            Err(caduceus::CaduceusError::Queue { context, stderr }) => {
                assert_eq!(context, "reset");
                assert_eq!(stderr, expected_stderr("reset"));
            }
            Err(other) => panic!("expected Queue error, got {other:?}"),
        }
        match store.reprocess_review(&repository, 32) {
            Ok(_) => panic!("ambiguous store reprocess must refuse"),
            Err(caduceus::CaduceusError::Queue { context, stderr }) => {
                assert_eq!(context, "reprocess");
                assert_eq!(stderr, expected_stderr("reprocess"));
            }
            Err(other) => panic!("expected Queue error, got {other:?}"),
        }
        let snap = store.review_queue_snapshot().unwrap();
        assert_eq!(snap.entries.len(), 2);
        assert!(snap
            .entries
            .values()
            .all(|entry| entry.phase == ReviewPhase::Failed));
    }
}

#[test]
fn reset_needs_attention_to_queued_preserves_generation() {
    // CAD-56 S2 (#476): NeedsAttention is the fourth terminal
    // phase reset admits (Failed/Skipped landed earlier pins).
    for backend in [Backend::Json, Backend::Sqlite] {
        let dir = tempdir(&format!("review-reset-na-{backend:?}"));
        let store = open_store(&dir, backend);
        let repository = repo("Owner", "Repo");
        seed_needs_attention(&store, &repository, 33, &"n".repeat(40));
        let output = run_cli(
            &dir,
            backend,
            &["review", "reset", "Owner/Repo", "33", "--json"],
        );
        assert_success(&output);
        let envelope = parse_json(&output);
        assert_eq!(envelope["payload"]["previous_phase"], "needs_attention");
        assert_eq!(envelope["payload"]["review_generation"], 1);
        let store = open_store(&dir, backend);
        let snap = store.review_queue_snapshot().unwrap();
        assert_eq!(snap.entries.len(), 1, "exactly one seeded entry");
        let entry = snap.entries.values().next().unwrap().clone();
        assert_eq!(entry.phase, ReviewPhase::Queued);
        assert_eq!(entry.review_generation, 1);
        assert_eq!(entry.attempts, 0);
        assert!(entry.blocked_source.is_none());
        assert!(entry.blocked_recovery_hint.is_none());
    }
}

#[test]
fn reprocess_needs_attention_bumps_generation() {
    for backend in [Backend::Json, Backend::Sqlite] {
        let dir = tempdir(&format!("review-reprocess-na-{backend:?}"));
        let store = open_store(&dir, backend);
        let repository = repo("Owner", "Repo");
        seed_needs_attention(&store, &repository, 34, &"n".repeat(40));
        let output = run_cli(
            &dir,
            backend,
            &["review", "reprocess", "Owner/Repo", "34", "--json"],
        );
        assert_success(&output);
        let envelope = parse_json(&output);
        assert_eq!(envelope["payload"]["previous_generation"], 1);
        assert_eq!(envelope["payload"]["new_generation"], 2);
        let store = open_store(&dir, backend);
        let snap = store.review_queue_snapshot().unwrap();
        assert_eq!(snap.entries.len(), 1, "exactly one seeded entry");
        let entry = snap.entries.values().next().unwrap().clone();
        assert_eq!(entry.phase, ReviewPhase::Queued);
        assert_eq!(entry.review_generation, 2);
        assert!(entry.blocked_source.is_none());
        assert!(entry.blocked_recovery_hint.is_none());
    }
}
