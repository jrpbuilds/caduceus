//! LLM-provider circuit helper tests for #615 slice 1 (CAD-121).
//!
//! Pins the `llm_circuit` recorder/admission helpers against an
//! in-memory `circuit_state` store: admission mapping (including
//! the Ines F3 single-flight forced-probe pin), recording at the
//! threshold/probing seams, scope-key parity with capability
//! seeding (`per_review.rs` uses
//! `base_url.as_deref().and_then(caps::normalise_origin)`), and
//! the D3 stage-indexing rule (indexed from threshold crossing).

use std::sync::{Arc, Mutex};

use caduceus::daemon::tick::llm_circuit::{
    admit, admit_deferring_forced_probe_mark, observe_failure, observe_success, scope_id_for,
    stage_delay_seconds, LlmAdmission, LlmProbeBinding, LLM_PROVIDER_SCOPE,
    MAX_DEGRADED_PROBE_FAILURES, PROBE_PENDING_SECONDS,
};
use caduceus::llm::capabilities::normalise_origin;
use caduceus::scheduler::circuit::{CircuitConfig, CircuitState, CircuitStore};

#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::FakeClock;

const T0: i64 = 1_700_000_000;
const ORIGIN_URL: &str = "https://llm.example.test";

fn circuit_store() -> (CircuitStore, FakeClock) {
    let conn = rusqlite::Connection::open_in_memory().expect("in-memory db");
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS circuit_state (
            scope TEXT NOT NULL,
            scope_id TEXT NOT NULL,
            state TEXT NOT NULL DEFAULT 'closed',
            consecutive_failures INTEGER NOT NULL DEFAULT 0,
            last_failure_at INTEGER,
            opened_at INTEGER,
            last_probe_at INTEGER,
            PRIMARY KEY (scope, scope_id)
        );",
    )
    .expect("create circuit_state table");
    let store = CircuitStore::new(conn, CircuitConfig::test_defaults());
    (store, FakeClock::at(T0))
}

fn origin() -> String {
    scope_id_for(Some(ORIGIN_URL)).expect("origin normalises")
}

/// Seed an Open row via three recorded failures at the clock's
/// current time (threshold 3 in `CircuitConfig::test_defaults`).
fn seed_open(store: &CircuitStore, clock: &FakeClock) {
    for _ in 0..3 {
        store
            .record_failure(LLM_PROVIDER_SCOPE, &origin(), clock)
            .expect("record failure");
    }
    let row = store
        .get_record(LLM_PROVIDER_SCOPE, &origin())
        .expect("read row")
        .expect("row exists");
    assert_eq!(row.state, CircuitState::Open, "seed opens the circuit");
}

fn row(store: &CircuitStore) -> caduceus::scheduler::circuit::CircuitRecord {
    store
        .get_record(LLM_PROVIDER_SCOPE, &origin())
        .expect("read row")
        .expect("row exists")
}

#[test]
fn admit_no_circuit_goes_not_probing_and_writes_nothing() {
    let (store, clock) = circuit_store();
    let admission = admit(&store, &clock, &origin()).expect("admit");
    assert_eq!(admission, LlmAdmission::Go { probing: false });
    assert!(
        store
            .get_record(LLM_PROVIDER_SCOPE, &origin())
            .expect("read")
            .is_none(),
        "admission of a never-seen origin writes no row"
    );
}

#[test]
fn admit_closed_row_goes_not_probing() {
    let (store, clock) = circuit_store();
    store
        .record_failure(LLM_PROVIDER_SCOPE, &origin(), &clock)
        .expect("record failure");
    assert_eq!(
        admit(&store, &clock, &origin()).expect("admit"),
        LlmAdmission::Go { probing: false }
    );
}

#[test]
fn admit_open_skips_with_retry_after() {
    let (store, clock) = circuit_store();
    seed_open(&store, &clock);
    clock.advance(600);
    assert_eq!(
        admit(&store, &clock, &origin()).expect("admit"),
        LlmAdmission::Skip {
            retry_after: 1800 - 600,
            probe_in_flight: false,
        }
    );
}

#[test]
fn admit_half_open_transition_flags_probing() {
    let (store, clock) = circuit_store();
    seed_open(&store, &clock);
    clock.advance(1800);
    assert_eq!(
        admit(&store, &clock, &origin()).expect("admit"),
        LlmAdmission::Go { probing: true }
    );
    assert_eq!(row(&store).state, CircuitState::HalfOpen);
}

#[test]
fn admit_just_before_max_degraded_half_open_probes() {
    let (store, clock) = circuit_store();
    seed_open(&store, &clock);
    clock.advance(86_399);
    // Not yet max-degraded: the ordinary open-interval half-open
    // transition fires instead of the forced-probe path.
    assert_eq!(
        admit(&store, &clock, &origin()).expect("admit"),
        LlmAdmission::Go { probing: true }
    );
    let row = row(&store);
    assert_eq!(row.state, CircuitState::HalfOpen);
    assert_eq!(row.last_probe_at, Some(T0 + 86_399));
}

#[test]
fn admit_at_max_degraded_forces_probe_and_marks() {
    let (store, clock) = circuit_store();
    seed_open(&store, &clock);
    clock.advance(86_400);
    assert_eq!(
        admit(&store, &clock, &origin()).expect("admit"),
        LlmAdmission::Go { probing: true }
    );
    let row = row(&store);
    assert_eq!(
        row.state,
        CircuitState::Open,
        "forced probe leaves row Open"
    );
    assert_eq!(
        row.last_probe_at,
        Some(T0 + 86_400),
        "first forced-probe admission persists the single-flight mark"
    );
}

/// Ines F3 pin: once a forced probe is marked, the next admission
/// in the same tick blocks as probe-in-flight instead of
/// stampeding every claim into a dead provider.
#[test]
fn max_degraded_second_admit_skips_probe_in_flight() {
    let (store, clock) = circuit_store();
    seed_open(&store, &clock);
    clock.advance(86_400);
    assert_eq!(
        admit(&store, &clock, &origin()).expect("first admit probes"),
        LlmAdmission::Go { probing: true }
    );
    assert_eq!(
        admit(&store, &clock, &origin()).expect("second admit blocks"),
        LlmAdmission::Skip {
            retry_after: PROBE_PENDING_SECONDS,
            probe_in_flight: true,
        }
    );
}

#[test]
fn forced_probe_rearms_after_pending_window() {
    let (store, clock) = circuit_store();
    seed_open(&store, &clock);
    clock.advance(86_400);
    let _ = admit(&store, &clock, &origin()).expect("first admit probes");
    clock.advance(PROBE_PENDING_SECONDS + 1);
    // Outcome never landed (e.g. daemon restarted mid-probe): the
    // stale mark expires and a fresh forced probe is admitted.
    assert_eq!(
        admit(&store, &clock, &origin()).expect("re-armed admit probes"),
        LlmAdmission::Go { probing: true }
    );
    assert_eq!(
        row(&store).last_probe_at,
        Some(T0 + 86_400 + PROBE_PENDING_SECONDS + 1)
    );
}

#[test]
fn probe_failure_reopens_and_blocks_normally() {
    let (store, clock) = circuit_store();
    seed_open(&store, &clock);
    clock.advance(86_400);
    let _ = admit(&store, &clock, &origin()).expect("forced probe");
    let outcome = observe_failure(&store, &clock, &origin(), true).expect("record probe failure");
    assert!(!outcome.just_opened, "Open stays Open on probe failure");
    assert_eq!(outcome.consecutive_failures, 4);
    let row = row(&store);
    assert_eq!(row.state, CircuitState::Open);
    assert_eq!(row.opened_at, Some(T0 + 86_400), "opened_at refreshed");
    // The refreshed opened_at ends the max-degraded episode: the
    // next admission is an ordinary open-circuit skip.
    assert_eq!(
        admit(&store, &clock, &origin()).expect("admit after reopen"),
        LlmAdmission::Skip {
            retry_after: 1800,
            probe_in_flight: false,
        }
    );
}

#[test]
fn observe_failure_opens_at_threshold() {
    let (store, clock) = circuit_store();
    let first = observe_failure(&store, &clock, &origin(), false).expect("failure 1");
    assert!(first.first_failure);
    assert!(!first.just_opened);
    assert_eq!(first.consecutive_failures, 1);
    assert_eq!(row(&store).state, CircuitState::Closed);

    let second = observe_failure(&store, &clock, &origin(), false).expect("failure 2");
    assert!(!second.first_failure);
    assert!(!second.just_opened);
    assert_eq!(second.consecutive_failures, 2);

    let third = observe_failure(&store, &clock, &origin(), false).expect("failure 3");
    assert!(third.just_opened, "third consecutive failure opens");
    assert_eq!(third.consecutive_failures, 3);
    let row = row(&store);
    assert_eq!(row.state, CircuitState::Open);
    assert_eq!(row.opened_at, Some(T0));
}

#[test]
fn observe_failure_probing_from_half_open_reopens() {
    let (store, clock) = circuit_store();
    seed_open(&store, &clock);
    clock.advance(1800);
    assert_eq!(
        admit(&store, &clock, &origin()).expect("half-open probe"),
        LlmAdmission::Go { probing: true }
    );
    let outcome = observe_failure(&store, &clock, &origin(), true).expect("record probe failure");
    assert!(!outcome.just_opened);
    assert_eq!(outcome.consecutive_failures, 4);
    let row = row(&store);
    assert_eq!(row.state, CircuitState::Open);
    assert_eq!(row.opened_at, Some(T0 + 1800));
}

#[test]
fn observe_success_noop_without_row() {
    let (store, clock) = circuit_store();
    observe_success(&store, &clock, &origin()).expect("observe success");
    assert!(
        store
            .get_record(LLM_PROVIDER_SCOPE, &origin())
            .expect("read")
            .is_none(),
        "healthy no-row success writes nothing"
    );
}

#[test]
fn observe_success_resets_then_noops_when_healthy() {
    let (store, clock) = circuit_store();
    store
        .record_failure(LLM_PROVIDER_SCOPE, &origin(), &clock)
        .expect("record failure");
    observe_success(&store, &clock, &origin()).expect("reset streak");
    let reset = row(&store);
    assert_eq!(reset.state, CircuitState::Closed);
    assert_eq!(reset.consecutive_failures, 0);
    assert_eq!(reset.last_failure_at, None);

    clock.advance(100);
    observe_success(&store, &clock, &origin()).expect("healthy success");
    let after = row(&store);
    assert_eq!(after.consecutive_failures, 0);
    assert_eq!(after.last_failure_at, reset.last_failure_at);
    assert_eq!(after.opened_at, reset.opened_at);
    assert_eq!(after.last_probe_at, reset.last_probe_at);
}

#[test]
fn observe_success_closes_open_row_and_clears_mark() {
    let (store, clock) = circuit_store();
    seed_open(&store, &clock);
    clock.advance(86_400);
    let _ = admit(&store, &clock, &origin()).expect("forced probe marks");
    observe_success(&store, &clock, &origin()).expect("probe success");
    let row = row(&store);
    assert_eq!(row.state, CircuitState::Closed);
    assert_eq!(row.consecutive_failures, 0);
    assert_eq!(row.opened_at, None);
    assert_eq!(
        row.last_probe_at, None,
        "single-flight mark cleared on reset"
    );
}

/// Parity pin: the circuit scope key must normalise origins
/// exactly as capability seeding does (`per_review.rs`):
/// `cfg.llm.base_url.as_deref().and_then(caps::normalise_origin)`.
/// If either side's normalisation drifts, this fails.
#[test]
fn scope_id_parity_with_capability_seeding() {
    let cases: [Option<&str>; 10] = [
        None,
        Some("https://llm.example.test"),
        Some("https://LLM.Example.Test:443/v1/"),
        Some("http://localhost:11434"),
        Some("https://llm.example.test:8443/v1"),
        Some("https://user:pass@llm.example.test"),
        Some("https://llm.example.test?key=1"),
        Some("https://llm.example.test#frag"),
        Some("ftp://llm.example.test"),
        Some("not-a-url"),
    ];
    for case in cases {
        assert_eq!(
            scope_id_for(case),
            case.and_then(normalise_origin),
            "scope key diverges from capability seeding for {case:?}"
        );
    }
    // Concrete anchors so a joint drift still fails loudly.
    assert_eq!(
        scope_id_for(Some("https://LLM.Example.Test:443/v1/")),
        Some("https://llm.example.test/v1".to_string())
    );
    assert_eq!(
        scope_id_for(Some("https://llm.example.test:8443/v1")),
        Some("https://llm.example.test:8443/v1".to_string())
    );
    assert_eq!(
        scope_id_for(Some("https://user:pass@llm.example.test")),
        None
    );
    assert_eq!(scope_id_for(None), None);
}

/// D3 pin: backoff stages are indexed from threshold crossing,
/// never from the first failure (which would make early retries
/// faster than today's flat requeue).
#[test]
fn stage_delay_seconds_indexed_from_threshold_crossing() {
    let stages = [30u64, 120, 600];
    assert_eq!(stage_delay_seconds(0, 3, &stages), None);
    assert_eq!(stage_delay_seconds(2, 3, &stages), None);
    assert_eq!(stage_delay_seconds(3, 3, &stages), Some(30));
    assert_eq!(stage_delay_seconds(4, 3, &stages), Some(120));
    assert_eq!(stage_delay_seconds(5, 3, &stages), Some(600));
    assert_eq!(stage_delay_seconds(99, 3, &stages), Some(600));
    assert_eq!(stage_delay_seconds(3, 3, &[]), None);
}

// ---------------------------------------------------------------------------
// Slice 3: K consecutive failed probes → Exhausted sweep admission
// ---------------------------------------------------------------------------

/// Drive one failed probe cycle: advance past the open interval
/// (half-open), assert the admission probes, record its failure.
fn seed_probe_failure(store: &CircuitStore, clock: &FakeClock) {
    clock.advance(1800);
    assert_eq!(
        admit(store, clock, &origin()).expect("probe admit"),
        LlmAdmission::Go { probing: true }
    );
    let outcome = observe_failure(store, clock, &origin(), true).expect("probe failure");
    assert!(!outcome.just_opened, "probe failure from Open stays Open");
}

#[test]
fn exhausted_after_k_consecutive_probe_failures() {
    let (store, clock) = circuit_store();
    seed_open(&store, &clock);
    for _ in 0..MAX_DEGRADED_PROBE_FAILURES {
        seed_probe_failure(&store, &clock);
    }
    assert_eq!(row(&store).consecutive_failures, 6, "threshold 3 + K 3");
    assert_eq!(
        admit(&store, &clock, &origin()).expect("admit"),
        LlmAdmission::Exhausted {
            retry_after: PROBE_PENDING_SECONDS,
            consecutive_failures: 6,
            last_failure_at: Some(T0 + 5400),
            opened_at: Some(T0 + 5400),
        }
    );
}

#[test]
fn below_k_probe_failures_still_admit_probes() {
    let (store, clock) = circuit_store();
    seed_open(&store, &clock);
    for _ in 0..(MAX_DEGRADED_PROBE_FAILURES - 1) {
        seed_probe_failure(&store, &clock);
    }
    clock.advance(1800);
    assert_eq!(
        admit(&store, &clock, &origin()).expect("admit"),
        LlmAdmission::Go { probing: true },
        "K-1 probe failures do not exhaust"
    );
}

#[test]
fn exhausted_reprobes_after_pending_window() {
    let (store, clock) = circuit_store();
    seed_open(&store, &clock);
    for _ in 0..MAX_DEGRADED_PROBE_FAILURES {
        seed_probe_failure(&store, &clock);
    }
    assert!(matches!(
        admit(&store, &clock, &origin()).expect("admit"),
        LlmAdmission::Exhausted { .. }
    ));
    clock.advance(PROBE_PENDING_SECONDS + 1);
    assert_eq!(
        admit(&store, &clock, &origin()).expect("re-probe admit"),
        LlmAdmission::Go { probing: true },
        "stale mark admits one discovery probe (single-flight preserved)"
    );
}

#[test]
fn success_resets_probe_failure_count() {
    let (store, clock) = circuit_store();
    seed_open(&store, &clock);
    for _ in 0..(MAX_DEGRADED_PROBE_FAILURES - 1) {
        seed_probe_failure(&store, &clock);
    }
    observe_success(&store, &clock, &origin()).expect("success resets");
    let reset = row(&store);
    assert_eq!(reset.state, CircuitState::Closed);
    assert_eq!(reset.consecutive_failures, 0);
    assert_eq!(
        admit(&store, &clock, &origin()).expect("admit"),
        LlmAdmission::Go { probing: false }
    );
    // The streak restarts from zero: two failures stay Closed,
    // the third re-opens, and the next probe is a fresh cycle —
    // not Exhausted.
    for _ in 0..2 {
        store
            .record_failure(LLM_PROVIDER_SCOPE, &origin(), &clock)
            .expect("record failure");
    }
    assert_eq!(row(&store).state, CircuitState::Closed);
    store
        .record_failure(LLM_PROVIDER_SCOPE, &origin(), &clock)
        .expect("record failure");
    assert_eq!(row(&store).state, CircuitState::Open);
    clock.advance(1800);
    assert_eq!(
        admit(&store, &clock, &origin()).expect("admit"),
        LlmAdmission::Go { probing: true },
        "post-reset probe budget is restored"
    );
}

#[test]
fn probe_success_resets_count() {
    let (store, clock) = circuit_store();
    seed_open(&store, &clock);
    for _ in 0..(MAX_DEGRADED_PROBE_FAILURES - 1) {
        seed_probe_failure(&store, &clock);
    }
    clock.advance(1800);
    assert_eq!(
        admit(&store, &clock, &origin()).expect("probe admit"),
        LlmAdmission::Go { probing: true }
    );
    observe_success(&store, &clock, &origin()).expect("probe success");
    let row = row(&store);
    assert_eq!(row.state, CircuitState::Closed);
    assert_eq!(row.consecutive_failures, 0);
    assert_eq!(row.opened_at, None);
    assert_eq!(row.last_probe_at, None);
    assert_eq!(
        admit(&store, &clock, &origin()).expect("admit"),
        LlmAdmission::Go { probing: false }
    );
}

#[test]
fn deferred_forced_probe_does_not_stamp_until_claimed() {
    let (store, clock) = circuit_store();
    seed_open(&store, &clock);
    clock.advance(86_400);
    assert_eq!(
        admit_deferring_forced_probe_mark(&store, &clock, &origin()).expect("admit"),
        LlmAdmission::Go { probing: true }
    );
    assert_eq!(
        row(&store).last_probe_at,
        None,
        "deferred admit must not burn the forced-probe slot"
    );
}

#[test]
fn deferred_half_open_admit_does_not_stamp_until_claimed() {
    let (store, clock) = circuit_store();
    seed_open(&store, &clock);
    clock.advance(1800);
    assert_eq!(
        admit_deferring_forced_probe_mark(&store, &clock, &origin()).expect("admit"),
        LlmAdmission::Go { probing: true }
    );
    let after = row(&store);
    assert_eq!(
        after.state,
        CircuitState::Open,
        "deferred half-open admit must not transition before the claim"
    );
    assert_eq!(
        after.last_probe_at, None,
        "deferred admit must not burn the half-open probe slot"
    );
}

fn shared_store() -> (Arc<Mutex<CircuitStore>>, FakeClock) {
    let (store, clock) = circuit_store();
    (Arc::new(Mutex::new(store)), clock)
}

#[test]
fn probe_binding_releases_only_the_claimed_timestamp() {
    let (store, clock) = shared_store();
    let claimed = {
        let guard = store.lock().expect("lock");
        seed_open(&guard, &clock);
        clock.advance(1800);
        let claim = guard
            .try_claim_half_open_probe(LLM_PROVIDER_SCOPE, &origin(), &clock)
            .expect("claim");
        claim.stamped_at.expect("half-open claim stamps")
    };
    let binding = LlmProbeBinding::new(Arc::clone(&store), origin(), Some(claimed));
    let newer = claimed + 50;
    {
        let guard = store.lock().expect("lock");
        guard
            .conn()
            .execute(
                "UPDATE circuit_state SET last_probe_at = ?1
                 WHERE scope = ?2 AND scope_id = ?3",
                rusqlite::params![newer, LLM_PROVIDER_SCOPE, origin()],
            )
            .expect("plant newer mark");
    }
    drop(binding);
    assert_eq!(
        row(&store.lock().expect("lock")).last_probe_at,
        Some(newer),
        "binding Drop must CAS-clear only the claimed timestamp"
    );
}

#[test]
fn probe_binding_unstamped_win_does_not_clear_a_mark() {
    let (store, clock) = shared_store();
    {
        let guard = store.lock().expect("lock");
        seed_open(&guard, &clock);
        clock.advance(1800);
        guard
            .try_claim_half_open_probe(LLM_PROVIDER_SCOPE, &origin(), &clock)
            .expect("claim");
    }
    let held = row(&store.lock().expect("lock"))
        .last_probe_at
        .expect("mark present");
    let binding = LlmProbeBinding::new(Arc::clone(&store), origin(), None);
    drop(binding);
    assert_eq!(
        row(&store.lock().expect("lock")).last_probe_at,
        Some(held),
        "unstamped Closed/missing win must not release another mark"
    );
}
