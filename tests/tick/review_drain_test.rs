//! Drive the real tick from seeded queue entries to isolate dispatch from discovery.

use std::sync::Arc;

use caduceus::config::{
    Config, LoadContext, PublicationMode, RawConfig, RawSandboxConfig, ReviewConfig,
};
use caduceus::github::{Client, HttpCache};
use caduceus::meta::TickOutcome;
use caduceus::orchestration::SystemClock;
use caduceus::review::{RepositoryId, ReviewTarget};
use caduceus::scheduler::{Pool, PoolState};
use caduceus::state::review::{ReviewPhase, ReviewStore};
use caduceus::tick::build_worker_pool as make_pool;
use caduceus::worktree::GitRunner;
use serde_json::json;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{method, path, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::tempdir;

fn repo_id() -> RepositoryId {
    RepositoryId {
        owner: "owner".to_string(),
        repo: "r".to_string(),
    }
}

fn seed_review_entries(state_dir: &std::path::Path, count: u64) {
    let store = ReviewStore::open(state_dir).expect("review store opens");
    for n in 1..=count {
        let sha = format!("{:040x}", n);
        store
            .enqueue_review(&ReviewTarget {
                repository: repo_id(),
                pull_request: n,
                head_sha: sha.clone(),
                base_sha: sha.clone(),
                base_ref: "main".to_string(),
                merge_base: sha.clone(),
            })
            .expect("enqueue review target");
    }
}

fn tick_cfg(base: &std::path::Path, api_base: &str, review: Option<ReviewConfig>) -> Config {
    let raw = RawConfig {
        state_dir: Some(base.join("state")),
        watched_repos: Some(vec!["owner/r".to_string()]),
        sandbox: Some(RawSandboxConfig {
            image: Some("caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let ctx = LoadContext {
        ..Default::default()
    };
    let mut cfg = Config::from_raw(raw, &ctx).expect("config");
    cfg.sandbox = None;
    cfg.workdir_base = base.to_path_buf();
    cfg.api_base = api_base.to_string();
    cfg.review = review;
    cfg
}

async fn run_tick(
    cfg: Config,
    server: &MockServer,
    pool: Arc<Pool>,
) -> caduceus::error::CaduceusResult<TickOutcome> {
    Mock::given(method("GET"))
        .and(path("/repos/owner/r/issues"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(server)
        .await;
    let mut cfg = cfg;
    cfg.api_base = server.uri();
    let cache = HttpCache::open(&cfg.state_dir).expect("cache opens");
    let client = Client::with_cache(&cfg, cache).expect("client builds");
    let clock: Arc<dyn caduceus::orchestration::Clock> = Arc::new(SystemClock);
    let git = GitRunner::new(&cfg);
    let services = caduceus::orchestration::Services::production(
        &cfg,
        clock,
        Arc::new(client),
        git,
        Arc::clone(&pool),
        Arc::new(caduceus::infra::disk::DiskPressureGuard::disabled()),
    );
    caduceus::tick::tick(cfg, services, pool, CancellationToken::new()).await
}

fn review_phases(state_dir: &std::path::Path) -> Vec<ReviewPhase> {
    ReviewStore::open(state_dir)
        .expect("review store opens")
        .review_queue_snapshot()
        .expect("review queue snapshot")
        .entries
        .values()
        .map(|e| e.phase)
        .collect()
}

fn counts(phases: Vec<ReviewPhase>) -> (usize, usize, usize) {
    let queued = phases.iter().filter(|p| **p == ReviewPhase::Queued).count();
    let skipped = phases
        .iter()
        .filter(|p| **p == ReviewPhase::Skipped)
        .count();
    let other = phases.len() - queued - skipped;
    (queued, skipped, other)
}

#[tokio::test]
async fn budget_limits_reviews_claimed_per_tick() {
    let base = tempdir("review-drain-budget");
    let server = MockServer::start().await;
    let mut cfg = tick_cfg(&base, &server.uri(), Some(ar_config()));
    cfg.max_reviews_per_tick = 2;
    cfg.git_timeout_seconds = 30;
    seed_review_entries(&cfg.state_dir, 3);

    // Discovery sees no pull requests (no admission work); each
    // claimed entry's PR fetch 404s → quiet skip.
    Mock::given(method("GET"))
        .and(path("/repos/owner/r/pulls"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path_regex(r"/repos/owner/r/pulls/[0-9]+"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;

    let outcome = run_tick(cfg.clone(), &server, make_pool(&cfg))
        .await
        .expect("tick runs");
    // The tick's final outcome derives from the POLL phase (any_200
    // from the empty 200 issue list), mirroring the issue drain where
    // claim outcomes are folded via http_status/last_error, not the
    // outcome enum. The review drain's contract is observable in the
    // QUEUE: exactly `max_reviews_per_tick` entries claimed.
    let _ = outcome;

    let (queued, skipped, other) = counts(review_phases(&cfg.state_dir));
    assert_eq!(queued, 1, "the third entry must stay queued (budget = 2)");
    assert_eq!(skipped, 2, "two entries must be claimed and skipped");
    assert_eq!(other, 0);
}

#[tokio::test]
async fn disabled_review_never_claims() {
    let base = tempdir("review-drain-disabled");
    let server = MockServer::start().await;
    let mut cfg = tick_cfg(&base, &server.uri(), None);
    cfg.max_reviews_per_tick = 0;
    seed_review_entries(&cfg.state_dir, 2);

    Mock::given(method("GET"))
        .and(path("/repos/owner/r/pulls"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;

    let outcome = run_tick(cfg.clone(), &server, make_pool(&cfg))
        .await
        .expect("tick runs");
    assert_eq!(outcome, TickOutcome::IdleEmpty);

    let (queued, skipped, other) = counts(review_phases(&cfg.state_dir));
    assert_eq!(queued, 2, "no claims when review is disabled");
    assert_eq!(skipped, 0);
    assert_eq!(other, 0);
}

#[tokio::test]
async fn dry_run_leaves_review_queue_untouched() {
    let base = tempdir("review-drain-dry-run");
    let server = MockServer::start().await;
    let mut cfg = tick_cfg(&base, &server.uri(), Some(ar_config()));
    cfg.dry_run = true;
    cfg.max_reviews_per_tick = 0;
    seed_review_entries(&cfg.state_dir, 2);

    Mock::given(method("GET"))
        .and(path("/repos/owner/r/pulls"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;

    let outcome = run_tick(cfg.clone(), &server, make_pool(&cfg))
        .await
        .expect("tick runs");
    assert_eq!(outcome, TickOutcome::IdleEmpty);

    let (queued, skipped, other) = counts(review_phases(&cfg.state_dir));
    assert_eq!(queued, 2, "dry-run must not claim review entries");
    assert_eq!(skipped, 0);
    assert_eq!(other, 0);
}

fn ar_config() -> ReviewConfig {
    ReviewConfig {
        instruction: String::new(),
        show_spend: false,
        tool_batching: false,
        coverage_token_nudge: false,
        saturation_clean_exit_guard: false,
        checks_enabled: true,
        min_display_confidence: None,
        draft_pull_requests: false,
        rerun_command: "/caduceus review".to_string(),
        fork_policy: None,
        publication_mode: PublicationMode::Update,
        engine: caduceus::config::ReviewEngine::Oci,
        gate_mode: caduceus::config::GateMode::SeverityVerdict,
        require_ci_pass: false,
        cancel_if_merged: true,
        merge_poll_interval_seconds: 30,
        token_ceiling: 6_000_000,
        max_changed_files: caduceus::infra::config::DEFAULT_MAX_CHANGED_FILES,
        budget_preset: caduceus::infra::config::BudgetPreset::Recommended,
        limits: caduceus::infra::config::ExpertLimits::default(),
        usd_ceiling_micro: None,
        usd_pricing_lookup: false,
        usd_rates: Default::default(),
        usd_rate_sources: Default::default(),
    }
}

#[tokio::test]
async fn pool_saturation_requeues_review_with_backoff() {
    // A different repository keeps the per-repo gate clear. Only the global permit is busy.
    assert_saturated_requeue("owner/other", 1, PoolState::Saturated).await;
}

#[tokio::test]
async fn repo_saturation_requeues_review_with_global_capacity_left() {
    assert_saturated_requeue("owner/r", 2, PoolState::Active(1)).await;
}

async fn assert_saturated_requeue(held_repo: &str, global: u32, expected: PoolState) {
    let base = tempdir("review-drain-saturated");
    let server = MockServer::start().await;
    let mut cfg = tick_cfg(&base, &server.uri(), Some(ar_config()));
    cfg.worker_parallelism = global;
    cfg.per_repo_parallelism = 1;
    cfg.backpressure_budget_ms = 25;
    cfg.max_reviews_per_tick = 1;
    cfg.git_timeout_seconds = 30;
    seed_review_entries(&cfg.state_dir, 1);

    let pool = make_pool(&cfg);
    let held = pool
        .admit(&format!("repo:{held_repo}#2@held"), held_repo)
        .await
        .expect("hold an unrelated target");
    assert_eq!(pool.state(), expected);

    Mock::given(method("GET"))
        .and(path("/repos/owner/r/pulls"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;

    let start = chrono::Utc::now();
    tokio::time::timeout(
        std::time::Duration::from_secs(15),
        run_tick(cfg.clone(), &server, pool.clone()),
    )
    .await
    .expect("tick stalled while a permit was held")
    .expect("tick runs");
    assert_eq!(pool.state(), expected);
    assert!(
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|request| request.url.path() != "/repos/owner/r/pulls/1"),
        "saturated work reached the worker's PR fetch"
    );

    let queue = ReviewStore::open(&cfg.state_dir)
        .expect("review store opens")
        .review_queue_snapshot()
        .expect("snapshot");
    assert_eq!(queue.entries.len(), 1);
    let entry = queue.entries.values().next().unwrap();
    assert_eq!(entry.target.pull_request, 1);
    assert_eq!(entry.phase, ReviewPhase::Queued);
    assert_eq!(
        entry.attempts, 0,
        "pool saturation is not worker-attributable"
    );
    assert_eq!(entry.last_run_id, None);
    assert!(
        entry.next_attempt_at.expect("backoff scheduled")
            >= start + chrono::Duration::seconds(cfg.retry_backoff_seconds as i64)
    );
    assert!(
        entry
            .last_error
            .as_deref()
            .unwrap_or_default()
            .contains("pool saturated"),
        "requeue reason must record the pool-saturation error"
    );
    assert_eq!(leftover_review_claims(&cfg.state_dir), 0);
    let conn = caduceus::state::store::open_in(&cfg.state_dir).unwrap();
    let key = caduceus::state::review::review_queue_key(&entry.target);
    let state: String = conn
        .query_row(
            "SELECT state FROM leases WHERE issue_key = ?1",
            [format!("repo:{key}")],
            |row| row.get(0),
        )
        .expect("attempted admission created a lease");
    assert_eq!(state, "released");
    drop(held);
    assert_eq!(pool.state(), PoolState::Idle);
    pool.admit(&format!("repo:{key}"), "owner/r")
        .await
        .expect("capacity restored");
}

/// Dispatch pin: a seeded-open LLM-provider circuit blocks the
/// claim at the dispatch gate — the entry requeues
/// infrastructure-classed (attempts untouched, backoff set) and
/// the LLM endpoint is never called. This pin proves the gate
/// wiring itself.
#[tokio::test]
async fn llm_circuit_open_blocks_claim_before_engine() {
    let base = tempdir("review-drain-llm-circuit");
    let server = MockServer::start().await;
    let mut cfg = tick_cfg(&base, &server.uri(), Some(ar_config()));
    cfg.llm.base_url = Some(server.uri());
    cfg.git_timeout_seconds = 30;
    seed_review_entries(&cfg.state_dir, 1);

    let origin = caduceus::daemon::tick::llm_circuit::scope_id_for(cfg.llm.base_url.as_deref())
        .expect("fake LLM origin normalises");
    {
        let conn = caduceus::state::store::open_in(&cfg.state_dir).expect("state connection opens");
        let store = caduceus::scheduler::circuit::CircuitStore::new(
            conn,
            caduceus::scheduler::circuit::CircuitConfig::from_config(&cfg),
        );
        for _ in 0..3 {
            store
                .record_failure("provider", &origin, &SystemClock)
                .expect("seed LLM failure");
        }
    }

    run_tick(cfg.clone(), &server, make_pool(&cfg))
        .await
        .expect("tick completes");

    let entry = ReviewStore::open(&cfg.state_dir)
        .expect("review store opens")
        .review_queue_snapshot()
        .expect("snapshot")
        .entries
        .values()
        .find(|e| e.target.pull_request == 1)
        .expect("review entry")
        .clone();
    assert_eq!(
        entry.phase,
        ReviewPhase::Queued,
        "circuit-blocked claim requeues instead of quiet-skipping"
    );
    assert_eq!(
        entry.attempts, 0,
        "circuit block is not worker-attributable"
    );
    assert!(entry.next_attempt_at.is_some(), "backoff must be scheduled");

    let requests = server.received_requests().await.expect("request log");
    let paths: Vec<&str> = requests.iter().map(|r| r.url.path()).collect();
    assert!(
        paths.iter().all(|p| !p.contains("chat")),
        "gate blocks before any LLM call; saw {paths:?}"
    );
}

/// Dispatch pin: with threshold+K consecutive
/// failures on a fresh probe mark, claimed entries sweep to
/// NeedsAttention per-entry (attempts untouched, zero LLM calls).
#[tokio::test]
async fn llm_circuit_exhausted_sweeps_claims_to_needs_attention() {
    let base = tempdir("review-drain-llm-exhausted");
    let server = MockServer::start().await;
    let mut cfg = tick_cfg(&base, &server.uri(), Some(ar_config()));
    cfg.llm.base_url = Some(server.uri());
    cfg.git_timeout_seconds = 30;
    seed_review_entries(&cfg.state_dir, 2);

    let origin = caduceus::daemon::tick::llm_circuit::scope_id_for(cfg.llm.base_url.as_deref())
        .expect("fake LLM origin normalises");
    {
        let conn = caduceus::state::store::open_in(&cfg.state_dir).expect("state connection opens");
        let store = caduceus::scheduler::circuit::CircuitStore::new(
            conn,
            caduceus::scheduler::circuit::CircuitConfig::from_config(&cfg),
        );
        let clock = caduceus::orchestration::SystemClock;
        for _ in 0..3 {
            store
                .record_failure("provider", &origin, &clock)
                .expect("seed threshold failure");
        }
        for _ in 0..3 {
            store
                .record_probe_result("provider", &origin, false, &clock)
                .expect("seed probe failure");
        }
        store
            .mark_forced_probe("provider", &origin, &clock)
            .expect("fresh probe mark");
    }

    run_tick(cfg.clone(), &server, make_pool(&cfg))
        .await
        .expect("tick completes");

    let snapshot = ReviewStore::open(&cfg.state_dir)
        .expect("review store opens")
        .review_queue_snapshot()
        .expect("snapshot");
    assert_eq!(snapshot.entries.len(), 2);
    for entry in snapshot.entries.values() {
        assert_eq!(
            entry.phase,
            ReviewPhase::NeedsAttention,
            "exhausted claims sweep per-entry"
        );
        assert_eq!(entry.attempts, 0, "sweep is not worker-attributable");
    }

    let requests = server.received_requests().await.expect("request log");
    let paths: Vec<&str> = requests.iter().map(|r| r.url.path()).collect();
    assert!(
        paths.iter().all(|p| !p.contains("chat")),
        "sweep spends zero LLM tokens; saw {paths:?}"
    );
}

fn seed_llm_max_degraded(state_dir: &std::path::Path, origin: &str) {
    let conn = caduceus::state::store::open_in(state_dir).expect("state connection opens");
    let store = caduceus::scheduler::circuit::CircuitStore::new(
        conn,
        caduceus::scheduler::circuit::CircuitConfig::test_defaults(),
    );
    for _ in 0..3 {
        store
            .record_failure("provider", origin, &SystemClock)
            .expect("seed LLM failure");
    }
    store
        .conn()
        .execute(
            "UPDATE circuit_state SET opened_at = opened_at - 86400
             WHERE scope = 'provider' AND scope_id = ?1",
            rusqlite::params![origin],
        )
        .expect("age LLM circuit to max degraded");
}

fn llm_last_probe_at(state_dir: &std::path::Path, origin: &str) -> Option<i64> {
    let conn = caduceus::state::store::open_in(state_dir).expect("state connection opens");
    conn.query_row(
        "SELECT last_probe_at FROM circuit_state WHERE scope = 'provider' AND scope_id = ?1",
        rusqlite::params![origin],
        |row| row.get(0),
    )
    .expect("read LLM last_probe_at")
}

/// A repository circuit block must not stamp the LLM forced-probe
/// mark: the claim never reached the provider gate.
#[tokio::test]
async fn repo_circuit_block_does_not_burn_llm_forced_probe() {
    let base = tempdir("review-drain-llm-probe-repo-block");
    let server = MockServer::start().await;
    let mut cfg = tick_cfg(&base, &server.uri(), Some(ar_config()));
    cfg.llm.base_url = Some(server.uri());
    cfg.git_timeout_seconds = 30;
    seed_review_entries(&cfg.state_dir, 1);

    let origin = caduceus::daemon::tick::llm_circuit::scope_id_for(cfg.llm.base_url.as_deref())
        .expect("fake LLM origin normalises");
    seed_llm_max_degraded(&cfg.state_dir, &origin);
    {
        let conn = caduceus::state::store::open_in(&cfg.state_dir).expect("state connection opens");
        let store = caduceus::scheduler::circuit::CircuitStore::new(
            conn,
            caduceus::scheduler::circuit::CircuitConfig::from_config(&cfg),
        );
        for _ in 0..3 {
            store
                .record_failure("repository", "owner/r", &SystemClock)
                .expect("seed repo failure");
        }
    }

    run_tick(cfg.clone(), &server, make_pool(&cfg))
        .await
        .expect("tick completes");

    let queue = ReviewStore::open(&cfg.state_dir)
        .unwrap()
        .review_queue_snapshot()
        .unwrap();
    let entry = queue.entries.values().next().unwrap();
    assert_eq!(entry.phase, ReviewPhase::Queued);
    assert_eq!(entry.attempts, 0);
    assert!(entry.next_attempt_at.is_some());
    assert!(entry
        .last_error
        .as_deref()
        .unwrap()
        .contains("circuit open for repository:owner/r"));
    assert_eq!(leftover_review_claims(&cfg.state_dir), 0);
    assert_eq!(
        llm_last_probe_at(&cfg.state_dir, &origin),
        None,
        "repo-blocked claim must not consume the LLM forced-probe slot"
    );
}

/// Pool saturation after a deferred LLM admit must leave the
/// forced-probe slot free for a later successful admission.
#[tokio::test]
async fn pool_saturation_does_not_burn_llm_forced_probe() {
    let base = tempdir("review-drain-llm-probe-pool");
    let server = MockServer::start().await;
    let mut cfg = tick_cfg(&base, &server.uri(), Some(ar_config()));
    cfg.llm.base_url = Some(server.uri());
    cfg.worker_parallelism = 1;
    cfg.max_reviews_per_tick = 0;
    cfg.git_timeout_seconds = 30;
    seed_review_entries(&cfg.state_dir, 1);

    let origin = caduceus::daemon::tick::llm_circuit::scope_id_for(cfg.llm.base_url.as_deref())
        .expect("fake LLM origin normalises");
    seed_llm_max_degraded(&cfg.state_dir, &origin);

    let pool = make_pool(&cfg);
    let _held_permit = pool
        .admit("repo:owner/r", "owner/r")
        .await
        .expect("test holds the only permit");

    run_tick(cfg.clone(), &server, pool)
        .await
        .expect("tick completes");

    assert_eq!(
        llm_last_probe_at(&cfg.state_dir, &origin),
        None,
        "pool-saturated claim must not consume the LLM forced-probe slot"
    );
}

fn seed_llm_half_open(state_dir: &std::path::Path, origin: &str) {
    let conn = caduceus::state::store::open_in(state_dir).expect("state connection opens");
    let store = caduceus::scheduler::circuit::CircuitStore::new(
        conn,
        caduceus::scheduler::circuit::CircuitConfig::test_defaults(),
    );
    for _ in 0..3 {
        store
            .record_failure("provider", origin, &SystemClock)
            .expect("seed LLM failure");
    }
    store
        .conn()
        .execute(
            "UPDATE circuit_state SET state = 'half_open', last_probe_at = NULL
             WHERE scope = 'provider' AND scope_id = ?1",
            rusqlite::params![origin],
        )
        .expect("seed LLM half-open");
}

fn leftover_review_claims(state_dir: &std::path::Path) -> usize {
    std::fs::read_dir(state_dir.join("review-claims"))
        .expect("read review claims")
        .count()
}

/// Pool saturation after a deferred half-open admit must leave the
/// LLM probe slot free: the Open/HalfOpen stamp waits for pool.admit.
#[tokio::test]
async fn pool_saturation_does_not_burn_llm_half_open_probe() {
    let base = tempdir("review-drain-llm-half-open-pool");
    let server = MockServer::start().await;
    let mut cfg = tick_cfg(&base, &server.uri(), Some(ar_config()));
    cfg.llm.base_url = Some(server.uri());
    cfg.worker_parallelism = 1;
    cfg.max_reviews_per_tick = 0;
    cfg.git_timeout_seconds = 30;
    seed_review_entries(&cfg.state_dir, 1);

    let origin = caduceus::daemon::tick::llm_circuit::scope_id_for(cfg.llm.base_url.as_deref())
        .expect("fake LLM origin normalises");
    seed_llm_half_open(&cfg.state_dir, &origin);

    let pool = make_pool(&cfg);
    let _held_permit = pool
        .admit("repo:owner/r", "owner/r")
        .await
        .expect("test holds the only permit");

    run_tick(cfg.clone(), &server, pool)
        .await
        .expect("tick completes");

    assert_eq!(
        llm_last_probe_at(&cfg.state_dir, &origin),
        None,
        "pool-saturated claim must not consume the LLM half-open probe slot"
    );
}

/// A probing claim that exits before the engine (PR 404 skip) must
/// clear `last_probe_at` so a later tick can probe immediately.
#[tokio::test]
async fn pre_engine_exit_releases_llm_half_open_probe() {
    let base = tempdir("review-drain-llm-half-open-early-exit");
    let server = MockServer::start().await;
    let mut cfg = tick_cfg(&base, &server.uri(), Some(ar_config()));
    cfg.llm.base_url = Some(server.uri());
    cfg.git_timeout_seconds = 30;
    seed_review_entries(&cfg.state_dir, 1);

    let origin = caduceus::daemon::tick::llm_circuit::scope_id_for(cfg.llm.base_url.as_deref())
        .expect("fake LLM origin normalises");
    seed_llm_half_open(&cfg.state_dir, &origin);

    Mock::given(method("GET"))
        .and(path("/repos/owner/r/pulls"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path_regex(r"/repos/owner/r/pulls/[0-9]+"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;

    run_tick(cfg.clone(), &server, make_pool(&cfg))
        .await
        .expect("tick completes");

    assert_eq!(
        llm_last_probe_at(&cfg.state_dir, &origin),
        None,
        "pre-engine exit must release the half-open probe mark"
    );
}

/// A corrupt circuit_state row after claim must requeue the review
/// instead of stranding an InProgress live-PID claim.
#[tokio::test]
async fn corrupt_circuit_row_requeues_claimed_review() {
    let base = tempdir("review-drain-corrupt-circuit");
    let server = MockServer::start().await;
    let mut cfg = tick_cfg(&base, &server.uri(), Some(ar_config()));
    cfg.git_timeout_seconds = 30;
    seed_review_entries(&cfg.state_dir, 1);

    {
        let conn = caduceus::state::store::open_in(&cfg.state_dir).expect("state connection opens");
        conn.execute(
            "INSERT INTO circuit_state (scope, scope_id, state, consecutive_failures)
             VALUES ('repository', 'owner/r', 'not-a-state', 1)",
            [],
        )
        .expect("seed corrupt circuit row");
    }

    run_tick(cfg.clone(), &server, make_pool(&cfg))
        .await
        .expect("tick must reach circuit admission");

    let queue = ReviewStore::open(&cfg.state_dir)
        .unwrap()
        .review_queue_snapshot()
        .unwrap();
    assert_eq!(queue.entries.len(), 1);
    let entry = queue.entries.values().next().unwrap();
    assert_eq!(entry.phase, ReviewPhase::Queued);
    assert!(entry.next_attempt_at.is_some(), "missing retry after claim");
    let error = entry.last_error.as_deref().expect("missing requeue reason");
    assert!(
        error.contains("unknown circuit state: not-a-state"),
        "{error}"
    );
    assert_eq!(
        leftover_review_claims(&cfg.state_dir),
        0,
        "dispatch error must not leave a live claim file"
    );
}

/// A worker-observed GitHub RateLimited error updates StateMeta and
/// arms next_allowed_poll_at.
#[tokio::test]
async fn worker_rate_limited_arms_cadence_gate() {
    let base = tempdir("review-drain-worker-rate-limit");
    let server = MockServer::start().await;
    let mut cfg = tick_cfg(&base, &server.uri(), Some(ar_config()));
    cfg.git_timeout_seconds = 30;
    seed_review_entries(&cfg.state_dir, 1);

    Mock::given(method("GET"))
        .and(path("/repos/owner/r/pulls"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .mount(&server)
        .await;
    let reset_at = (chrono::Utc::now().timestamp() + 300).to_string();
    Mock::given(method("GET"))
        .and(path_regex(r"/repos/owner/r/pulls/[0-9]+"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("x-ratelimit-remaining", "0")
                .insert_header("x-ratelimit-reset", reset_at.as_str())
                .insert_header("retry-after", "180")
                .set_body_string("too many requests"),
        )
        .mount(&server)
        .await;

    let outcome = run_tick(cfg.clone(), &server, make_pool(&cfg))
        .await
        .expect("tick completes");
    assert_eq!(outcome, TickOutcome::RateLimited);

    let meta = caduceus::meta::MetaStore::open(&cfg.state_dir)
        .expect("meta opens")
        .snapshot();
    let rate = meta.rate_limit.expect("rate_limit observation persisted");
    assert_eq!(rate.remaining, 0);
    assert!(
        meta.next_allowed_poll_at.is_some(),
        "RateLimited tick must arm next_allowed_poll_at"
    );
    assert_eq!(review_phases(&cfg.state_dir), vec![ReviewPhase::Queued]);
}
