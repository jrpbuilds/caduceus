//! PR-A1a pins L01–L60: additive Check Runs state machine.
//!
//! Pure FSM transitions (conclusion rows, retry budget, adopt
//! recovery, orphan sweep), JSON serde-default persistence
//! (envelope stays v1), SQLite v11→v12 conditional migration, and
//! backend parity — per `docs/spec/caduceus-3.md`
//! §Check lifecycle (R26, rulings 2026-12-21). Outcome derivation
//! is PR-A1c's; these pins take constructed outcomes as given.

use caduceus::error::CaduceusError;
use caduceus::migrate_to_sqlite::{migrate_to_sqlite, LockPolicy, SqliteMigrationOutcome};
use caduceus::review::{
    check_title_for, orphan_disposition, transition, CheckConclusion, CheckEffect, CheckEvent,
    CheckFields, CheckLaneErrorClass, CheckOutcome, CheckState, ConclusionMap, ExternalReason,
    PublicationState, RepositoryId, ReviewState, ReviewTarget,
};
use caduceus::state::review::{
    parse_review_state_map, review_state_key, serialize_review_state_map, EnqueueReason,
    ReviewStateMap, ReviewStore,
};
use caduceus::store::{
    assert_registry_wellformed, open, open_in, sqlite_migration_chain, SCHEMA_VERSION,
};
use chrono::{DateTime, Duration, TimeZone, Utc};
use rusqlite::{params, Connection};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

// ---------------------------------------------------------------------------
// Fixtures / helpers
// ---------------------------------------------------------------------------

const SHA_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SHA_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const SHA_C: &str = "cccccccccccccccccccccccccccccccccccccccc";

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 21, 12, 0, 0).unwrap()
}

fn map() -> ConclusionMap {
    ConclusionMap::default()
}

fn never_started() -> CheckFields {
    CheckFields::default()
}

fn queued(head_sha: &str, generation: u64) -> CheckFields {
    CheckFields {
        check_state: CheckState::Queued,
        check_head_sha: Some(head_sha.to_string()),
        check_review_generation: Some(generation),
        ..CheckFields::default()
    }
}

fn running(head_sha: &str, generation: u64, run_id: u64) -> CheckFields {
    CheckFields {
        check_state: CheckState::Running,
        check_head_sha: Some(head_sha.to_string()),
        check_run_id: Some(run_id),
        check_review_generation: Some(generation),
        ..CheckFields::default()
    }
}

fn complete(outcome: CheckOutcome, has_fail: bool, generation: u64) -> CheckEvent {
    CheckEvent::Complete {
        outcome,
        has_fail,
        generation,
        now: now(),
    }
}

fn lane_failure(
    class: CheckLaneErrorClass,
    retry_after: Option<Duration>,
    generation: u64,
) -> CheckEvent {
    CheckEvent::LaneFailure {
        class,
        retry_after,
        generation,
        now: now(),
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let dir = std::env::temp_dir().join(format!(
        "check-state-machine-{tag}-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn repo() -> RepositoryId {
    RepositoryId {
        owner: "ownerone".to_string(),
        repo: "repoone".to_string(),
    }
}

fn target(head_sha: &str) -> ReviewTarget {
    ReviewTarget {
        repository: repo(),
        pull_request: 42,
        head_sha: head_sha.to_string(),
        base_sha: SHA_C.to_string(),
        base_ref: "main".to_string(),
        merge_base: SHA_B.to_string(),
    }
}

/// A `ReviewState` carrying the given check fields (generation 2,
/// publication preset so isolation asserts have something to hold).
fn state_with(fields: &CheckFields) -> ReviewState {
    let mut state = ReviewState::new(repo(), 42, 2);
    state.publication_state = PublicationState::FailedRetryable;
    state.publication_attempt_count = 4;
    state.next_publish_at = Some(now());
    state.last_publish_error = Some("sticky boom".to_string());
    state.sticky_comment_id = Some(9001);
    fields.apply_to(&mut state);
    state
}

fn assert_publication_untouched(state: &ReviewState) {
    assert_eq!(state.publication_state, PublicationState::FailedRetryable);
    assert_eq!(state.publication_attempt_count, 4);
    assert_eq!(state.next_publish_at, Some(now()));
    assert_eq!(state.last_publish_error.as_deref(), Some("sticky boom"));
    assert_eq!(state.sticky_comment_id, Some(9001));
}

fn assert_check_defaults(state: &ReviewState) {
    assert_eq!(state.check_state, CheckState::NeverStarted);
    assert_eq!(state.check_head_sha, None);
    assert_eq!(state.check_run_id, None);
    assert_eq!(state.check_conclusion, None);
    assert_eq!(state.check_last_error, None);
    assert_eq!(state.check_last_error_class, None);
    assert_eq!(state.check_attempt_count, 0);
    assert_eq!(state.check_next_attempt_at, None);
}

/// One pre-A1a `review_state.json` row (no `check_*` keys), exactly
/// the fields a pre-A1a binary emits.
fn pre_field_row_json(owner: &str, repo_name: &str, pr: u64, generation: u64) -> String {
    format!(
        r#"{{"repository":{{"owner":"{owner}","repo":"{repo_name}"}},"pull_request":{pr},"last_reviewed_head_sha":null,"last_verdict":null,"last_reviewed_at":null,"sticky_comment_id":null,"last_run_id":null,"review_generation":{generation},"publication_state":"pending","publication_attempt_count":0,"next_publish_at":null,"last_publish_error":null}}"#
    )
}

fn pre_field_envelope(rows: &[(&str, String)]) -> String {
    let entries: Vec<String> = rows
        .iter()
        .map(|(key, row)| format!(r#""{key}":{row}"#))
        .collect();
    format!(r#"{{"version":1,"states":{{{}}}}}"#, entries.join(","))
}

// ---------------------------------------------------------------------------
// L01–L14: conclusion rows (state, conclusion, effect, title)
// ---------------------------------------------------------------------------

#[test]
fn conclusion_row01_pass_clean() {
    let (fields, effect) = transition(
        &running(SHA_A, 1, 42),
        &complete(CheckOutcome::PassClean { findings: 0 }, false, 1),
        &map(),
    );
    assert_eq!(fields.check_state, CheckState::Completed);
    assert_eq!(fields.check_conclusion, Some(CheckConclusion::Success));
    assert_eq!(
        effect,
        CheckEffect::CompletePatch {
            conclusion: CheckConclusion::Success,
            title: "Pass — 0 findings".to_string(),
        }
    );
}

#[test]
fn conclusion_row02_pass_warnings() {
    let (fields, effect) = transition(
        &running(SHA_A, 1, 42),
        &complete(CheckOutcome::PassWarnings { findings: 3 }, false, 1),
        &map(),
    );
    assert_eq!(fields.check_state, CheckState::Completed);
    // Ruled 2026-12-21 (J-1, R25 exception): neutral.
    assert_eq!(fields.check_conclusion, Some(CheckConclusion::Neutral));
    assert_eq!(
        fields.check_conclusion,
        Some(map().pass_warnings),
        "conclusion must come from the map"
    );
    assert_eq!(
        effect,
        CheckEffect::CompletePatch {
            conclusion: CheckConclusion::Neutral,
            title: "Pass with warnings — 3 finding(s)".to_string(),
        }
    );
}

#[test]
fn conclusion_row03_fail() {
    let (fields, effect) = transition(
        &running(SHA_A, 1, 42),
        &complete(CheckOutcome::Fail { blocking: 2 }, true, 1),
        &map(),
    );
    assert_eq!(fields.check_state, CheckState::Completed);
    assert_eq!(fields.check_conclusion, Some(CheckConclusion::Failure));
    assert_eq!(
        effect,
        CheckEffect::CompletePatch {
            conclusion: CheckConclusion::Failure,
            title: "Fail — 2 blocking finding(s)".to_string(),
        }
    );
}

#[test]
fn conclusion_row04_partial() {
    let (fields, effect) = transition(
        &running(SHA_A, 1, 42),
        &complete(
            CheckOutcome::Partial {
                verdict_word: "pass".to_string(),
                findings: 5,
            },
            false,
            1,
        ),
        &map(),
    );
    assert_eq!(fields.check_state, CheckState::Completed);
    assert_eq!(
        fields.check_conclusion,
        Some(map().pass_warnings),
        "partial without Fail inherits the pass-warnings conclusion"
    );
    assert_eq!(
        effect,
        CheckEffect::CompletePatch {
            conclusion: fields.check_conclusion.unwrap(),
            title: "Partial — pass".to_string(),
        }
    );
}

#[test]
fn conclusion_row05_degraded() {
    let (fields, effect) = transition(
        &running(SHA_A, 1, 42),
        &complete(
            CheckOutcome::Degraded {
                verdict_word: "pass".to_string(),
            },
            false,
            1,
        ),
        &map(),
    );
    assert_eq!(fields.check_state, CheckState::Completed);
    assert_eq!(
        fields.check_conclusion,
        Some(map().degraded),
        "degraded conclusion comes from the map (ruled neutral)"
    );
    assert_eq!(
        effect,
        CheckEffect::CompletePatch {
            conclusion: CheckConclusion::Neutral,
            title: "Degraded — pass".to_string(),
        }
    );
}

#[test]
fn conclusion_row06_provisional() {
    let input = running(SHA_A, 1, 42);
    let (fields, effect) = transition(
        &input,
        &complete(CheckOutcome::Provisional, false, 1),
        &map(),
    );
    assert_eq!(fields, input, "provisional publishes nothing");
    assert_eq!(fields.check_state, CheckState::Running);
    assert_eq!(fields.check_conclusion, None);
    assert_eq!(effect, CheckEffect::None);
}

#[test]
fn conclusion_row07_execution_error() {
    let (fields, effect) = transition(
        &running(SHA_A, 1, 42),
        &complete(CheckOutcome::ExecutionError, false, 1),
        &map(),
    );
    assert_eq!(fields.check_conclusion, Some(map().execution_error));
    assert_eq!(fields.check_conclusion, Some(CheckConclusion::Failure));
    assert_eq!(
        effect,
        CheckEffect::CompletePatch {
            conclusion: CheckConclusion::Failure,
            title: "Error — review did not complete".to_string(),
        }
    );
}

#[test]
fn conclusion_row08_skipped() {
    let (fields, effect) = transition(
        &running(SHA_A, 1, 42),
        &complete(CheckOutcome::Skipped, false, 1),
        &map(),
    );
    assert_eq!(fields.check_state, CheckState::Completed);
    assert_eq!(
        fields.check_conclusion,
        Some(CheckConclusion::Neutral),
        "Skipped is neutral (R25), never map-driven"
    );
    assert_eq!(
        effect,
        CheckEffect::CompletePatch {
            conclusion: CheckConclusion::Neutral,
            title: "Skipped".to_string(),
        }
    );
}

#[test]
fn conclusion_row09_superseded_queued() {
    let (fields, effect) = transition(
        &queued(SHA_A, 1),
        &CheckEvent::Supersede {
            successor_head_sha: Some(SHA_B.to_string()),
            generation: 1,
        },
        &map(),
    );
    assert_eq!(fields.check_state, CheckState::Superseded);
    assert_eq!(fields.check_run_id, None, "no GitHub object existed");
    assert_eq!(fields.check_conclusion, None);
    assert_eq!(effect, CheckEffect::LocalTerminal);
}

#[test]
fn conclusion_row10_superseded_running() {
    let (fields, effect) = transition(
        &running(SHA_A, 1, 42),
        &CheckEvent::Supersede {
            successor_head_sha: Some(SHA_B.to_string()),
            generation: 1,
        },
        &map(),
    );
    assert_eq!(fields.check_state, CheckState::Superseded);
    assert_eq!(
        fields.check_conclusion,
        Some(map().superseded_running),
        "ruled neutral (cancelled rejected 2026-12-21)"
    );
    assert_eq!(
        effect,
        CheckEffect::CompleteSuperseded {
            conclusion: CheckConclusion::Neutral,
            successor_head_sha: Some(SHA_B.to_string()),
        }
    );
}

#[test]
fn conclusion_row11_operator_cancel() {
    let (fields, effect) = transition(
        &running(SHA_A, 1, 42),
        &CheckEvent::OperatorCancel { generation: 1 },
        &map(),
    );
    assert_eq!(fields.check_state, CheckState::Completed);
    assert_eq!(fields.check_conclusion, Some(CheckConclusion::Cancelled));
    assert_eq!(
        effect,
        CheckEffect::CompletePatch {
            conclusion: CheckConclusion::Cancelled,
            title: "Cancelled".to_string(),
        }
    );
}

#[test]
fn conclusion_row12_deadline() {
    let (fields, effect) = transition(
        &running(SHA_A, 1, 42),
        &CheckEvent::DeadlineExceeded {
            generation: 1,
            now: now(),
        },
        &map(),
    );
    assert_eq!(fields.check_state, CheckState::Completed);
    assert_eq!(fields.check_conclusion, Some(CheckConclusion::TimedOut));
    assert_eq!(
        effect,
        CheckEffect::CompletePatch {
            conclusion: CheckConclusion::TimedOut,
            title: "Timed out".to_string(),
        }
    );
}

#[test]
fn partial_with_fail_is_failure() {
    // Hard rule: partial never overrides Fail — the FSM re-checks
    // has_fail even when A1c misconstructs the outcome.
    let (fields, effect) = transition(
        &running(SHA_A, 1, 42),
        &complete(
            CheckOutcome::Partial {
                verdict_word: "pass".to_string(),
                findings: 9,
            },
            true,
            1,
        ),
        &map(),
    );
    assert_eq!(fields.check_state, CheckState::Completed);
    assert_eq!(fields.check_conclusion, Some(CheckConclusion::Failure));
    assert_eq!(
        effect,
        CheckEffect::CompletePatch {
            conclusion: CheckConclusion::Failure,
            title: "Partial — pass".to_string(),
        }
    );
}

#[test]
fn conclusion_map_flip() {
    // J-1 placeholders stay isolated in the map: flipping rulings
    // changes conclusions without touching FSM code/constants.
    let flipped = ConclusionMap {
        pass_warnings: CheckConclusion::Success,
        degraded: CheckConclusion::Failure,
        execution_error: CheckConclusion::Neutral,
        superseded_running: CheckConclusion::Cancelled,
    };
    let (fields, effect) = transition(
        &running(SHA_A, 1, 42),
        &complete(CheckOutcome::PassWarnings { findings: 3 }, false, 1),
        &flipped,
    );
    assert_eq!(fields.check_conclusion, Some(CheckConclusion::Success));
    assert_eq!(
        effect,
        CheckEffect::CompletePatch {
            conclusion: CheckConclusion::Success,
            title: "Pass with warnings — 3 finding(s)".to_string(),
        }
    );

    let (fields, effect) = transition(
        &running(SHA_A, 1, 42),
        &CheckEvent::Supersede {
            successor_head_sha: Some(SHA_B.to_string()),
            generation: 1,
        },
        &flipped,
    );
    assert_eq!(fields.check_state, CheckState::Superseded);
    assert_eq!(fields.check_conclusion, Some(CheckConclusion::Cancelled));
    assert_eq!(
        effect,
        CheckEffect::CompleteSuperseded {
            conclusion: CheckConclusion::Cancelled,
            successor_head_sha: Some(SHA_B.to_string()),
        }
    );
}

// ---------------------------------------------------------------------------
// L15–L28: intent / create / idempotence / reset transitions
// ---------------------------------------------------------------------------

#[test]
fn pre_field_json_decodes_never_started() {
    let text = pre_field_envelope(&[(
        "ownerone/repoone#7",
        pre_field_row_json("ownerone", "repoone", 7, 3),
    )]);
    let parsed = parse_review_state_map(&text).expect("pre-field row must decode");
    let row = &parsed.states["ownerone/repoone#7"];
    assert_check_defaults(row);
    assert_eq!(row.check_review_generation, None);
}

#[test]
fn record_intent_never_started_to_queued() {
    let (fields, effect) = transition(
        &never_started(),
        &CheckEvent::RecordIntent {
            head_sha: SHA_A.to_string(),
            generation: 1,
        },
        &map(),
    );
    assert_eq!(fields.check_state, CheckState::Queued);
    assert_eq!(fields.check_head_sha.as_deref(), Some(SHA_A));
    assert_eq!(fields.check_review_generation, Some(1));
    assert_eq!(fields.check_run_id, None);
    assert_eq!(fields.check_conclusion, None);
    assert_eq!(effect, CheckEffect::None);
}

#[test]
fn record_intent_on_running_is_noop() {
    let input = running(SHA_A, 1, 42);
    let (fields, effect) = transition(
        &input,
        &CheckEvent::RecordIntent {
            head_sha: SHA_A.to_string(),
            generation: 1,
        },
        &map(),
    );
    assert_eq!(fields, input);
    assert_eq!(effect, CheckEffect::None, "finalize-twice never re-creates");
}

#[test]
fn record_intent_stale_rejected() {
    let input = queued(SHA_A, 2);
    let (fields, effect) = transition(
        &input,
        &CheckEvent::RecordIntent {
            head_sha: SHA_A.to_string(),
            generation: 1,
        },
        &map(),
    );
    assert_eq!(fields, input);
    assert_eq!(effect, CheckEffect::RejectStale);
}

#[test]
fn created_queued_to_running() {
    let (fields, effect) = transition(
        &queued(SHA_A, 1),
        &CheckEvent::Created {
            run_id: 42,
            head_sha: SHA_A.to_string(),
            generation: 1,
        },
        &map(),
    );
    assert_eq!(fields.check_state, CheckState::Running);
    assert_eq!(fields.check_run_id, Some(42));
    assert_eq!(fields.check_conclusion, None);
    assert_eq!(effect, CheckEffect::PersistThenPublish);
}

#[test]
fn adopted_queued_to_running() {
    let (created_fields, created_effect) = transition(
        &queued(SHA_A, 1),
        &CheckEvent::Created {
            run_id: 42,
            head_sha: SHA_A.to_string(),
            generation: 1,
        },
        &map(),
    );
    let (adopted_fields, adopted_effect) = transition(
        &queued(SHA_A, 1),
        &CheckEvent::Adopted {
            run_id: 42,
            head_sha: SHA_A.to_string(),
            generation: 1,
        },
        &map(),
    );
    assert_eq!(adopted_fields, created_fields);
    assert_eq!(adopted_effect, created_effect);
}

#[test]
fn adopted_running_same_run_is_idempotent() {
    // Lost create response: the row is already Running with
    // the discovered run bound; re-adopting it is a no-op,
    // never a permanent rejection that strands the run.
    let running = running(SHA_A, 1, 42);
    let (fields, effect) = transition(
        &running,
        &CheckEvent::Adopted {
            run_id: 42,
            head_sha: SHA_A.to_string(),
            generation: 1,
        },
        &map(),
    );
    assert_eq!(fields, running, "idempotent adopt returns input unchanged");
    assert_eq!(effect, CheckEffect::None);
}

#[test]
fn adopted_running_different_run_rejected() {
    let running = running(SHA_A, 1, 42);
    let (fields, effect) = transition(
        &running,
        &CheckEvent::Adopted {
            run_id: 43,
            head_sha: SHA_A.to_string(),
            generation: 1,
        },
        &map(),
    );
    assert_eq!(fields, running);
    assert_eq!(effect, CheckEffect::RejectStale);
}

#[test]
fn created_head_mismatch_rejected() {
    let input = queued(SHA_A, 1);
    let (fields, effect) = transition(
        &input,
        &CheckEvent::Created {
            run_id: 42,
            head_sha: SHA_B.to_string(),
            generation: 1,
        },
        &map(),
    );
    assert_eq!(fields, input, "mismatch returns input unchanged");
    assert_eq!(effect, CheckEffect::RejectStale);
}

#[test]
fn complete_from_queued_create_first() {
    let input = queued(SHA_A, 1);
    let (fields, effect) = transition(
        &input,
        &complete(CheckOutcome::Fail { blocking: 1 }, true, 1),
        &map(),
    );
    assert_eq!(fields, input);
    assert_eq!(fields.check_conclusion, None);
    assert_eq!(effect, CheckEffect::CreateFirst);
}

#[test]
fn complete_twice_idempotent() {
    let (completed, _) = transition(
        &running(SHA_A, 1, 42),
        &complete(CheckOutcome::Fail { blocking: 1 }, true, 1),
        &map(),
    );
    let (fields, effect) = transition(
        &completed,
        &complete(CheckOutcome::PassClean { findings: 0 }, false, 1),
        &map(),
    );
    assert_eq!(fields, completed);
    assert_eq!(effect, CheckEffect::None);
}

#[test]
fn supersede_terminal_noop() {
    let (completed, _) = transition(
        &running(SHA_A, 1, 42),
        &complete(CheckOutcome::PassClean { findings: 0 }, false, 1),
        &map(),
    );
    let (fields, effect) = transition(
        &completed,
        &CheckEvent::Supersede {
            successor_head_sha: Some(SHA_B.to_string()),
            generation: 1,
        },
        &map(),
    );
    assert_eq!(fields, completed);
    assert_eq!(effect, CheckEffect::None);
}

#[test]
fn cancel_from_queued_local() {
    // G-3 resolved per spec: operator-cancel pre-create is a
    // local-only terminal (no GitHub object).
    let (fields, effect) = transition(
        &queued(SHA_A, 1),
        &CheckEvent::OperatorCancel { generation: 1 },
        &map(),
    );
    assert_eq!(fields.check_state, CheckState::Superseded);
    assert_eq!(fields.check_conclusion, None);
    assert_eq!(effect, CheckEffect::LocalTerminal);
}

#[test]
fn deadline_from_queued_create_first() {
    // G-2 resolved per spec: from queued the deadline path is
    // create-first-then-complete, never a silent local drop.
    let input = queued(SHA_A, 1);
    let (fields, effect) = transition(
        &input,
        &CheckEvent::DeadlineExceeded {
            generation: 1,
            now: now(),
        },
        &map(),
    );
    assert_eq!(fields, input);
    assert_eq!(effect, CheckEffect::CreateFirst);
}

#[test]
fn reset_for_generation_clears() {
    let mut full = running(SHA_A, 1, 42);
    full.check_conclusion = None;
    full.check_last_error = Some("boom".to_string());
    full.check_last_error_class = Some(CheckLaneErrorClass::Retryable);
    full.check_attempt_count = 2;
    full.check_next_attempt_at = Some(now());
    let mut state = state_with(&full);

    let (fields, effect) = transition(
        &full,
        &CheckEvent::ResetForGeneration { generation: 2 },
        &map(),
    );
    assert_eq!(effect, CheckEffect::None);
    fields.apply_to(&mut state);
    assert_check_defaults(&state);
    assert_eq!(
        state.check_review_generation,
        Some(2),
        "gen bound, rest cleared"
    );
    assert_publication_untouched(&state);
}

#[test]
fn stale_generation_complete_rejected() {
    let input = running(SHA_A, 2, 42);
    let (fields, effect) = transition(
        &input,
        &complete(CheckOutcome::PassClean { findings: 0 }, false, 1),
        &map(),
    );
    assert_eq!(fields, input);
    assert_eq!(effect, CheckEffect::RejectStale);
}

// ---------------------------------------------------------------------------
// L29–L43: orphan sweep, retry budget, error taxonomy, invalidation
// ---------------------------------------------------------------------------

#[test]
fn orphan_sweep_running() {
    assert_eq!(
        orphan_disposition(&running(SHA_A, 1, 42), &map()),
        CheckEffect::CompleteSuperseded {
            conclusion: map().superseded_running,
            successor_head_sha: None,
        }
    );
}

#[test]
fn orphan_sweep_other_states() {
    assert_eq!(
        orphan_disposition(&queued(SHA_A, 1), &map()),
        CheckEffect::CreateFirst
    );
    let (completed, _) = transition(
        &running(SHA_A, 1, 42),
        &complete(CheckOutcome::Skipped, false, 1),
        &map(),
    );
    assert_eq!(orphan_disposition(&completed, &map()), CheckEffect::None);
    let mut abandoned = running(SHA_A, 1, 42);
    abandoned.check_state = CheckState::Abandoned;
    assert_eq!(orphan_disposition(&abandoned, &map()), CheckEffect::None);
    assert_eq!(
        orphan_disposition(&never_started(), &map()),
        CheckEffect::None
    );
    let mut superseded = running(SHA_A, 1, 42);
    superseded.check_state = CheckState::Superseded;
    assert_eq!(orphan_disposition(&superseded, &map()), CheckEffect::None);
}

#[test]
fn retryable_first_backoff_1s() {
    let (fields, effect) = transition(
        &running(SHA_A, 1, 42),
        &lane_failure(CheckLaneErrorClass::Retryable, None, 1),
        &map(),
    );
    assert_eq!(fields.check_state, CheckState::Running);
    assert_eq!(fields.check_attempt_count, 1);
    assert_eq!(
        fields.check_next_attempt_at,
        Some(now() + Duration::seconds(1))
    );
    assert_eq!(
        effect,
        CheckEffect::RetryScheduled {
            next_attempt_at: now() + Duration::seconds(1),
        }
    );
}

#[test]
fn retryable_second_honours_retry_after() {
    let mut input = running(SHA_A, 1, 42);
    input.check_attempt_count = 1;
    let (fields, effect) = transition(
        &input,
        &lane_failure(
            CheckLaneErrorClass::Retryable,
            Some(Duration::seconds(30)),
            1,
        ),
        &map(),
    );
    assert_eq!(
        fields.check_attempt_count, 1,
        "typed rate-limit waits do not consume MAX_ATTEMPTS"
    );
    assert_eq!(
        fields.check_next_attempt_at,
        Some(now() + Duration::seconds(30)),
        "Retry-After wins over the 4s backoff floor"
    );
    assert_eq!(
        effect,
        CheckEffect::RetryScheduled {
            next_attempt_at: now() + Duration::seconds(30),
        }
    );
}

#[test]
fn retry_after_honours_reset_below_hour_cap() {
    // Arrangement note: starts at attempt 1; a typed rate-limit
    // wait does not consume the attempt budget.
    let mut input = running(SHA_A, 1, 42);
    input.check_attempt_count = 1;
    let (fields, effect) = transition(
        &input,
        &lane_failure(
            CheckLaneErrorClass::Retryable,
            Some(Duration::seconds(120)),
            1,
        ),
        &map(),
    );
    assert_eq!(fields.check_attempt_count, 1);
    assert_eq!(
        fields.check_next_attempt_at,
        Some(now() + Duration::seconds(120)),
        "Retry-After of 120s is honoured (cap is 3600s)"
    );
    assert_eq!(
        effect,
        CheckEffect::RetryScheduled {
            next_attempt_at: now() + Duration::seconds(120),
        }
    );
}

#[test]
fn retry_after_capped_3600s() {
    let mut input = running(SHA_A, 1, 42);
    input.check_attempt_count = 2;
    let (fields, effect) = transition(
        &input,
        &lane_failure(
            CheckLaneErrorClass::Retryable,
            Some(Duration::seconds(7200)),
            1,
        ),
        &map(),
    );
    assert_eq!(
        fields.check_state,
        CheckState::Running,
        "rate-limit window must not abandon the lane"
    );
    assert_eq!(fields.check_attempt_count, 2);
    assert_eq!(
        fields.check_next_attempt_at,
        Some(now() + Duration::seconds(3600)),
        "Retry-After capped at 3600s"
    );
    assert_eq!(
        effect,
        CheckEffect::RetryScheduled {
            next_attempt_at: now() + Duration::seconds(3600),
        }
    );
}

#[test]
fn retry_budget_exhausted_abandons() {
    let mut input = running(SHA_A, 1, 42);
    input.check_attempt_count = 2;
    let mut state = state_with(&input);
    let (fields, effect) = transition(
        &input,
        &lane_failure(CheckLaneErrorClass::Retryable, None, 1),
        &map(),
    );
    assert_eq!(fields.check_state, CheckState::Abandoned);
    assert_eq!(fields.check_attempt_count, 3);
    assert_eq!(fields.check_next_attempt_at, None);
    assert_eq!(effect, CheckEffect::AbandonLane);
    fields.apply_to(&mut state);
    assert_publication_untouched(&state);
}

#[test]
fn forbidden_abandons_immediately() {
    let (fields, effect) = transition(
        &running(SHA_A, 1, 42),
        &lane_failure(CheckLaneErrorClass::Forbidden, None, 1),
        &map(),
    );
    assert_eq!(fields.check_state, CheckState::Abandoned);
    assert_eq!(
        fields.check_last_error_class,
        Some(CheckLaneErrorClass::Forbidden)
    );
    assert_eq!(fields.check_next_attempt_at, None, "no retry stamp");
    assert_eq!(effect, CheckEffect::AbandonLane);
}

#[test]
fn validation_abandons_immediately() {
    let (fields, effect) = transition(
        &running(SHA_A, 1, 42),
        &lane_failure(CheckLaneErrorClass::Validation, None, 1),
        &map(),
    );
    assert_eq!(fields.check_state, CheckState::Abandoned);
    assert_eq!(
        fields.check_last_error_class,
        Some(CheckLaneErrorClass::Validation)
    );
    assert_eq!(fields.check_next_attempt_at, None);
    assert_eq!(effect, CheckEffect::AbandonLane);
}

#[test]
fn unauthorized_refresh_then_retry() {
    let (first, first_effect) = transition(
        &running(SHA_A, 1, 42),
        &lane_failure(CheckLaneErrorClass::Unauthorized, None, 1),
        &map(),
    );
    assert_eq!(first.check_state, CheckState::Running);
    assert_eq!(first.check_attempt_count, 1);
    assert_eq!(first_effect, CheckEffect::RefreshTokenThenRetry);

    let (second, second_effect) = transition(
        &first,
        &lane_failure(CheckLaneErrorClass::Unauthorized, None, 1),
        &map(),
    );
    assert_eq!(second.check_state, CheckState::Abandoned);
    assert_eq!(second_effect, CheckEffect::AbandonLane);
}

fn not_found_state() -> CheckFields {
    let (fields, effect) = transition(
        &running(SHA_A, 1, 42),
        &lane_failure(CheckLaneErrorClass::NotFound, None, 1),
        &map(),
    );
    assert_eq!(effect, CheckEffect::AdoptOnce);
    fields
}

#[test]
fn not_found_adopt_once() {
    let fields = not_found_state();
    assert_eq!(fields.check_state, CheckState::Running);
    assert_eq!(fields.check_attempt_count, 1);
    assert_eq!(
        fields.check_last_error_class,
        Some(CheckLaneErrorClass::NotFound)
    );
    assert_eq!(
        fields.check_run_id,
        Some(42),
        "run binding retained for adopt"
    );
    assert_eq!(fields.check_next_attempt_at, None);
}

#[test]
fn adopt_missed_requeues_create() {
    let (fields, effect) = transition(
        &not_found_state(),
        &CheckEvent::AdoptMissed { generation: 1 },
        &map(),
    );
    assert_eq!(fields.check_state, CheckState::Queued);
    assert_eq!(fields.check_run_id, None);
    assert_eq!(fields.check_head_sha.as_deref(), Some(SHA_A));
    assert_eq!(fields.check_review_generation, Some(1));
    assert_eq!(
        fields.check_last_error_class,
        Some(CheckLaneErrorClass::NotFound),
        "NotFound marker retained as the recreate-once count"
    );
    assert_eq!(effect, CheckEffect::CreateFirst);
}

#[test]
fn second_not_found_abandons() {
    let (requeued, _) = transition(
        &not_found_state(),
        &CheckEvent::AdoptMissed { generation: 1 },
        &map(),
    );
    let (fields, effect) = transition(
        &requeued,
        &CheckEvent::AdoptMissed { generation: 1 },
        &map(),
    );
    assert_eq!(fields.check_state, CheckState::Abandoned);
    assert_eq!(effect, CheckEffect::AbandonLane);
}

#[test]
fn supersede_failure_retries_in_budget() {
    // A supersede-complete failure is a lane failure inside the
    // same budget: the row stays Running until the supersede lands.
    let (fields, effect) = transition(
        &running(SHA_A, 1, 42),
        &lane_failure(CheckLaneErrorClass::Retryable, None, 1),
        &map(),
    );
    assert_eq!(
        fields.check_state,
        CheckState::Running,
        "not Superseded before the upstream complete lands"
    );
    assert_eq!(fields.check_attempt_count, 1);
    assert!(matches!(effect, CheckEffect::RetryScheduled { .. }));
}

#[test]
fn external_closed_supersedes_running() {
    let (fields, effect) = transition(
        &running(SHA_A, 1, 42),
        &CheckEvent::ExternalInvalidation {
            reason: ExternalReason::ClosedMerged,
            generation: 1,
        },
        &map(),
    );
    assert_eq!(fields.check_state, CheckState::Superseded);
    assert_eq!(
        effect,
        CheckEffect::CompleteSuperseded {
            conclusion: map().superseded_running,
            successor_head_sha: None,
        }
    );
}

#[test]
fn external_force_push_invalidates() {
    let (queued_fields, queued_effect) = transition(
        &queued(SHA_A, 1),
        &CheckEvent::ExternalInvalidation {
            reason: ExternalReason::ForcePush,
            generation: 1,
        },
        &map(),
    );
    assert_eq!(queued_fields.check_state, CheckState::Superseded);
    assert_eq!(queued_effect, CheckEffect::LocalTerminal);

    let (running_fields, running_effect) = transition(
        &running(SHA_A, 1, 42),
        &CheckEvent::ExternalInvalidation {
            reason: ExternalReason::ForcePush,
            generation: 1,
        },
        &map(),
    );
    assert_eq!(running_fields.check_state, CheckState::Superseded);
    assert!(matches!(
        running_effect,
        CheckEffect::CompleteSuperseded { .. }
    ));
}

// ---------------------------------------------------------------------------
// L44–L48: JSON persistence
// ---------------------------------------------------------------------------

#[test]
fn json_pre_field_fixture_decode() {
    let text = pre_field_envelope(&[
        (
            "ownerone/repoone#7",
            pre_field_row_json("ownerone", "repoone", 7, 3),
        ),
        (
            "ownerone/repoone#8",
            pre_field_row_json("ownerone", "repoone", 8, 1),
        ),
    ]);
    let parsed = parse_review_state_map(&text).expect("pre-field fixture must decode");
    assert_eq!(parsed.version, 1, "envelope stays v1");
    for key in ["ownerone/repoone#7", "ownerone/repoone#8"] {
        let row = &parsed.states[key];
        assert_check_defaults(row);
        assert_eq!(row.check_review_generation, None);
    }
}

#[test]
fn json_defaults_skipped_on_serialize() {
    let row = state_with(&never_started());
    let key = review_state_key(&row.repository, row.pull_request);
    let map_doc = ReviewStateMap {
        version: 1,
        states: BTreeMap::from([(key.clone(), row)]),
    };
    let text = serialize_review_state_map(&map_doc).unwrap();
    assert!(
        !text.contains("check_"),
        "untouched rows keep the pre-A1a wire shape: {text}"
    );
    let back = parse_review_state_map(&text).unwrap();
    assert_eq!(back.states[&key], map_doc.states[&key]);
}

fn full_check_state() -> ReviewState {
    let fields = CheckFields {
        check_state: CheckState::Completed,
        check_head_sha: Some(SHA_A.to_string()),
        check_run_id: Some(4242),
        check_review_generation: Some(2),
        check_conclusion: Some(CheckConclusion::Success),
        check_last_error: Some("boom".to_string()),
        check_last_error_class: Some(CheckLaneErrorClass::Retryable),
        check_attempt_count: 3,
        check_next_attempt_at: Some(now()),
    };
    state_with(&fields)
}

#[test]
fn json_nondefault_roundtrip() {
    let row = full_check_state();
    let key = review_state_key(&row.repository, row.pull_request);
    let map_doc = ReviewStateMap {
        version: 1,
        states: BTreeMap::from([(key.clone(), row.clone())]),
    };
    let text = serialize_review_state_map(&map_doc).unwrap();
    assert!(
        text.contains("\"check_state\":\"completed\""),
        "got: {text}"
    );
    let back = parse_review_state_map(&text).unwrap();
    assert_eq!(back.states[&key], row, "field-for-field equality");
}

#[test]
fn json_unknown_field_and_envelope_rejected() {
    let mut row = pre_field_row_json("ownerone", "repoone", 7, 3);
    row.insert_str(row.len() - 1, r#","bogus":1"#);
    let text = pre_field_envelope(&[("ownerone/repoone#7", row)]);
    assert!(
        parse_review_state_map(&text).is_err(),
        "deny_unknown_fields must stay intact"
    );

    let v2 = format!(
        r#"{{"version":2,"states":{{"ownerone/repoone#7":{}}}}}"#,
        pre_field_row_json("ownerone", "repoone", 7, 3)
    );
    assert!(
        parse_review_state_map(&v2).is_err(),
        "envelope v2 must be rejected in either direction"
    );
}

#[test]
fn corrupt_check_fields_rejected() {
    // Unknown enum label.
    let mut row = pre_field_row_json("ownerone", "repoone", 7, 3);
    row.insert_str(row.len() - 1, r#","check_state":"bogus""#);
    let text = pre_field_envelope(&[("ownerone/repoone#7", row)]);
    assert!(parse_review_state_map(&text).is_err(), "bogus state label");

    // Head SHA over the 64-byte cap.
    let long_head = "h".repeat(65);
    let mut row = pre_field_row_json("ownerone", "repoone", 7, 3);
    row.insert_str(
        row.len() - 1,
        &format!(
            r#","check_state":"queued","check_head_sha":"{long_head}","check_review_generation":3"#
        ),
    );
    let text = pre_field_envelope(&[("ownerone/repoone#7", row)]);
    assert!(parse_review_state_map(&text).is_err(), "65-byte head_sha");

    // Last error over the 4096-byte cap.
    let long_error = "e".repeat(4097);
    let mut row = pre_field_row_json("ownerone", "repoone", 7, 3);
    row.insert_str(
        row.len() - 1,
        &format!(r#","check_state":"abandoned","check_last_error":"{long_error}""#),
    );
    let text = pre_field_envelope(&[("ownerone/repoone#7", row)]);
    assert!(parse_review_state_map(&text).is_err(), "4097-byte error");
}

// ---------------------------------------------------------------------------
// L49–L54: SQLite v12 migration
// ---------------------------------------------------------------------------

const V11_REVIEW_STATE_DDL: &str = "CREATE TABLE review_state (
    owner TEXT NOT NULL, repo TEXT NOT NULL, pull_request INTEGER NOT NULL,
    last_reviewed_head_sha TEXT, last_verdict TEXT, last_published_verdict TEXT,
    last_reviewed_at TEXT, sticky_comment_id INTEGER, last_run_id TEXT,
    review_generation INTEGER NOT NULL DEFAULT 1,
    publication_state TEXT NOT NULL DEFAULT 'pending',
    publication_attempt_count INTEGER NOT NULL DEFAULT 0,
    next_publish_at TEXT, last_publish_error TEXT,
    PRIMARY KEY (owner, repo, pull_request));";

fn raw_db_at_version(dir: &Path, version: i64) -> PathBuf {
    let path = dir.join("state.db");
    let conn = Connection::open(&path).expect("open raw db");
    conn.execute_batch(
        "CREATE TABLE schema_version (version INTEGER NOT NULL, migrated_at TEXT NOT NULL);",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO schema_version (version, migrated_at) VALUES (?1, ?2)",
        params![version, "2026-01-01T00:00:00Z"],
    )
    .unwrap();
    path
}

fn pragma_columns(path: &Path, table: &str) -> Vec<String> {
    let conn = Connection::open(path).expect("open raw for pragma");
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .expect("prepare pragma");
    let cols: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(1))
        .expect("query pragma")
        .filter_map(|c| c.ok())
        .collect();
    drop(stmt);
    drop(conn);
    cols
}

fn assert_check_columns(cols: &[String]) {
    for column in [
        "check_state",
        "check_head_sha",
        "check_run_id",
        "check_review_generation",
        "check_conclusion",
        "check_last_error",
        "check_last_error_class",
        "check_attempt_count",
        "check_next_attempt_at",
    ] {
        assert!(cols.iter().any(|c| c == column), "missing column {column}");
    }
}

fn sqlite_version(path: &Path) -> i64 {
    let conn = Connection::open(path).expect("open raw for version");
    conn.query_row("SELECT MAX(version) FROM schema_version", [], |r| r.get(0))
        .expect("read version")
}

#[test]
fn sqlite_fresh_db_is_v13_with_columns() {
    assert_eq!(SCHEMA_VERSION, 13);
    let dir = temp_dir("fresh-v13");
    let path = dir.join("state.db");
    let conn = open(&path).expect("open fresh db");
    drop(conn);
    assert_eq!(sqlite_version(&path), 13);
    assert_check_columns(&pragma_columns(&path, "review_state"));
}

#[test]
fn sqlite_v11_row_migrates_with_defaults() {
    let dir = temp_dir("v11-to-v12");
    let path = raw_db_at_version(&dir, 11);
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(V11_REVIEW_STATE_DDL).unwrap();
    conn.execute(
        "INSERT INTO review_state (owner, repo, pull_request, review_generation)
         VALUES ('ownerone', 'repoone', 42, 3)",
        [],
    )
    .unwrap();
    drop(conn);

    let conn = open(&path).expect("v11 store must migrate to current");
    drop(conn);
    assert_eq!(sqlite_version(&path), SCHEMA_VERSION);
    let conn = Connection::open(&path).unwrap();
    let (generation, check_state, attempt, run_id): (i64, String, i64, Option<i64>) = conn
        .query_row(
            "SELECT review_generation, check_state, check_attempt_count, check_run_id
             FROM review_state WHERE pull_request = 42",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .expect("row survives migration");
    assert_eq!(generation, 3, "pre-existing columns preserved");
    assert_eq!(check_state, "never_started");
    assert_eq!(attempt, 0);
    assert_eq!(run_id, None);
}

#[test]
fn sqlite_v7_store_chains_to_current() {
    let dir = temp_dir("v7-to-current");
    let path = raw_db_at_version(&dir, 7);
    // v7-era shape: no review_state (lands at v8 via apply_schema).
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "CREATE TABLE queue_entries (issue_key TEXT PRIMARY KEY, phase TEXT NOT NULL);",
    )
    .unwrap();
    drop(conn);

    let conn = open(&path).expect("v7 store must chain to current");
    drop(conn);
    assert_eq!(sqlite_version(&path), SCHEMA_VERSION);
    assert_check_columns(&pragma_columns(&path, "review_state"));
}

#[test]
fn sqlite_partial_v12_columns_idempotent() {
    let dir = temp_dir("partial-v12");
    let path = raw_db_at_version(&dir, 11);
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "CREATE TABLE review_state (
            owner TEXT NOT NULL, repo TEXT NOT NULL, pull_request INTEGER NOT NULL,
            last_reviewed_head_sha TEXT, last_verdict TEXT, last_published_verdict TEXT,
            last_reviewed_at TEXT, sticky_comment_id INTEGER, last_run_id TEXT,
            review_generation INTEGER NOT NULL DEFAULT 1,
            publication_state TEXT NOT NULL DEFAULT 'pending',
            publication_attempt_count INTEGER NOT NULL DEFAULT 0,
            next_publish_at TEXT, last_publish_error TEXT,
            check_state TEXT NOT NULL DEFAULT 'never_started',
            check_run_id INTEGER,
            check_attempt_count INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (owner, repo, pull_request));",
    )
    .unwrap();
    drop(conn);

    let conn = open(&path).expect("partial pre-seed must migrate cleanly");
    drop(conn);
    let conn = open(&path).expect("second open is a no-op");
    drop(conn);
    assert_eq!(sqlite_version(&path), SCHEMA_VERSION);
    assert_check_columns(&pragma_columns(&path, "review_state"));
}

#[test]
fn sqlite_future_version_rejected_explicitly() {
    let dir = temp_dir("future-reject");
    let path = raw_db_at_version(&dir, SCHEMA_VERSION + 1);
    match open(&path) {
        Err(CaduceusError::StoreVersionUnsupported {
            found, supported, ..
        }) => {
            assert_eq!(found, SCHEMA_VERSION + 1);
            assert_eq!(supported, SCHEMA_VERSION);
        }
        other => panic!("expected StoreVersionUnsupported, got: {other:?}"),
    }
}

#[test]
fn migration_chain_ends_at_v13() {
    assert_registry_wellformed().expect("registry must stay well-formed");
    let chain = sqlite_migration_chain();
    let (from, to, _) = chain.last().expect("non-empty chain");
    assert_eq!((*from, *to), (12, 13));
}

// ---------------------------------------------------------------------------
// L55–L60: parity, hybrid shape, enqueue reset, keying, titles, import
// ---------------------------------------------------------------------------

#[test]
fn json_sqlite_parity_roundtrip() {
    let dir = temp_dir("parity");
    let row = full_check_state();
    let key = review_state_key(&row.repository, row.pull_request);
    let map_doc = ReviewStateMap {
        version: 1,
        states: BTreeMap::from([(key.clone(), row.clone())]),
    };
    let text = serialize_review_state_map(&map_doc).unwrap();
    fs::write(dir.join("review_state.json"), &text).unwrap();
    let json_row = parse_review_state_map(&text).unwrap().states[&key].clone();

    migrate_to_sqlite(&dir, false, LockPolicy::Skip, None).expect("import into sqlite");
    let store = ReviewStore::open_sqlite(&dir).expect("open sqlite store");
    let sqlite_row = store
        .review_state(&row.repository, row.pull_request)
        .unwrap()
        .expect("row present in sqlite");

    assert_eq!(sqlite_row.check_state, json_row.check_state);
    assert_eq!(sqlite_row.check_head_sha, json_row.check_head_sha);
    assert_eq!(sqlite_row.check_run_id, json_row.check_run_id);
    assert_eq!(
        sqlite_row.check_review_generation,
        json_row.check_review_generation
    );
    assert_eq!(sqlite_row.check_conclusion, json_row.check_conclusion);
    assert_eq!(sqlite_row.check_last_error, json_row.check_last_error);
    assert_eq!(
        sqlite_row.check_last_error_class,
        json_row.check_last_error_class
    );
    assert_eq!(sqlite_row.check_attempt_count, json_row.check_attempt_count);
    assert_eq!(
        sqlite_row.check_next_attempt_at,
        json_row.check_next_attempt_at
    );
}

#[test]
fn hybrid_empty_sqlite_review_tables() {
    // Probe shape: live DB is SQLite (migrated) while review tables
    // are empty and JSON-owned.
    let dir = temp_dir("hybrid");
    let db_path = dir.join("state.db");
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE schema_version (version INTEGER NOT NULL, migrated_at TEXT NOT NULL);",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO schema_version (version, migrated_at) VALUES (11, '2026-01-01T00:00:00Z')",
            [],
        )
        .unwrap();
        conn.execute_batch(V11_REVIEW_STATE_DDL).unwrap();
    }
    // JSON sidecar carries a Running check row.
    let mut fields = running(SHA_A, 1, 99);
    fields.check_attempt_count = 1;
    let row = state_with(&fields);
    let key = review_state_key(&row.repository, row.pull_request);
    let map_doc = ReviewStateMap {
        version: 1,
        states: BTreeMap::from([(key, row)]),
    };
    fs::write(
        dir.join("review_state.json"),
        serialize_review_state_map(&map_doc).unwrap(),
    )
    .unwrap();

    // Opening the SQLite DB (leases/tick path) migrates it to the
    // current version even though review state is JSON-owned.
    let conn = open_in(&dir).expect("open_in migrates hybrid db");
    drop(conn);
    assert_eq!(sqlite_version(&db_path), SCHEMA_VERSION);
    let conn = Connection::open(&db_path).unwrap();
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM review_state", [], |r| r.get(0))
        .unwrap();
    assert_eq!(count, 0, "sqlite review_state stays empty in hybrid shape");
    drop(conn);

    // The JSON store still owns and serves the row.
    let store = ReviewStore::open(&dir).expect("open json store");
    let loaded = store
        .review_state(&repo(), 42)
        .unwrap()
        .expect("json row present");
    assert_eq!(loaded.check_state, CheckState::Running);
    assert_eq!(loaded.check_run_id, Some(99));
}

#[test]
fn enqueue_generation_bump_resets_check() {
    let dir = temp_dir("enqueue-reset");
    let store = ReviewStore::open(&dir).expect("open json store");
    store
        .enqueue_review_with_reason(&target(SHA_A), EnqueueReason::ExplicitUserRequest)
        .unwrap();
    let mut seeded = store.review_state(&repo(), 42).unwrap().expect("gen1 row");
    let mut fields = running(SHA_A, 1, 777);
    fields.check_last_error = Some("boom".to_string());
    fields.check_last_error_class = Some(CheckLaneErrorClass::Transport);
    fields.check_attempt_count = 2;
    fields.check_next_attempt_at = Some(now());
    fields.apply_to(&mut seeded);
    store.save_review_state(&seeded).unwrap();

    store
        .enqueue_review_with_reason(&target(SHA_B), EnqueueReason::ExplicitUserRequest)
        .unwrap();
    let row = store.review_state(&repo(), 42).unwrap().expect("gen2 row");
    assert_eq!(row.review_generation, 2);
    assert_check_defaults(&row);
    assert_eq!(row.check_review_generation, Some(2));
    assert_eq!(
        row.publication_state,
        PublicationState::Pending,
        "publication reset unchanged"
    );
}

#[test]
fn check_fields_keyed_per_owner_pr() {
    // Same PR number, two owners, different check states — both
    // backends keep the rows independent.
    let row_a = state_with(&queued(SHA_A, 1));
    let mut row_b = state_with(&running(SHA_B, 1, 5));
    row_b.repository = RepositoryId {
        owner: "ownertwo".to_string(),
        repo: "repoone".to_string(),
    };
    let key_a = review_state_key(&row_a.repository, row_a.pull_request);
    let key_b = review_state_key(&row_b.repository, row_b.pull_request);
    assert_ne!(key_a, key_b);

    let map_doc = ReviewStateMap {
        version: 1,
        states: BTreeMap::from([(key_a.clone(), row_a), (key_b.clone(), row_b)]),
    };
    let text = serialize_review_state_map(&map_doc).unwrap();
    let parsed = parse_review_state_map(&text).unwrap();
    assert_eq!(parsed.states[&key_a].check_state, CheckState::Queued);
    assert_eq!(parsed.states[&key_b].check_state, CheckState::Running);
    assert_eq!(parsed.states[&key_b].check_run_id, Some(5));

    let dir = temp_dir("keying");
    fs::write(dir.join("review_state.json"), &text).unwrap();
    migrate_to_sqlite(&dir, false, LockPolicy::Skip, None).expect("import");
    let conn = Connection::open(dir.join("state.db")).unwrap();
    let (state_a, state_b): (String, String) = conn
        .query_row(
            "SELECT (SELECT check_state FROM review_state WHERE owner='ownerone'),
                    (SELECT check_state FROM review_state WHERE owner='ownertwo')",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .expect("both owners persisted independently");
    assert_eq!(state_a, "queued");
    assert_eq!(state_b, "running");
}

#[test]
fn title_truncation_preserves_count() {
    let word = "w".repeat(400);
    let title = check_title_for(
        &CheckOutcome::Partial {
            verdict_word: word.clone(),
            findings: 3,
        },
        &map(),
    );
    assert!(
        title.chars().count() <= 255,
        "chars: {}",
        title.chars().count()
    );
    assert!(title.starts_with("Partial — w"), "prefix intact: {title}");
    assert!(
        word.starts_with(&title["Partial — ".len()..]),
        "tail is a prefix of the word"
    );

    let fail_title = check_title_for(&CheckOutcome::Fail { blocking: 7 }, &map());
    assert_eq!(fail_title, "Fail — 7 blocking finding(s)", "count intact");
}

#[test]
fn import_running_check_row_faithful() {
    let dir = temp_dir("import-fidelity");
    let fields = running(SHA_A, 1, 4242);
    let row = state_with(&fields);
    let key = review_state_key(&row.repository, row.pull_request);
    let map_doc = ReviewStateMap {
        version: 1,
        states: BTreeMap::from([(key, row.clone())]),
    };
    fs::write(
        dir.join("review_state.json"),
        serialize_review_state_map(&map_doc).unwrap(),
    )
    .unwrap();

    let report = migrate_to_sqlite(&dir, false, LockPolicy::Skip, None).expect("first import");
    match &report.outcome {
        SqliteMigrationOutcome::Migrated { review, .. } => {
            assert_eq!(review.state, 1);
        }
        other => panic!("expected Migrated, got {other:?}"),
    }

    let conn = Connection::open(dir.join("state.db")).unwrap();
    let (
        check_state,
        check_head_sha,
        check_run_id,
        check_review_generation,
        check_conclusion,
        check_attempt_count,
    ): (
        String,
        Option<String>,
        Option<i64>,
        Option<i64>,
        Option<String>,
        i64,
    ) = conn
        .query_row(
            "SELECT check_state, check_head_sha, check_run_id, check_review_generation,
                    check_conclusion, check_attempt_count
             FROM review_state WHERE pull_request = 42",
            [],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .expect("imported row readable");
    assert_eq!(check_state, "running");
    assert_eq!(check_head_sha.as_deref(), Some(SHA_A));
    assert_eq!(check_run_id, Some(4242));
    assert_eq!(check_review_generation, Some(1));
    assert_eq!(check_conclusion, None);
    assert_eq!(check_attempt_count, 0);
    drop(conn);

    // Rerun: the non-empty sqlite table is skipped and named.
    let report = migrate_to_sqlite(&dir, false, LockPolicy::Skip, None).expect("rerun");
    match &report.outcome {
        SqliteMigrationOutcome::Migrated {
            skipped_review_tables,
            ..
        } => {
            assert!(
                skipped_review_tables.iter().any(|t| t == "review_state"),
                "skip must be named, got {skipped_review_tables:?}"
            );
        }
        other => panic!("expected Migrated with skip, got {other:?}"),
    }
}
