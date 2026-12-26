//! Lease tests (T-10).
//!
//! - stale_owner_test: holder A's lease expires, holder B acquires
//!   (token increments), A's old token triggers
//!   FencingTokenRegression.
//! - renewal_test: holder A renews before expiry; non-holder
//!   cannot renew.
//! - recovery_test: holder A releases definitively, new holder
//!   acquires without waiting for natural expiry, token is
//!   monotonic.

use std::time::Duration;

use caduceus::infra::error::CaduceusError;
use caduceus::scheduler::LeaseStore;
use caduceus::state::store;

fn temp_state_dir() -> tempfile::TempDir {
    tempfile::tempdir().expect("create temp dir")
}

fn open_lease_store(dir: &std::path::Path) -> LeaseStore {
    // Ensure the state dir exists and the DB is initialized.
    let conn = store::open_in(dir).expect("open SQLite store");
    LeaseStore::new(conn)
}

#[test]
fn stale_owner_test() {
    let dir = temp_state_dir();
    let mut ls = open_lease_store(dir.path());

    // Holder A acquires a lease with a very short TTL.
    let lease_a = ls
        .acquire("owner/repo#1", "holder-A", Duration::from_secs(1))
        .expect("A acquires lease");
    assert_eq!(lease_a.fencing_token, 1, "first acquire gets token 1");

    // Simulate expiry by directly updating the expires_at column
    // to a past timestamp via a separate connection.
    {
        let conn = store::open_in(dir.path()).expect("open for force-expiry");
        conn.execute(
            "UPDATE leases SET expires_at = 0 WHERE issue_key = 'owner/repo#1'",
            [],
        )
        .expect("force expiry");
    }

    // Holder B acquires the now-expired lease. Token must increment.
    let lease_b = ls
        .acquire("owner/repo#1", "holder-B", Duration::from_secs(60))
        .expect("B acquires lease after A expired");
    assert_eq!(lease_b.fencing_token, 2, "B's token must be 2");

    // Holder A tries to verify with the old token — must fail
    // with FencingTokenRegression or LeaseStale.
    let result = ls.verify_fencing_token("owner/repo#1", "holder-A", 1);
    match result {
        Err(CaduceusError::FencingTokenRegression {
            issue_key,
            stale_token,
            current_token,
        }) => {
            assert_eq!(issue_key, "owner/repo#1");
            assert_eq!(stale_token, 1);
            assert_eq!(current_token, 2);
        }
        Err(CaduceusError::LeaseStale { .. }) => {
            // Also acceptable — A is no longer the owner.
        }
        other => {
            panic!(
                "expected FencingTokenRegression or LeaseStale, got {:?}",
                other
            );
        }
    }
}

#[test]
fn renewal_test() {
    let dir = temp_state_dir();
    let mut ls = open_lease_store(dir.path());

    // Holder A acquires a lease.
    let lease_a = ls
        .acquire("owner/repo#2", "holder-A", Duration::from_secs(60))
        .expect("A acquires lease");
    assert_eq!(lease_a.fencing_token, 1);

    // Holder A renews successfully.
    ls.renew("owner/repo#2", "holder-A", Duration::from_secs(120))
        .expect("A renews lease");

    // Non-holder B cannot renew.
    let result = ls.renew("owner/repo#2", "holder-B", Duration::from_secs(120));
    assert!(
        matches!(result, Err(CaduceusError::LeaseStale { context, .. }) if context == "renew"),
        "non-holder renewal must fail with LeaseStale, got {:?}",
        result
    );
}

#[test]
fn recovery_test() {
    let dir = temp_state_dir();
    let mut ls = open_lease_store(dir.path());

    // Holder A acquires a lease.
    let lease_a = ls
        .acquire("owner/repo#3", "holder-A", Duration::from_secs(60))
        .expect("A acquires lease");
    assert_eq!(lease_a.fencing_token, 1);

    // Holder A releases definitively.
    ls.release_definitively_dead("owner/repo#3", "holder-A", 1)
        .expect("A releases definitively");

    // New holder B acquires without waiting for natural expiry.
    let lease_b = ls
        .acquire("owner/repo#3", "holder-B", Duration::from_secs(60))
        .expect("B acquires after A released");
    assert_eq!(
        lease_b.fencing_token, 2,
        "token must be monotonically increasing after release+reacquire"
    );

    // Verify token monotonicity: B's token > A's old token.
    assert!(lease_b.fencing_token > lease_a.fencing_token);
}

#[test]
fn acquire_new_lease_gets_token_one() {
    let dir = temp_state_dir();
    let mut ls = open_lease_store(dir.path());

    let lease = ls
        .acquire("owner/repo#99", "holder-X", Duration::from_secs(60))
        .expect("acquire new lease");
    assert_eq!(lease.fencing_token, 1);
    assert_eq!(lease.issue_key, "owner/repo#99");
    assert_eq!(lease.owner_id, "holder-X");
}

#[test]
fn acquire_held_unexpired_lease_returns_contention() {
    let dir = temp_state_dir();
    let mut ls = open_lease_store(dir.path());

    // First acquire succeeds.
    let _lease = ls
        .acquire("owner/repo#100", "holder-A", Duration::from_secs(600))
        .expect("first acquire");

    // Second acquire on the same key while held and unexpired
    // must fail with LeadershipContended.
    let result = ls.acquire("owner/repo#100", "holder-B", Duration::from_secs(60));
    assert!(
        matches!(
            result,
            Err(CaduceusError::LeadershipContended { context, .. }) if context == "acquire"
        ),
        "acquiring a held unexpired lease must return LeadershipContended, got {:?}",
        result
    );
}

#[test]
fn release_with_wrong_token_fails() {
    let dir = temp_state_dir();
    let mut ls = open_lease_store(dir.path());

    let _lease = ls
        .acquire("owner/repo#101", "holder-A", Duration::from_secs(60))
        .expect("acquire");

    // Release with a wrong fencing token must fail.
    let result = ls.release_definitively_dead("owner/repo#101", "holder-A", 999);
    assert!(
        matches!(result, Err(CaduceusError::LeaseStale { context, .. }) if context == "release"),
        "release with wrong token must fail with LeaseStale, got {:?}",
        result
    );

    // The lease must still be held — verify via a separate
    // connection.
    {
        let conn = store::open_in(dir.path()).expect("open for check");
        let state: String = conn
            .query_row(
                "SELECT state FROM leases WHERE issue_key = 'owner/repo#101'",
                [],
                |row| row.get(0),
            )
            .expect("read state");
        assert_eq!(state, "held");
    }
}

#[test]
fn verify_fencing_token_with_current_token_succeeds() {
    let dir = temp_state_dir();
    let mut ls = open_lease_store(dir.path());

    let lease = ls
        .acquire("owner/repo#102", "holder-A", Duration::from_secs(60))
        .expect("acquire");

    // Verify with the current token must succeed.
    ls.verify_fencing_token("owner/repo#102", "holder-A", lease.fencing_token)
        .expect("verify with current token must succeed");
}

/// Force a lease row's `expires_at`/`state` via a separate
/// connection (the store's clock is real time; GC tests
/// inject their own `now`).
fn force_lease_row(dir: &std::path::Path, key: &str, expires_at: i64, state: &str) {
    let conn = store::open_in(dir).expect("open for force");
    conn.execute(
        "UPDATE leases SET expires_at = ?1, state = ?2 WHERE issue_key = ?3",
        rusqlite::params![expires_at, state, key],
    )
    .expect("force lease row");
}

fn lease_row_count(dir: &std::path::Path) -> i64 {
    let conn = store::open_in(dir).expect("open for count");
    conn.query_row("SELECT COUNT(*) FROM leases", [], |row| row.get(0))
        .expect("count leases")
}

fn lease_exists(dir: &std::path::Path, key: &str) -> bool {
    let conn = store::open_in(dir).expect("open for exists");
    let found: Option<i64> = conn
        .query_row(
            "SELECT expires_at FROM leases WHERE issue_key = ?1",
            rusqlite::params![key],
            |row| row.get(0),
        )
        .ok();
    found.is_some()
}

/// #580 AC1 · Age rule boundary: with `now = 10_000` and
/// grace `3600`, the cutoff is `6400` — rows below it are
/// deleted under every state label, the row exactly at the
/// cutoff and above it survive.
#[test]
fn gc_expired_boundary_pin() {
    let dir = temp_state_dir();
    let mut ls = open_lease_store(dir.path());
    for key in [
        "gc/below-held",
        "gc/below-released",
        "gc/below-expired",
        "gc/at-cutoff",
        "gc/above",
    ] {
        ls.acquire(key, "holder-A", Duration::from_secs(60))
            .expect("seed acquire");
    }
    force_lease_row(dir.path(), "gc/below-held", 6399, "held");
    force_lease_row(dir.path(), "gc/below-released", 6399, "released");
    force_lease_row(dir.path(), "gc/below-expired", 0, "expired");
    force_lease_row(dir.path(), "gc/at-cutoff", 6400, "held");
    force_lease_row(dir.path(), "gc/above", 6401, "released");

    let deleted = ls
        .gc_expired(10_000, Duration::from_secs(3600))
        .expect("gc runs");
    assert_eq!(deleted, 3, "only sub-cutoff rows deleted");
    assert!(!lease_exists(dir.path(), "gc/below-held"));
    assert!(!lease_exists(dir.path(), "gc/below-released"));
    assert!(!lease_exists(dir.path(), "gc/below-expired"));
    assert!(lease_exists(dir.path(), "gc/at-cutoff"), "at cutoff kept");
    assert!(lease_exists(dir.path(), "gc/above"), "above cutoff kept");
    assert_eq!(lease_row_count(dir.path()), 2);
}

/// #580 AC2 · A held, unexpired row is never deleted and
/// still contends exactly as before the GC existed.
#[test]
fn gc_expired_keeps_live_held_row_contended() {
    let dir = temp_state_dir();
    let mut ls = open_lease_store(dir.path());
    let lease = ls
        .acquire("gc/live", "holder-A", Duration::from_secs(600))
        .expect("acquire live lease");

    let deleted = ls
        .gc_expired(lease.expires_at, Duration::from_secs(3600))
        .expect("gc runs");
    assert_eq!(deleted, 0, "live held row survives gc");

    let contended = ls.acquire("gc/live", "holder-B", Duration::from_secs(600));
    assert!(
        matches!(contended, Err(CaduceusError::LeadershipContended { .. })),
        "live revision still contended after gc: {contended:?}"
    );
}

/// #580 AC3 · Zombie-token safety. Deletion recycles the
/// fencing token (fresh insert = 1). The hazard: a
/// same-owner zombie guard from incarnation 1 drops after
/// recycling and CAS-matches `(owner, token=1)`, releasing
/// a live lease. A guard created at acquire time T dies by
/// T + worker_timeout (workers are killed then), and its
/// row's `expires_at >= T + TTL > T`, so with
/// `grace >= worker_timeout` the predicate
/// (`now > expires_at + grace`) cannot fire while any guard
/// from that incarnation may still live. This pin walks
/// the incarnation chain and asserts no recycling happens
/// at or inside the bound, and that recycling (with its
/// CAS hazard) is reachable only past it.
#[test]
fn gc_expired_zombie_recycle_unreachable_within_grace() {
    let dir = temp_state_dir();
    let mut ls = open_lease_store(dir.path());
    let key = "gc/zombie";
    let owner = "daemon-P";
    let grace = Duration::from_secs(3600); // worker_timeout stand-in
    let expiry: i64 = 1000;

    // Incarnation 1 (the future zombie guard's token), then
    // same-owner takeover (token 2) which completes+releases.
    let first = ls
        .acquire(key, owner, Duration::from_secs(60))
        .expect("incarnation 1 acquires");
    assert_eq!(first.fencing_token, 1);
    force_lease_row(dir.path(), key, expiry, "held");
    let second = ls
        .acquire(key, owner, Duration::from_secs(60))
        .expect("same-owner takeover acquires");
    assert_eq!(second.fencing_token, 2);
    force_lease_row(dir.path(), key, expiry, "held");
    ls.release_definitively_dead(key, owner, second.fencing_token)
        .expect("incarnation 2 releases");

    // At the bound (now == expires_at + grace) the row is
    // kept and a fresh acquire increments (3) — no recycle,
    // so the zombie CAS on token 1 cannot match.
    let deleted = ls.gc_expired(expiry + 3600, grace).expect("gc at bound");
    assert_eq!(deleted, 0, "row kept at the grace bound");
    let third = ls
        .acquire(key, owner, Duration::from_secs(60))
        .expect("fresh acquire inside grace");
    assert_eq!(
        third.fencing_token, 3,
        "no token recycling inside the grace bound"
    );
    ls.release_definitively_dead(key, owner, third.fencing_token)
        .expect("incarnation 3 releases");
    force_lease_row(dir.path(), key, expiry, "released");

    // One second past the bound the row ages out; only now
    // does the token recycle to 1 — at which point any
    // incarnation-1 guard is dead by construction (its
    // worker was killed at acquire + worker_timeout).
    let deleted = ls.gc_expired(expiry + 3601, grace).expect("gc past bound");
    assert_eq!(deleted, 1, "row deleted past the grace bound");
    let recycled = ls
        .acquire(key, owner, Duration::from_secs(60))
        .expect("acquire after gc");
    assert_eq!(recycled.fencing_token, 1, "token recycled only past bound");
    // The hazard, documented: a hypothetical still-live
    // zombie CAS would match the recycled row. The bound
    // above is what makes that guard impossible in
    // production; cross-process zombies additionally fail
    // the owner CAS outright.
    ls.release_definitively_dead(key, owner, first.fencing_token)
        .expect("zombie CAS matches recycled row (hazard exists past bound)");
}

/// #580 AC4/AC6 · Bounded growth: thousands of aged-out
/// per-revision rows are swept to the live + in-grace set
/// (the batched loop deletes every aged row; the batch
/// LIMIT bounds each statement, not the sweep total).
#[test]
fn gc_expired_bounds_growth_to_live_plus_in_grace() {
    let dir = temp_state_dir();
    let mut ls = open_lease_store(dir.path());
    {
        let mut conn = store::open_in(dir.path()).expect("open for seed");
        let tx = conn.transaction().expect("seed tx");
        for n in 0..5000 {
            tx.execute(
                "INSERT INTO leases (issue_key, owner_id, fencing_token, expires_at, state)
                 VALUES (?1, 'holder-A', 1, 0, 'released')",
                rusqlite::params![format!("repo:o/r#{n}@sha{n}")],
            )
            .expect("seed aged row");
        }
        // Live held rows (future expiry) and in-grace rows
        // (above the 6400 cutoff at now=10_000, grace=3600).
        tx.execute(
            "INSERT INTO leases (issue_key, owner_id, fencing_token, expires_at, state)
             VALUES ('gc/live-1', 'holder-A', 1, 999999, 'held'),
                    ('gc/live-2', 'holder-A', 1, 999999, 'held'),
                    ('gc/grace-1', 'holder-A', 2, 6405, 'held'),
                    ('gc/grace-2', 'holder-A', 2, 6405, 'released')",
            [],
        )
        .expect("seed live rows");
        tx.commit().expect("seed commit");
    }
    assert_eq!(lease_row_count(dir.path()), 5004, "seeded table");

    let deleted = ls
        .gc_expired(10_000, Duration::from_secs(3600))
        .expect("gc runs");
    assert_eq!(deleted, 5000, "all aged rows swept in batches");
    assert_eq!(
        lease_row_count(dir.path()),
        4,
        "bounded to live + in-grace rows"
    );
}

/// Gen-1 suggestion · An absurd grace must saturate, not
/// wrap: `grace.as_secs()` beyond `i64::MAX` pins the
/// cutoff at the floor and deletes nothing.
#[test]
fn gc_expired_huge_grace_deletes_nothing() {
    let dir = temp_state_dir();
    let mut ls = open_lease_store(dir.path());
    ls.acquire("gc/huge", "holder-A", Duration::from_secs(60))
        .expect("seed acquire");
    force_lease_row(dir.path(), "gc/huge", 0, "released");

    let deleted = ls
        .gc_expired(10_000, Duration::from_secs(u64::MAX))
        .expect("gc runs");
    assert_eq!(deleted, 0, "saturated grace deletes nothing");
    assert!(lease_exists(dir.path(), "gc/huge"), "row survives");
}

/// #580 AC5 (store seam) · A GC failure surfaces as an
/// error the tick's best-effort wrapper logs and continues
/// past — never a panic or abort.
#[test]
fn gc_expired_failure_is_error() {
    let dir = temp_state_dir();
    let mut ls = open_lease_store(dir.path());
    {
        let conn = store::open_in(dir.path()).expect("open to break schema");
        conn.execute("DROP TABLE leases", [])
            .expect("drop leases table");
    }
    let result = ls.gc_expired(10_000, Duration::from_secs(3600));
    assert!(
        matches!(result, Err(CaduceusError::LeaseStale { .. })),
        "broken schema surfaces LeaseStale: {result:?}"
    );
}

#[test]
fn renew_refuses_expired_lease() {
    let dir = temp_state_dir();
    let mut ls = open_lease_store(dir.path());
    ls.acquire("owner/repo#renew-exp", "holder-A", Duration::from_secs(60))
        .expect("acquire");
    force_lease_row(dir.path(), "owner/repo#renew-exp", 0, "held");

    let result = ls.renew("owner/repo#renew-exp", "holder-A", Duration::from_secs(120));
    assert!(
        matches!(result, Err(CaduceusError::LeaseStale { context, .. }) if context == "renew"),
        "expired lease must not renew, got {result:?}"
    );

    let conn = store::open_in(dir.path()).expect("reopen");
    let expires_at: i64 = conn
        .query_row(
            "SELECT expires_at FROM leases WHERE issue_key = 'owner/repo#renew-exp'",
            [],
            |row| row.get(0),
        )
        .expect("read expires_at");
    assert_eq!(expires_at, 0, "renew must not resurrect an expired lease");
}

#[test]
fn verify_fencing_token_refuses_expired_lease() {
    let dir = temp_state_dir();
    let mut ls = open_lease_store(dir.path());
    let lease = ls
        .acquire("owner/repo#verify-exp", "holder-A", Duration::from_secs(60))
        .expect("acquire");
    force_lease_row(dir.path(), "owner/repo#verify-exp", 0, "held");

    let result = ls.verify_fencing_token("owner/repo#verify-exp", "holder-A", lease.fencing_token);
    assert!(
        matches!(
            result,
            Err(CaduceusError::LeaseStale { context, .. }) if context == "verify_fencing_token"
        ),
        "expired lease must fail verify, got {result:?}"
    );
}

#[test]
fn verify_fencing_token_propagates_read_errors() {
    let dir = temp_state_dir();
    let ls = open_lease_store(dir.path());
    {
        let conn = store::open_in(dir.path()).expect("open to break schema");
        conn.execute("DROP TABLE leases", [])
            .expect("drop leases table");
    }
    let result = ls.verify_fencing_token("owner/repo#missing-table", "holder-A", 1);
    match result {
        Err(CaduceusError::LeaseStale { context, stderr }) => {
            assert_eq!(context, "verify_fencing_token");
            assert!(
                !stderr.contains("no lease found"),
                "SQLite read errors must propagate, not collapse to missing lease: {stderr}"
            );
        }
        other => panic!("expected LeaseStale from read error, got {other:?}"),
    }
}

/// Acquire must fail closed when the existing lease row cannot
/// be decoded: a swallowed SELECT error used to fall through
/// to the unconditional upsert and steal the lease. The row
/// (TEXT in the INTEGER `expires_at` column) makes the SELECT
/// decode fail; acquire must error and leave the row intact.
#[test]
fn acquire_fails_closed_on_unreadable_lease_row() {
    let dir = temp_state_dir();
    let mut ls = open_lease_store(dir.path());
    {
        let conn = store::open_in(dir.path()).expect("open to seed corrupt row");
        conn.execute(
            "INSERT INTO leases (issue_key, owner_id, fencing_token, expires_at, state) \
             VALUES ('victim/key', 'victim', 7, 'not-a-number', 'held')",
            [],
        )
        .expect("seed undecodable lease row");
    }

    let result = ls.acquire("victim/key", "attacker", Duration::from_secs(60));
    assert!(
        result.is_err(),
        "acquire over undecodable row must fail closed, got {result:?}"
    );

    let conn = store::open_in(dir.path()).expect("reopen to verify row");
    let (owner, token): (String, i64) = conn
        .query_row(
            "SELECT owner_id, fencing_token FROM leases WHERE issue_key = 'victim/key'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("read lease row back");
    assert_eq!(
        owner, "victim",
        "lease owner unchanged after refused acquire"
    );
    assert_eq!(token, 7, "fencing token unchanged after refused acquire");
}

/// Seed a lease row whose `state` is outside the CHECK set
/// (possible only by bypassing the constraint on a raw
/// connection — the shape on-disk corruption would take).
fn seed_unknown_state_lease(dir: &std::path::Path, key: &str) {
    let conn = store::open_in(dir).expect("open to seed corrupt lease");
    conn.execute("PRAGMA ignore_check_constraints = ON", [])
        .expect("bypass CHECK for corrupt-state seed");
    conn.execute(
        "INSERT INTO leases (issue_key, owner_id, fencing_token, expires_at, state) \
         VALUES (?1, 'victim', 7, 9999999999, 'bogus-state')",
        rusqlite::params![key],
    )
    .expect("seed unknown-state lease row");
}

#[test]
fn acquire_refuses_unknown_lease_state() {
    let dir = temp_state_dir();
    let mut ls = open_lease_store(dir.path());
    seed_unknown_state_lease(dir.path(), "victim/key");

    let result = ls.acquire("victim/key", "attacker", Duration::from_secs(60));
    assert!(
        matches!(result, Err(CaduceusError::LeaseStale { context, .. }) if context == "acquire"),
        "unknown lease state must fail closed, got {result:?}"
    );

    let conn = store::open_in(dir.path()).expect("reopen to verify row");
    let (owner, token): (String, i64) = conn
        .query_row(
            "SELECT owner_id, fencing_token FROM leases WHERE issue_key = 'victim/key'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("read lease row back");
    assert_eq!(
        owner, "victim",
        "lease owner unchanged after refused acquire"
    );
    assert_eq!(token, 7, "fencing token unchanged after refused acquire");
}

#[test]
fn verify_refuses_unknown_lease_state() {
    let dir = temp_state_dir();
    let ls = open_lease_store(dir.path());
    seed_unknown_state_lease(dir.path(), "victim/key");

    let result = ls.verify_fencing_token("victim/key", "victim", 7);
    match result {
        Err(CaduceusError::LeaseStale { context, stderr }) => {
            assert_eq!(context, "verify_fencing_token");
            assert!(
                stderr.contains("unknown lease state"),
                "unknown state must be named, got: {stderr}"
            );
        }
        other => panic!("expected LeaseStale from unknown state, got {other:?}"),
    }
}

/// Two stores racing on one key (separate connections, the
/// cross-process shape) must produce exactly one winner; the
/// loser gets `LeadershipContended`, never a silent steal via
/// the DEFERRED read-then-unconditional-upsert window.
#[test]
fn concurrent_acquire_has_exactly_one_winner() {
    use std::sync::{Arc, Barrier};

    let dir = temp_state_dir();
    for round in 0..16 {
        let key = format!("race/key-{round}");
        let barrier = Arc::new(Barrier::new(2));
        // Open both stores up front on this thread: racing
        // `open_in` on a fresh state dir trips the pragma lock
        // and panics one contender before the barrier, wedging
        // the other forever. The race under test is acquire.
        let store_a = open_lease_store(dir.path());
        let store_b = open_lease_store(dir.path());
        let mut handles = Vec::new();
        for (contender, mut store) in [("contender-A", store_a), ("contender-B", store_b)] {
            let barrier = Arc::clone(&barrier);
            let key = key.clone();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                store.acquire(&key, contender, Duration::from_secs(60))
            }));
        }
        let results: Vec<_> = handles
            .into_iter()
            .map(|h| h.join().expect("join"))
            .collect();
        let winners = results.iter().filter(|r| r.is_ok()).count();
        assert_eq!(winners, 1, "round {round}: exactly one winner: {results:?}");
        let loser = results.iter().find(|r| r.is_err()).expect("one loser");
        assert!(
            matches!(loser, Err(CaduceusError::LeadershipContended { .. })),
            "round {round}: loser must be LeadershipContended, got {loser:?}"
        );
    }
}
