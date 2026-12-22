//! Integration tests for worker pool drain.
//!
//! Tests cover:
//! - Direct async drain with in-flight workers
//! - Drain blocks new admissions
//! - Drain rejects with DrainTimeout when draining
//! - Drain timeout when workers exceed drain deadline

use std::sync::Arc;

use caduceus::scheduler::{DrainConfig, Pool, PoolState};

fn drain_config() -> DrainConfig {
    DrainConfig::from_seconds_and_ms(10, 100) // 10s drain, 100ms backpressure
}

#[tokio::test]
async fn drain_completes_when_workers_finish() {
    // GIVEN 2 workers are in-flight (pool is at capacity 2/2)
    let pool = Arc::new(Pool::new(2, drain_config()));
    let p1 = pool.admit("owner/repo-a", "owner/repo-a").await.unwrap();
    let p2 = pool.admit("owner/repo-b", "owner/repo-b").await.unwrap();

    // Start drain in background
    let pool_clone = Arc::clone(&pool);
    let drain_handle = tokio::spawn(async move { pool_clone.drain().await });

    // Yield once so the spawned drain task gets a chance to set the
    // draining flag before the test's admit call below. Without this,
    // the admit may race past the flag check and return `PoolSaturated`
    // (which is also a valid rejection during drain — the test is
    // order-tolerant by design).
    tokio::task::yield_now().await;

    // During drain, new admissions are rejected. The rejection may
    // arrive as either `DrainTimeout` (drain flag was set first) or
    // `PoolSaturated` (semaphore was full first). Both are valid
    // "drain in progress" responses.
    let admit_result = pool.admit("owner/repo-c", "owner/repo-c").await;
    assert!(
        matches!(
            &admit_result,
            Err(caduceus::CaduceusError::DrainTimeout { .. })
                | Err(caduceus::CaduceusError::PoolSaturated { .. })
        ),
        "admit should be rejected during drain, got {admit_result:?}"
    );

    // Release the permits so drain can complete
    drop(p1);
    drop(p2);

    drain_handle.await.unwrap();

    // Pool is in Draining state after drain
    assert_eq!(pool.state(), PoolState::Draining);
}

#[tokio::test]
async fn drain_with_no_active_workers_completes_immediately() {
    // GIVEN a pool with no active workers
    let pool = Pool::new(2, drain_config());
    assert_eq!(pool.state(), PoolState::Idle);

    // WHEN drain is triggered
    assert!(!pool.drain().await, "idle drain must not report a timeout");

    // THEN it completes immediately
    assert_eq!(pool.state(), PoolState::Draining);
}

#[tokio::test]
async fn drain_rejects_new_admissions_until_workers_complete() {
    // GIVEN one in-flight worker (1/2 slots used, room for one more)
    let pool = Arc::new(Pool::new(2, drain_config()));
    let _p1 = pool.admit("owner/repo-a", "owner/repo-a").await.unwrap();

    // Start drain
    let pool_clone = Arc::clone(&pool);
    let drain_handle = tokio::spawn(async move { pool_clone.drain().await });

    // Yield once so the spawned drain task gets a chance to set the
    // draining flag before the test's admit call below. Without this,
    // admit may return `Ok(Admitted)` because the pool still has a
    // free permit slot and the drain flag is not yet set.
    tokio::task::yield_now().await;

    // New admissions are rejected during drain with DrainTimeout.
    let err = pool
        .admit("owner/repo-new", "owner/repo-new")
        .await
        .unwrap_err();
    assert!(
        matches!(&err, caduceus::CaduceusError::DrainTimeout { .. }),
        "expected DrainTimeout during drain, got {err}"
    );

    // Release worker so drain completes
    drop(_p1);
    drain_handle.await.unwrap();
}

#[tokio::test]
async fn drain_timeout_when_workers_exceed_deadline() {
    // GIVEN a pool with 1 slot, a long-running worker holding it,
    // and a very short drain timeout
    let short_drain = DrainConfig::from_seconds_and_ms(0, 100); // 0s drain timeout
    let pool = Arc::new(Pool::new(1, short_drain));
    let _admitted = pool.admit("owner/repo-a", "owner/repo-a").await.unwrap();

    // WHEN drain is triggered — the worker holds the only permit
    // for longer than the drain timeout
    assert!(
        pool.drain().await,
        "drain must report timeout while a permit is still held"
    );

    // THEN drain returns immediately (timeout was 0s) while the
    // worker is still in-flight — the drain didn't wait long enough
    // to acquire the permit, but it completed without panicking.
    // (The outstanding-permit timeout warning is logged inside
    // the pool; the pool tracks permits, not run ids — #878.)
    assert_eq!(pool.state(), PoolState::Draining);
}

#[tokio::test]
async fn drain_waits_for_in_flight_permit_despite_free_slot() {
    // #878 regression pin: with one of two permits held and one
    // free, drain must keep waiting for the held permit. The
    // pre-fix loop dropped each acquired permit immediately, so
    // it cycled the free permit and returned at once while a
    // worker was still in flight.
    let pool = Arc::new(Pool::new(2, drain_config()));
    let p1 = pool.admit("owner/repo-a", "owner/repo-a").await.unwrap();

    let pool_clone = Arc::clone(&pool);
    let drain_handle = tokio::spawn(async move { pool_clone.drain().await });
    tokio::task::yield_now().await;
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;

    assert!(
        !drain_handle.is_finished(),
        "drain returned while a permit was still held by an in-flight run"
    );

    drop(p1);
    assert!(
        !drain_handle.await.unwrap(),
        "drain that completes after release must not report a timeout"
    );
}
