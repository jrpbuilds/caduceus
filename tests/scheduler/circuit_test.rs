//! Unit tests for the circuit breaker store with FakeClock.
//!
//! Tests cover:
//! - Threshold: 3 consecutive failures → Open
//! - Half-open: after 30 min, circuit moves to HalfOpen, one probe admitted
//! - Recovery: successful probe → Closed, failures reset
//! - 24h age: circuit open for 24h → exhausted_to_needs_attention returns it
//! - Restart: open circuit, save to SQLite, close connection, reopen, verify state preserved

use caduceus::scheduler::circuit::{
    AdmissionResult, CircuitConfig, CircuitScope, CircuitState, CircuitStore,
    HALF_OPEN_PROBE_SECONDS,
};
#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::FakeClock;

/// Create an in-memory circuit store with the `circuit_state` table
/// and a FakeClock at epoch 0.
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
    let config = CircuitConfig::test_defaults();
    let store = CircuitStore::new(conn, config);
    let clock = FakeClock::new();
    (store, clock)
}

#[test]
fn threshold_three_failures_opens_circuit() {
    let (store, clock) = circuit_store();

    // 2 failures → circuit stays closed
    let r1 = store
        .record_failure("repository", "owner/repo", &clock)
        .unwrap();
    assert_eq!(r1.state, CircuitState::Closed);
    assert_eq!(r1.consecutive_failures, 1);

    let r2 = store
        .record_failure("repository", "owner/repo", &clock)
        .unwrap();
    assert_eq!(r2.state, CircuitState::Closed);
    assert_eq!(r2.consecutive_failures, 2);

    // 3rd failure → circuit opens
    let r3 = store
        .record_failure("repository", "owner/repo", &clock)
        .unwrap();
    assert_eq!(r3.state, CircuitState::Open);
    assert_eq!(r3.consecutive_failures, 3);
    assert!(r3.opened_at.is_some(), "opened_at must be set");
}

#[test]
fn failures_are_isolated_by_scope_and_identity() {
    let (store, clock) = circuit_store();
    let repo = "owner/repo";
    assert_eq!(
        store.try_admit("provider", "github", &clock).unwrap(),
        AdmissionResult::NoCircuit
    );
    assert!(store.get_record("provider", "github").unwrap().is_none());
    for expected in [
        CircuitState::Closed,
        CircuitState::Closed,
        CircuitState::Open,
    ] {
        let row = store.record_failure("provider", "github", &clock).unwrap();
        assert_eq!(row.state, expected);
    }
    assert!(store.get_record("repository", repo).unwrap().is_none());
    assert!(store.get_record("repository", "github").unwrap().is_none());

    for _ in 0..3 {
        store.record_failure("repository", repo, &clock).unwrap();
    }
    assert!(store
        .get_record("repository", "owner/other")
        .unwrap()
        .is_none());
    let provider = store.get_record("provider", "github").unwrap().unwrap();
    assert_eq!(provider.state, CircuitState::Open);
    assert_eq!(provider.consecutive_failures, 3);
}

#[test]
fn half_open_after_thirty_minutes() {
    let (store, clock) = circuit_store();

    // Open the circuit
    for _ in 0..3 {
        let _ = store
            .record_failure("repository", "owner/repo", &clock)
            .unwrap();
    }

    // Advance past the open interval (30 min = 1800s)
    clock.advance(1800);

    // Now try_admit should transition to HalfOpen and admit
    let result = store.try_admit("repository", "owner/repo", &clock).unwrap();
    assert_eq!(result, AdmissionResult::Admitted);

    let record = store
        .get_record("repository", "owner/repo")
        .unwrap()
        .unwrap();
    assert_eq!(record.state, CircuitState::HalfOpen);
}

#[test]
fn recovery_on_successful_probe() {
    let (store, clock) = circuit_store();

    // Open the circuit
    for _ in 0..3 {
        let _ = store
            .record_failure("repository", "owner/repo", &clock)
            .unwrap();
    }
    clock.advance(1800);
    let _ = store.try_admit("repository", "owner/repo", &clock).unwrap();

    // Successful probe resets the circuit
    store
        .record_probe_result("repository", "owner/repo", true, &clock)
        .unwrap();

    let record = store
        .get_record("repository", "owner/repo")
        .unwrap()
        .unwrap();
    assert_eq!(record.state, CircuitState::Closed);
    assert_eq!(record.consecutive_failures, 0);
    assert_eq!(
        store.try_admit("repository", "owner/repo", &clock).unwrap(),
        AdmissionResult::Admitted
    );
}

#[test]
fn twentyfour_hour_age_escalation() {
    let (store, clock) = circuit_store();

    // Open the circuit
    for _ in 0..3 {
        let _ = store
            .record_failure("repository", "owner/repo", &clock)
            .unwrap();
    }

    // Advance 24 hours
    clock.advance(86400);

    // try_admit should return MaxDegradedAgeExceeded
    let result = store.try_admit("repository", "owner/repo", &clock).unwrap();
    assert_eq!(result, AdmissionResult::MaxDegradedAgeExceeded);

    // exhausted_to_needs_attention should return the entry
    let exhausted = store.exhausted_to_needs_attention(&clock).unwrap();
    assert_eq!(exhausted.len(), 1);
    assert_eq!(exhausted[0].scope_id, "owner/repo");
    assert_eq!(exhausted[0].consecutive_failures, 3);
}

#[test]
fn restart_preserves_state() {
    let dir = std::env::temp_dir().join(format!("circuit-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("circuit.db");

    let config = CircuitConfig::test_defaults();
    let clock = FakeClock::new();

    // Open circuit and save to persistent SQLite
    {
        let conn = rusqlite::Connection::open(&db_path).expect("open db");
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
        .expect("create table");
        let store = CircuitStore::new(conn, config.clone());
        for _ in 0..3 {
            let _ = store
                .record_failure("repository", "owner/repo", &clock)
                .unwrap();
        }
    }

    // Close connection and reopen
    {
        let conn = rusqlite::Connection::open(&db_path).expect("re-open db");
        let store = CircuitStore::new(conn, config);

        let record = store
            .get_record("repository", "owner/repo")
            .unwrap()
            .unwrap();
        assert_eq!(record.state, CircuitState::Open);
        assert_eq!(record.consecutive_failures, 3);
    }

    let _ = std::fs::remove_dir_all(&dir);
}

// State and scope round trips (moved from src/scheduler/circuit.rs inline tests)

#[test]
fn circuit_state_round_trip() {
    assert_eq!(CircuitState::Closed.as_str(), "closed");
    assert_eq!(CircuitState::Open.as_str(), "open");
    assert_eq!(CircuitState::HalfOpen.as_str(), "half_open");
    assert_eq!(
        "closed".parse::<CircuitState>().unwrap(),
        CircuitState::Closed
    );
    assert_eq!("open".parse::<CircuitState>().unwrap(), CircuitState::Open);
    assert_eq!(
        "half_open".parse::<CircuitState>().unwrap(),
        CircuitState::HalfOpen
    );
    assert!("invalid".parse::<CircuitState>().is_err());
}

#[test]
fn circuit_scope_round_trip() {
    assert_eq!(CircuitScope::Provider.as_str(), "provider");
    assert_eq!(CircuitScope::Repository.as_str(), "repository");
    assert_eq!(
        "provider".parse::<CircuitScope>().unwrap(),
        CircuitScope::Provider
    );
    assert_eq!(
        "repository".parse::<CircuitScope>().unwrap(),
        CircuitScope::Repository
    );
    assert!("invalid".parse::<CircuitScope>().is_err());
}

// Admission paths (moved from src/scheduler/circuit.rs inline tests)

#[test]
fn closed_circuit_admits() {
    // GIVEN a closed circuit
    let (store, clock) = circuit_store();

    // WHEN try_admit is called
    let result = store.try_admit("repository", "owner/repo", &clock).unwrap();

    // THEN admission is granted
    assert_eq!(result, AdmissionResult::NoCircuit);
}

#[test]
fn open_circuit_rejects_admission() {
    // GIVEN an open circuit (3 failures)
    let (store, clock) = circuit_store();
    for _ in 0..3 {
        let _ = store
            .record_failure("repository", "owner/repo", &clock)
            .unwrap();
    }

    // WHEN try_admit is called immediately
    let result = store.try_admit("repository", "owner/repo", &clock).unwrap();

    // THEN admission is rejected with CircuitOpen
    match result {
        AdmissionResult::CircuitOpen {
            retry_after,
            probe_in_flight,
        } => {
            assert!(retry_after > 0);
            assert!(!probe_in_flight);
        }
        other => panic!("expected CircuitOpen, got {other:?}"),
    }
}

#[test]
fn failed_probe_reopens_circuit() {
    // GIVEN an open circuit that transitions to HalfOpen
    let (store, clock) = circuit_store();
    for _ in 0..3 {
        let _ = store
            .record_failure("repository", "owner/repo", &clock)
            .unwrap();
    }
    clock.advance(1800);
    let _ = store.try_admit("repository", "owner/repo", &clock).unwrap();

    // WHEN the probe fails
    store
        .record_probe_result("repository", "owner/repo", false, &clock)
        .unwrap();

    // THEN the circuit returns to Open
    let record = store
        .get_record("repository", "owner/repo")
        .unwrap()
        .unwrap();
    assert_eq!(record.state, CircuitState::Open);
    assert!(record.opened_at.is_some());
}

// Escalation boundary (moved from src/scheduler/circuit.rs inline tests)

#[test]
fn open_less_than_24h_does_not_escalate() {
    // GIVEN an open circuit
    let (store, clock) = circuit_store();
    for _ in 0..3 {
        let _ = store
            .record_failure("repository", "owner/repo", &clock)
            .unwrap();
    }

    // WHEN only 5 minutes elapse (less than open interval of 30 min)
    clock.advance(300);

    // THEN try_admit does NOT return MaxDegradedAgeExceeded
    let result = store.try_admit("repository", "owner/repo", &clock).unwrap();
    match result {
        AdmissionResult::CircuitOpen { .. } => {} // expected
        other => panic!("expected CircuitOpen, got {other:?}"),
    }

    // AND exhausted_to_needs_attention returns empty
    let exhausted = store.exhausted_to_needs_attention(&clock).unwrap();
    assert!(exhausted.is_empty());
}

#[test]
fn half_open_admits_only_one_probe_until_window_expires() {
    let (store, clock) = circuit_store();
    for _ in 0..3 {
        store
            .record_failure("repository", "owner/repo", &clock)
            .unwrap();
    }
    clock.advance(1800);
    assert_eq!(
        store.try_admit("repository", "owner/repo", &clock).unwrap(),
        AdmissionResult::Admitted
    );

    clock.advance(6);
    match store.try_admit("repository", "owner/repo", &clock).unwrap() {
        AdmissionResult::CircuitOpen {
            probe_in_flight, ..
        } => assert!(
            probe_in_flight,
            "second half-open admit must see the live probe"
        ),
        other => panic!("expected in-flight CircuitOpen, got {other:?}"),
    }

    clock.advance(HALF_OPEN_PROBE_SECONDS);
    assert_eq!(
        store.try_admit("repository", "owner/repo", &clock).unwrap(),
        AdmissionResult::Admitted,
        "abandoned probe re-arms after the in-flight window"
    );
}

#[test]
fn corrupt_circuit_row_fails_closed() {
    let (store, clock) = circuit_store();
    store
        .conn()
        .execute(
            "INSERT INTO circuit_state (scope, scope_id, state, consecutive_failures)
             VALUES ('repository', 'owner/repo', 'not-a-state', 1)",
            [],
        )
        .unwrap();

    let admit = store.try_admit("repository", "owner/repo", &clock);
    assert!(
        admit.is_err(),
        "unparseable state must fail closed, got {admit:?}"
    );
    let record = store.get_record("repository", "owner/repo");
    assert!(
        record.is_err(),
        "get_record must not collapse corrupt rows to None, got {record:?}"
    );
}

#[test]
fn missing_circuit_table_fails_closed() {
    let conn = rusqlite::Connection::open_in_memory().expect("in-memory db");
    let store = CircuitStore::new(conn, CircuitConfig::test_defaults());
    let clock = FakeClock::new();

    let admit = store.try_admit("repository", "owner/repo", &clock);
    assert!(
        admit.is_err(),
        "missing circuit_state table must fail closed, got {admit:?}"
    );
    let record = store.get_record("repository", "owner/repo");
    assert!(
        record.is_err(),
        "get_record must not treat a missing table as NoCircuit, got {record:?}"
    );
}

#[test]
fn concurrent_open_to_half_open_has_one_winner() {
    use std::sync::{Arc, Barrier};

    let dir = tempfile::tempdir().expect("temp dir");
    let db_path = dir.path().join("circuit.db");
    let schema = "CREATE TABLE IF NOT EXISTS circuit_state (
            scope TEXT NOT NULL,
            scope_id TEXT NOT NULL,
            state TEXT NOT NULL DEFAULT 'closed',
            consecutive_failures INTEGER NOT NULL DEFAULT 0,
            last_failure_at INTEGER,
            opened_at INTEGER,
            last_probe_at INTEGER,
            PRIMARY KEY (scope, scope_id)
        );";

    {
        let conn = rusqlite::Connection::open(&db_path).expect("open db");
        conn.execute_batch("PRAGMA busy_timeout=5000;").unwrap();
        conn.execute_batch(schema).unwrap();
        let store = CircuitStore::new(conn, CircuitConfig::test_defaults());
        let clock = FakeClock::new();
        for _ in 0..3 {
            store
                .record_failure("repository", "owner/repo", &clock)
                .unwrap();
        }
    }

    let barrier = Arc::new(Barrier::new(2));
    let mut handles = Vec::new();
    for _ in 0..2 {
        let barrier = Arc::clone(&barrier);
        let db_path = db_path.clone();
        handles.push(std::thread::spawn(move || {
            let conn = rusqlite::Connection::open(&db_path).expect("open contender");
            conn.execute_batch("PRAGMA busy_timeout=5000;").unwrap();
            let store = CircuitStore::new(conn, CircuitConfig::test_defaults());
            let clock = FakeClock::at(1800);
            barrier.wait();
            store.try_admit("repository", "owner/repo", &clock)
        }));
    }
    let results: Vec<_> = handles
        .into_iter()
        .map(|h| h.join().expect("join"))
        .collect();
    let winners = results
        .iter()
        .filter(|r| matches!(r, Ok(AdmissionResult::Admitted)))
        .count();
    assert_eq!(winners, 1, "exactly one Open→HalfOpen winner: {results:?}");
}

#[test]
fn half_open_record_failure_reopens_circuit() {
    let (store, clock) = circuit_store();
    for _ in 0..3 {
        let _ = store
            .record_failure("repository", "owner/repo", &clock)
            .unwrap();
    }
    clock.advance(1800);
    let _ = store.try_admit("repository", "owner/repo", &clock).unwrap();
    let record = store
        .record_failure("repository", "owner/repo", &clock)
        .unwrap();
    assert_eq!(record.state, CircuitState::Open);
}

#[test]
fn release_probe_does_not_clear_a_newer_mark() {
    let (store, clock) = circuit_store();
    for _ in 0..3 {
        let _ = store
            .record_failure("repository", "owner/repo", &clock)
            .unwrap();
    }
    clock.advance(1800);
    let _ = store.try_admit("repository", "owner/repo", &clock).unwrap();
    let first = store
        .get_record("repository", "owner/repo")
        .unwrap()
        .unwrap()
        .last_probe_at
        .expect("probe stamped");
    clock.advance(HALF_OPEN_PROBE_SECONDS + 1);
    let _ = store.try_admit("repository", "owner/repo", &clock).unwrap();
    let second = store
        .get_record("repository", "owner/repo")
        .unwrap()
        .unwrap()
        .last_probe_at
        .expect("newer probe stamped");
    assert_ne!(first, second);
    store
        .release_probe("repository", "owner/repo", first)
        .unwrap();
    let after = store
        .get_record("repository", "owner/repo")
        .unwrap()
        .unwrap()
        .last_probe_at;
    assert_eq!(
        after,
        Some(second),
        "stale release must not clear newer mark"
    );
}

#[test]
fn forced_probe_claim_refuses_closed_row() {
    let (store, clock) = circuit_store();
    store
        .record_failure("repository", "owner/repo", &clock)
        .expect("closed-row seed");
    let before = store
        .get_record("repository", "owner/repo")
        .unwrap()
        .unwrap();
    assert_eq!(before.state, CircuitState::Closed);
    let claim = store
        .try_claim_forced_probe("repository", "owner/repo", &clock, HALF_OPEN_PROBE_SECONDS)
        .expect("claim");
    assert!(!claim.won, "Closed row must not win a forced-probe claim");
    assert_eq!(claim.stamped_at, None);
    let after = store
        .get_record("repository", "owner/repo")
        .unwrap()
        .unwrap();
    assert_eq!(after.state, CircuitState::Closed);
    assert_eq!(after.last_probe_at, None);
}

#[test]
fn forced_probe_claim_refuses_missing_row() {
    let (store, clock) = circuit_store();
    let claim = store
        .try_claim_forced_probe("repository", "owner/repo", &clock, HALF_OPEN_PROBE_SECONDS)
        .expect("claim");
    assert!(!claim.won);
    assert_eq!(claim.stamped_at, None);
    assert!(store
        .get_record("repository", "owner/repo")
        .unwrap()
        .is_none());
}
