//! Same-repo parallel reviews (#578): the per-repo concurrency cap
//! (`per_repo_parallelism`, default 1) plus per-target lease keying.
//!
//! Two operator knobs bound dispatch independently:
//! `worker_parallelism` (global pool permits) and
//! `per_repo_parallelism` (max concurrent distinct targets per
//! repo). Effective same-repo concurrency is
//! `min(global permits available, per-repo cap)`. The identical
//! PR revision (or issue) is never executed twice concurrently at
//! any setting — that exclusion is per-target, enforced by the
//! host-wide lease key `repo:<owner>/<repo>#<pr>@<head_sha>` and
//! the pool's per-target in-process lock.
//!
//! These tests pin: (a) two overlapping same-repo executions of
//! distinct revisions at cap >= 2, (b) the cap defers (requeues via
//! `PoolSaturated`, never terminally fails) the next same-repo
//! admission, (c) same-revision exclusion, (d) default cap 1
//! regression (serial, today's behaviour), and (e) cross-repo
//! concurrency unchanged.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use caduceus::infra::config::Config;
use caduceus::infra::error::CaduceusError;
use caduceus::scheduler::{DrainConfig, LeaseStore, Pool, PoolState};
use caduceus::state::store;

fn drain_config() -> DrainConfig {
    // Short backpressure budget: admissions that must wait on the
    // global semaphore surface `PoolSaturated` quickly.
    DrainConfig::from_seconds_and_ms(5, 100)
}

fn lease_drain_config() -> DrainConfig {
    DrainConfig::from_seconds_and_ms(5, 5_000)
}

/// Per-target lease key for a review revision, mirroring the tick's
/// `format!("repo:{}", review_queue_key(target))` construction.
fn review_lease_key(repo: &str, pr: u64, head_sha: &str) -> String {
    format!("repo:{repo}#{pr}@{head_sha}")
}

fn open_store(dir: &std::path::Path) -> LeaseStore {
    let conn = store::open_in(dir).expect("open SQLite store");
    LeaseStore::new(conn)
}

#[tokio::test]
async fn same_repo_distinct_revisions_overlap_at_cap_two() {
    // GIVEN global parallelism 4 and per-repo cap 2
    let pool = Pool::new(4, drain_config()).with_per_repo_parallelism(2);
    assert_eq!(pool.per_repo_parallelism(), 2);
    let repo = "owner/repo";

    // WHEN two distinct PR revisions of the SAME repo are admitted
    // and both held at once
    let first = pool
        .admit(&review_lease_key(repo, 565, "aaaa1111"), repo)
        .await
        .expect("first same-repo revision admits");
    let second = pool
        .admit(&review_lease_key(repo, 566, "bbbb2222"), repo)
        .await
        .expect("second distinct same-repo revision overlaps at cap 2");

    // THEN both executions are genuinely in flight together
    assert_eq!(pool.state(), PoolState::Active(2));

    drop(first);
    drop(second);
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(pool.state(), PoolState::Idle);
}

#[tokio::test]
async fn per_repo_cap_defers_third_distinct_revision_until_slot_frees() {
    // GIVEN per-repo cap 2 with both slots held by distinct revisions
    let pool = Pool::new(4, drain_config()).with_per_repo_parallelism(2);
    let repo = "owner/repo";
    let held_a = pool
        .admit(&review_lease_key(repo, 1, "aaaa"), repo)
        .await
        .unwrap();
    let held_b = pool
        .admit(&review_lease_key(repo, 2, "bbbb"), repo)
        .await
        .unwrap();

    // WHEN a third distinct revision of the same repo is admitted
    let third = pool.admit(&review_lease_key(repo, 3, "cccc"), repo).await;

    // THEN it is deferred with PoolSaturated — the class the tick
    // requeues with backoff — not a terminal failure, even though
    // global permits remain (4 global, 2 held). The payload is
    // scoped to the binding knob: repo permits held / per-repo cap.
    assert!(
        matches!(
            third,
            Err(CaduceusError::PoolSaturated {
                current_depth: 2,
                max_depth: 2,
            })
        ),
        "third same-repo admission past the cap must requeue with repo-scoped depth, got {third:?}"
    );

    // WHEN a slot frees
    drop(held_a);

    // THEN the deferred revision admits
    let _third = pool
        .admit(&review_lease_key(repo, 3, "cccc"), repo)
        .await
        .expect("deferred revision admits once a cap slot frees");
    drop(held_b);
}

#[tokio::test]
async fn same_revision_never_runs_twice_concurrently() {
    // GIVEN cap 4 (cap is not the binding constraint here) and one
    // revision already admitted
    let pool = Pool::new(4, drain_config()).with_per_repo_parallelism(4);
    let repo = "owner/repo";
    let key = review_lease_key(repo, 565, "6954aa9");
    let held = pool.admit(&key, repo).await.unwrap();

    // WHEN the IDENTICAL revision is admitted again
    let duplicate = pool.admit(&key, repo).await;

    // THEN it is refused (requeued by the caller), never run
    // concurrently alongside the holder
    assert!(
        matches!(duplicate, Err(CaduceusError::PoolSaturated { .. })),
        "identical revision must be refused while held, got {duplicate:?}"
    );

    // WHEN the holder drops, the same revision may run again
    // (sequential re-review of one SHA stays legal)
    drop(held);
    let _rerun = pool
        .admit(&key, repo)
        .await
        .expect("same revision readmits after holder drops");
}

#[tokio::test]
async fn default_cap_one_serializes_same_repo() {
    // GIVEN worker_parallelism 4 and NO explicit per-repo cap —
    // the historical default must preserve serial same-repo drain
    let pool = Pool::new(4, drain_config());
    assert_eq!(
        pool.per_repo_parallelism(),
        1,
        "pool default per-repo cap must be 1"
    );
    let repo = "owner/repo";
    let held = pool
        .admit(&review_lease_key(repo, 565, "aaaa"), repo)
        .await
        .unwrap();

    // THEN a distinct same-repo revision waits (PoolSaturated,
    // repo-scoped payload 1/1)
    let next = pool.admit(&review_lease_key(repo, 566, "bbbb"), repo).await;
    assert!(
        matches!(
            next,
            Err(CaduceusError::PoolSaturated {
                current_depth: 1,
                max_depth: 1,
            })
        ),
        "default cap 1 must serialize same-repo targets, got {next:?}"
    );

    // AND the distinct revision runs once the holder drops
    drop(held);
    let _next = pool
        .admit(&review_lease_key(repo, 566, "bbbb"), repo)
        .await
        .expect("distinct revision admits after holder drops at cap 1");
}

#[tokio::test]
async fn cross_repo_concurrency_unchanged_at_cap_one() {
    // GIVEN the default per-repo cap of 1 and global parallelism 2
    let pool = Pool::new(2, drain_config());

    // WHEN two DIFFERENT repos are admitted
    let a = pool
        .admit(&review_lease_key("owner/repo-a", 1, "aaaa"), "owner/repo-a")
        .await
        .expect("first repo admits");
    let b = pool
        .admit(&review_lease_key("owner/repo-b", 1, "bbbb"), "owner/repo-b")
        .await
        .expect("second repo still overlaps at per-repo cap 1");

    // THEN both are in flight together (cap is per repo, not global)
    assert_eq!(pool.state(), PoolState::Saturated);
    drop(a);
    drop(b);
}

#[tokio::test]
async fn repo_cap_is_case_insensitive() {
    // GIVEN default cap 1 and one target admitted under mixed-case
    // repo_key casing
    let pool = Pool::new(4, drain_config());
    let held = pool
        .admit("repo:Owner/Repo#1@aaaa", "Owner/Repo")
        .await
        .unwrap();

    // WHEN a distinct target of the same repo is admitted under
    // lower-case casing (GitHub slugs are case-insensitive)
    let next = pool.admit("repo:owner/repo#2@bbbb", "owner/repo").await;

    // THEN both casings share one cap semaphore: still refused
    assert!(
        matches!(
            next,
            Err(CaduceusError::PoolSaturated {
                current_depth: 1,
                max_depth: 1,
            })
        ),
        "mixed-case repo_key must share the same cap, got {next:?}"
    );
    drop(held);
}

#[tokio::test]
async fn global_cap_still_binds_when_per_repo_cap_raised() {
    // GIVEN per-repo cap 4 but only 2 global permits: effective
    // same-repo concurrency is min(2 global, 4 per-repo) = 2
    let pool = Pool::new(2, drain_config()).with_per_repo_parallelism(4);
    let repo = "owner/repo";
    let held_a = pool
        .admit(&review_lease_key(repo, 1, "aaaa"), repo)
        .await
        .unwrap();
    let held_b = pool
        .admit(&review_lease_key(repo, 2, "bbbb"), repo)
        .await
        .unwrap();

    // WHEN a third distinct same-repo revision is admitted with no
    // global permit free
    let third = pool.admit(&review_lease_key(repo, 3, "cccc"), repo).await;

    // THEN the global semaphore still bounds it (PoolSaturated)
    assert!(
        matches!(third, Err(CaduceusError::PoolSaturated { .. })),
        "global permits must still bind when the per-repo cap is raised, got {third:?}"
    );
    drop(held_a);
    drop(held_b);
}

#[tokio::test]
async fn lease_backed_distinct_revisions_overlap_across_pools() {
    // GIVEN two pools sharing one LeaseStore (the "two processes"
    // pair) with per-repo cap 2 each
    let dir = tempfile::tempdir().expect("create temp dir");
    let path: PathBuf = dir.path().to_path_buf();
    let store1 = Arc::new(Mutex::new(open_store(&path)));
    let store2 = Arc::new(Mutex::new(open_store(&path)));
    let pool1 = Pool::new(2, lease_drain_config())
        .with_per_repo_parallelism(2)
        .with_lease_store(store1, Duration::from_secs(60));
    let pool2 = Pool::new(2, lease_drain_config())
        .with_per_repo_parallelism(2)
        .with_lease_store(store2, Duration::from_secs(60));
    let repo = "owner/repo";
    let key_pr1 = review_lease_key(repo, 565, "6954aa9");
    let key_pr2 = review_lease_key(repo, 566, "04f86f5");

    // WHEN pool1 holds PR 565's revision and pool2 admits a
    // DIFFERENT revision of the same repo
    let held1 = pool1
        .admit(&key_pr1, repo)
        .await
        .expect("pool1 admits its revision");
    let held2 = pool2
        .admit(&key_pr2, repo)
        .await
        .expect("pool2 admits a distinct same-repo revision (per-target leases)");

    // THEN pool2 cannot also admit pool1's identical revision —
    // host-wide per-target exclusion survives the re-keying
    let duplicate = pool2.admit(&key_pr1, repo).await;
    assert!(
        matches!(duplicate, Err(CaduceusError::PoolSaturated { .. })),
        "identical revision across pools must be refused, got {duplicate:?}"
    );

    // WHEN pool1's holder drops (lease released via RAII)
    drop(held1);

    // THEN pool2 may admit that revision (release -> readmit;
    // fencing token increments on takeover, stale-holder
    // behaviour unchanged)
    let _held1_again = pool2
        .admit(&key_pr1, repo)
        .await
        .expect("revision readmits after cross-pool lease release");
    drop(held2);
}

#[tokio::test]
async fn lease_backed_default_cap_still_serializes_distinct_revisions() {
    // GIVEN one lease-backed pool, global 4, default per-repo cap 1
    let dir = tempfile::tempdir().expect("create temp dir");
    let path: PathBuf = dir.path().to_path_buf();
    let store = Arc::new(Mutex::new(open_store(&path)));
    let pool = Pool::new(4, lease_drain_config()).with_lease_store(store, Duration::from_secs(60));
    let repo = "owner/repo";
    let held = pool
        .admit(&review_lease_key(repo, 565, "aaaa"), repo)
        .await
        .unwrap();

    // THEN a distinct revision of the same repo is deferred by the
    // cap (repo-scoped payload 1/1) even though its own lease key
    // is free
    let next = pool.admit(&review_lease_key(repo, 566, "bbbb"), repo).await;
    assert!(
        matches!(
            next,
            Err(CaduceusError::PoolSaturated {
                current_depth: 1,
                max_depth: 1,
            })
        ),
        "default cap 1 must serialize lease-backed same-repo targets, got {next:?}"
    );

    drop(held);
    let _next = pool
        .admit(&review_lease_key(repo, 566, "bbbb"), repo)
        .await
        .expect("distinct revision admits after holder drops");
}

// --- Config surface -------------------------------------------------

fn load_config(body: &str) -> Result<Config, CaduceusError> {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("config.yaml");
    let body = body.replace("__TMP__", &dir.path().to_string_lossy());
    std::fs::write(&path, body).expect("write config");
    Config::load_from(&path)
}

fn trusted_host_base() -> String {
    "worker_command: [\"python3\", \"/tmp/bridge.py\"]\n\
     state_dir: \"__TMP__/state\"\n\
     reduced_containment_acknowledged: true\n"
        .to_string()
}

#[test]
fn per_repo_parallelism_defaults_to_one() {
    let cfg = load_config(&trusted_host_base()).expect("config loads");
    assert_eq!(cfg.per_repo_parallelism, 1);
    assert_eq!(cfg.worker_parallelism, 1, "global default unchanged");
}

#[test]
fn per_repo_parallelism_explicit_value_loads() {
    let cfg = load_config(&format!(
        "{}worker_parallelism: 4\nper_repo_parallelism: 4\n",
        trusted_host_base()
    ))
    .expect("config loads");
    assert_eq!(cfg.worker_parallelism, 4);
    assert_eq!(cfg.per_repo_parallelism, 4);
}

#[test]
fn per_repo_parallelism_may_exceed_worker_parallelism() {
    // The knobs are independent: a per-repo cap above the global
    // pool is legal (the global semaphore binds), never clamped
    // or rejected at load.
    let cfg = load_config(&format!(
        "{}worker_parallelism: 2\nper_repo_parallelism: 8\n",
        trusted_host_base()
    ))
    .expect("config loads");
    assert_eq!(cfg.per_repo_parallelism, 8);
}

#[test]
fn per_repo_parallelism_zero_is_rejected() {
    let err = load_config(&format!("{}per_repo_parallelism: 0\n", trusted_host_base()))
        .expect_err("0 must fail config load (no unbounded meaning)");
    let msg = format!("{err}");
    assert!(
        msg.contains("per_repo_parallelism must be > 0"),
        "got: {msg}"
    );
}

#[test]
fn tick_pool_builder_carries_configured_per_repo_cap() {
    // The config-to-pool wiring used by `run_blocking` must carry
    // the parsed knob into the pool (auto-review gen-1 warning):
    // dropping the builder call would otherwise leave every
    // pool-level test green while production ignored the setting.
    let cfg = load_config(&format!(
        "{}worker_parallelism: 4\nper_repo_parallelism: 3\n",
        trusted_host_base()
    ))
    .expect("config loads");
    let pool = caduceus::daemon::tick::build_worker_pool(&cfg);
    assert_eq!(pool.per_repo_parallelism(), 3);

    // And the default (absent key) wires through as cap 1.
    let cfg_default = load_config(&trusted_host_base()).expect("config loads");
    let pool_default = caduceus::daemon::tick::build_worker_pool(&cfg_default);
    assert_eq!(pool_default.per_repo_parallelism(), 1);
}

#[test]
fn test_defaults_carry_per_repo_default() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = Config::test_defaults(dir.path());
    assert_eq!(cfg.per_repo_parallelism, 1);
}
