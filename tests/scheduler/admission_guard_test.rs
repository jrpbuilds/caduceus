use caduceus::scheduler::{DrainConfig, Pool, PoolState};

#[tokio::test]
async fn admission_guard_enforces_parallelism_cap() {
    let pool = Pool::new(2, DrainConfig::from_seconds_and_ms(5, 100));
    let _admit_a = pool.admit("owner/repo-a", "owner/repo-a").await.unwrap();
    let _admit_b = pool.admit("owner/repo-b", "owner/repo-b").await.unwrap();

    assert_eq!(pool.state(), PoolState::Saturated);

    let err = pool
        .admit("owner/repo-c", "owner/repo-c")
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            caduceus::CaduceusError::PoolSaturated {
                current_depth: 2,
                max_depth: 2,
            }
        ),
        "expected PoolSaturated {{ current_depth: 2, max_depth: 2 }}, got {err}"
    );
}
