//! PR-surface circuit tests (PRs-disabled / gone repos).
//!
//! Asserts on `circuit_state` rows and wiremock request counts — the
//! crate has no log-capture harness. Uses the extended
//! `*_with_surface` seams so one `Mutex<CircuitStore>` + `FakeClock`
//! persist across successive step calls.

use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Mutex;

use caduceus::config::{Config, PublicationMode, ReviewConfig};
use caduceus::daemon::tick::pr_surface::{
    admit, classify_probe, Admission, PrListCache, ProbeResult, UnavailableReason, PR_SURFACE_SCOPE,
};
use caduceus::daemon::tick::review_discovery::poll_review_step_for_tests_with_surface;
use caduceus::daemon::tick::review_rerun::poll_rerun_step_for_tests_with_surface;
use caduceus::error::CaduceusError;
use caduceus::github::{Client, HttpCache};
use caduceus::review::RepositoryId;
use caduceus::scheduler::circuit::{CircuitConfig, CircuitState, CircuitStore};
use caduceus::state::review::ReviewStore;
use caduceus::worktree::GitRunner;
use caduceus::Clock;
use fixtures::FakeClock;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::tempdir;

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
        budget_preset: caduceus::config::BudgetPreset::Recommended,
        limits: caduceus::config::ExpertLimits::default(),
        usd_ceiling_micro: None,
        usd_pricing_lookup: false,
        usd_rates: Default::default(),
        usd_rate_sources: Default::default(),
    }
}

fn discovery_config(root: &Path, api_base: &str) -> Config {
    let mut cfg = Config::test_defaults(root);
    cfg.api_base = api_base.to_string();
    cfg.watched_repos = vec!["owner/r".to_string()];
    cfg.review = Some(ar_config());
    cfg
}

fn circuit_mutex(config: CircuitConfig) -> Mutex<CircuitStore> {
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
    Mutex::new(CircuitStore::new(conn, config))
}

fn short_circuit_config() -> CircuitConfig {
    CircuitConfig {
        failure_threshold: 3,
        backoff_seconds: vec![30, 120, 600],
        open_interval_seconds: 100,
        max_degraded_seconds: 1000,
    }
}

struct Harness {
    cfg: Config,
    server: MockServer,
    store: ReviewStore,
    circuit: Mutex<CircuitStore>,
    clock: FakeClock,
}

impl Harness {
    async fn start(label: &str) -> Self {
        let root = tempdir(label);
        let server = MockServer::start().await;
        let mut cfg = discovery_config(&root, &server.uri());
        cfg.repo_storage_root = root.join("repos");
        let store = ReviewStore::open(&root.join("state")).expect("review store opens");
        Self {
            cfg,
            server,
            store,
            circuit: circuit_mutex(short_circuit_config()),
            clock: FakeClock::new(),
        }
    }

    fn client(&self) -> Client {
        let cache = HttpCache::open(&self.cfg.state_dir).expect("cache opens");
        Client::with_cache(&self.cfg, cache).expect("client builds")
    }

    async fn mount_pulls_404(&self) {
        Mock::given(method("GET"))
            .and(path("/repos/owner/r/pulls"))
            .respond_with(ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&self.server)
            .await;
    }

    async fn mount_pulls_500(&self) {
        Mock::given(method("GET"))
            .and(path("/repos/owner/r/pulls"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&self.server)
            .await;
    }

    async fn mount_pulls_empty(&self) {
        Mock::given(method("GET"))
            .and(path("/repos/owner/r/pulls"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&self.server)
            .await;
    }

    async fn mount_repo_200(&self) {
        Mock::given(method("GET"))
            .and(path("/repos/owner/r"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"full_name": "owner/r"})),
            )
            .mount(&self.server)
            .await;
    }

    async fn mount_repo_404(&self) {
        Mock::given(method("GET"))
            .and(path("/repos/owner/r"))
            .respond_with(ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&self.server)
            .await;
    }

    async fn mount_repo_500(&self) {
        Mock::given(method("GET"))
            .and(path("/repos/owner/r"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&self.server)
            .await;
    }

    async fn mount_repo_403(&self) {
        Mock::given(method("GET"))
            .and(path("/repos/owner/r"))
            .respond_with(ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&self.server)
            .await;
    }

    fn resolve_noop() -> impl Fn(&str, &str) -> Result<String, CaduceusError> + Send + Sync + 'static
    {
        |_owner: &str, _repo: &str| Ok("file:///tmp/unused.git".to_string())
    }

    fn fork_noop(
    ) -> impl Fn(&RepositoryId, &str) -> Pin<Box<dyn Future<Output = Option<String>> + Send + 'static>>
           + Send
           + Sync
           + 'static {
        |_repository: &RepositoryId, _head_repo: &str| {
            Box::pin(async { None })
                as Pin<Box<dyn Future<Output = Option<String>> + Send + 'static>>
        }
    }

    async fn run_discovery(
        &self,
        cache: &mut PrListCache,
    ) -> caduceus::daemon::tick::review_discovery::ReviewDiscoveryStats {
        poll_review_step_for_tests_with_surface(
            &["owner/r".to_string()],
            &self.client(),
            &self.cfg,
            &self.store,
            &GitRunner::new(&self.cfg),
            &Self::resolve_noop(),
            &Self::fork_noop(),
            Some(&self.circuit),
            &self.clock,
            cache,
        )
        .await
        .expect("discovery returns Ok")
    }

    async fn run_rerun(
        &self,
        cache: &mut PrListCache,
    ) -> caduceus::daemon::tick::review_rerun::ReviewRerunStats {
        poll_rerun_step_for_tests_with_surface(
            &["owner/r".to_string()],
            &self.client(),
            &self.cfg,
            &self.store,
            &GitRunner::new(&self.cfg),
            &Self::resolve_noop(),
            Some(&self.circuit),
            &self.clock,
            cache,
        )
        .await
        .expect("rerun returns Ok")
    }

    fn record(&self) -> Option<caduceus::scheduler::circuit::CircuitRecord> {
        let store = self.circuit.lock().expect("lock");
        store
            .get_record(PR_SURFACE_SCOPE, "owner/r")
            .expect("get_record")
    }

    async fn pulls_request_count(&self) -> usize {
        self.server
            .received_requests()
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|r| r.url.path() == "/repos/owner/r/pulls")
            .count()
    }

    async fn repo_request_count(&self) -> usize {
        self.server
            .received_requests()
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|r| r.url.path() == "/repos/owner/r")
            .count()
    }
}

#[tokio::test]
async fn classify_probe_reasons() {
    let h = Harness::start("probe-reasons").await;
    h.mount_repo_200().await;
    let client = h.client();
    match classify_probe(&client, "owner", "r").await {
        ProbeResult::Conclusive(UnavailableReason::PrSurfaceDisabled) => {}
        other => panic!("expected PrSurfaceDisabled, got {other:?}"),
    }

    let h2 = Harness::start("probe-404").await;
    h2.mount_repo_404().await;
    match classify_probe(&h2.client(), "owner", "r").await {
        ProbeResult::Conclusive(UnavailableReason::RepoUnreadable) => {}
        other => panic!("expected RepoUnreadable, got {other:?}"),
    }

    let h3 = Harness::start("probe-403").await;
    h3.mount_repo_403().await;
    match classify_probe(&h3.client(), "owner", "r").await {
        ProbeResult::Conclusive(UnavailableReason::RepoUnreadable) => {}
        other => panic!("expected RepoUnreadable from 403, got {other:?}"),
    }

    let h4 = Harness::start("probe-500").await;
    h4.mount_repo_500().await;
    match classify_probe(&h4.client(), "owner", "r").await {
        ProbeResult::Inconclusive => {}
        other => panic!("expected Inconclusive, got {other:?}"),
    }
}

#[tokio::test]
async fn prs_disabled_repo_trips_after_threshold_then_skips() {
    let h = Harness::start("trip-skip").await;
    h.mount_pulls_404().await;
    h.mount_repo_200().await;

    for i in 0..3 {
        let mut cache = PrListCache::new();
        let stats = h.run_discovery(&mut cache).await;
        if i < 2 {
            assert_eq!(stats.failed_repos, 1, "below threshold counts failed_repos");
            assert_eq!(stats.repos_circuit_open, 0);
            let record = h.record().expect("row exists");
            assert_eq!(record.state, CircuitState::Closed);
            assert_eq!(record.consecutive_failures, i + 1);
        } else {
            // Threshold trip: SkippedOpen this tick.
            assert_eq!(stats.repos_circuit_open, 1);
            assert_eq!(stats.failed_repos, 0);
            let record = h.record().expect("row exists");
            assert_eq!(record.state, CircuitState::Open);
            assert_eq!(record.consecutive_failures, 3);
        }
    }

    let pulls_before = h.pulls_request_count().await;
    let repos_before = h.repo_request_count().await;
    let mut cache = PrListCache::new();
    let stats = h.run_discovery(&mut cache).await;
    assert_eq!(stats.repos_circuit_open, 1);
    assert_eq!(stats.failed_repos, 0);
    assert_eq!(
        h.pulls_request_count().await,
        pulls_before,
        "no pulls HTTP while open"
    );
    assert_eq!(
        h.repo_request_count().await,
        repos_before,
        "no repo HTTP while open"
    );
}

#[tokio::test]
async fn repo_unreadable_is_distinct() {
    let h = Harness::start("unreadable").await;
    h.mount_pulls_404().await;
    h.mount_repo_404().await;

    let mut cache = PrListCache::new();
    let stats = h.run_discovery(&mut cache).await;
    assert_eq!(stats.failed_repos, 1);
    let record = h.record().expect("row exists after conclusive 404");
    assert_eq!(record.consecutive_failures, 1);
    assert_eq!(record.state, CircuitState::Closed);
}

#[tokio::test]
async fn inconclusive_probe_does_not_trip() {
    let h = Harness::start("inconclusive").await;
    h.mount_pulls_404().await;
    h.mount_repo_500().await;

    for _ in 0..5 {
        let mut cache = PrListCache::new();
        let stats = h.run_discovery(&mut cache).await;
        assert_eq!(stats.failed_repos, 1);
        assert_eq!(stats.repos_circuit_open, 0);
        assert!(
            h.record().is_none(),
            "inconclusive must not write circuit_state"
        );
    }
    assert!(h.pulls_request_count().await >= 5);
}

#[tokio::test]
async fn transient_500_never_trips_circuit() {
    let h = Harness::start("transient-500").await;
    h.mount_pulls_500().await;

    for _ in 0..5 {
        let mut cache = PrListCache::new();
        let stats = h.run_discovery(&mut cache).await;
        assert_eq!(stats.failed_repos, 1);
        assert!(h.record().is_none());
    }
    assert_eq!(
        h.repo_request_count().await,
        0,
        "no discriminator on non-404"
    );
}

#[tokio::test]
async fn success_clears_partial_streak() {
    let h = Harness::start("clear-streak").await;
    // Exactly two 404s, then the empty-200 mock takes over.
    Mock::given(method("GET"))
        .and(path("/repos/owner/r/pulls"))
        .respond_with(ResponseTemplate::new(404).set_body_string("Not Found"))
        .up_to_n_times(2)
        .mount(&h.server)
        .await;
    h.mount_repo_200().await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/r/pulls"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&h.server)
        .await;

    for _ in 0..2 {
        let mut cache = PrListCache::new();
        let _ = h.run_discovery(&mut cache).await;
    }
    let record = h.record().expect("partial streak");
    assert_eq!(record.consecutive_failures, 2);
    assert_eq!(record.state, CircuitState::Closed);

    let mut cache = PrListCache::new();
    let stats = h.run_discovery(&mut cache).await;
    assert_eq!(stats.repos_polled, 1);
    assert_eq!(stats.failed_repos, 0);
    let record = h.record().expect("row remains after clear");
    assert_eq!(record.state, CircuitState::Closed);
    assert_eq!(record.consecutive_failures, 0);
}

#[tokio::test]
async fn half_open_probe_recovers_when_feature_enabled() {
    let h = Harness::start("half-open-ok").await;
    // Three 404s to trip, then empty-200 for the half-open probe.
    Mock::given(method("GET"))
        .and(path("/repos/owner/r/pulls"))
        .respond_with(ResponseTemplate::new(404).set_body_string("Not Found"))
        .up_to_n_times(3)
        .mount(&h.server)
        .await;
    h.mount_repo_200().await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/r/pulls"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&h.server)
        .await;

    for _ in 0..3 {
        let mut cache = PrListCache::new();
        let _ = h.run_discovery(&mut cache).await;
    }
    assert_eq!(h.record().expect("open").state, CircuitState::Open);

    h.clock.advance(100); // open_interval

    let mut cache = PrListCache::new();
    let stats = h.run_discovery(&mut cache).await;
    assert_eq!(stats.repos_polled, 1);
    let record = h.record().expect("cleared");
    assert_eq!(record.state, CircuitState::Closed);
    assert_eq!(record.consecutive_failures, 0);
}

#[tokio::test]
async fn half_open_probe_failure_reopens() {
    let h = Harness::start("half-open-fail").await;
    h.mount_pulls_404().await;
    h.mount_repo_200().await;

    for _ in 0..3 {
        let mut cache = PrListCache::new();
        let _ = h.run_discovery(&mut cache).await;
    }
    h.clock.advance(100);

    let mut cache = PrListCache::new();
    let stats = h.run_discovery(&mut cache).await;
    // Failed re-probe: SkippedOpen for this tick's stats.
    assert_eq!(stats.repos_circuit_open, 1);
    let record = h.record().expect("reopened");
    assert_eq!(record.state, CircuitState::Open, "must not stay HalfOpen");

    let pulls_before = h.pulls_request_count().await;
    let mut cache = PrListCache::new();
    let stats = h.run_discovery(&mut cache).await;
    assert_eq!(stats.repos_circuit_open, 1);
    assert_eq!(h.pulls_request_count().await, pulls_before);
}

#[tokio::test]
async fn max_degraded_still_reprobes() {
    let h = Harness::start("max-degraded").await;
    h.mount_pulls_404().await;
    h.mount_repo_200().await;

    for _ in 0..3 {
        let mut cache = PrListCache::new();
        let _ = h.run_discovery(&mut cache).await;
    }
    let opened_at = h.record().expect("open").opened_at.expect("opened_at set");

    h.clock.advance(1000); // max_degraded_seconds
    let pulls_before = h.pulls_request_count().await;
    let mut cache = PrListCache::new();
    let stats = h.run_discovery(&mut cache).await;
    assert_eq!(stats.repos_circuit_open, 1);
    assert!(
        h.pulls_request_count().await > pulls_before,
        "max-degraded must force a probe"
    );
    let record = h.record().expect("still open");
    assert_eq!(record.state, CircuitState::Open);
    let new_opened = record.opened_at.expect("opened_at refreshed");
    assert!(new_opened > opened_at, "failed probe refreshes opened_at");

    let pulls_mid = h.pulls_request_count().await;
    let mut cache = PrListCache::new();
    let _ = h.run_discovery(&mut cache).await;
    assert_eq!(h.pulls_request_count().await, pulls_mid, "next tick skips");
}

#[tokio::test]
async fn rate_limit_still_step_level() {
    let h = Harness::start("rate-limit").await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/r/pulls"))
        .respond_with(
            ResponseTemplate::new(403)
                .insert_header("x-ratelimit-remaining", "0")
                .insert_header("x-ratelimit-reset", "9999999999")
                .set_body_json(serde_json::json!([])),
        )
        .mount(&h.server)
        .await;

    let mut cache = PrListCache::new();
    let err = poll_review_step_for_tests_with_surface(
        &["owner/r".to_string()],
        &h.client(),
        &h.cfg,
        &h.store,
        &GitRunner::new(&h.cfg),
        &Harness::resolve_noop(),
        &Harness::fork_noop(),
        Some(&h.circuit),
        &h.clock,
        &mut cache,
    )
    .await
    .expect_err("rate limit is step-level");
    assert!(matches!(err, CaduceusError::RateLimited { .. }));
    assert!(h.record().is_none());
}

#[tokio::test]
async fn pr_list_fetched_once_per_tick_across_both_steps() {
    let h = Harness::start("list-once-ok").await;
    h.mount_pulls_empty().await;

    let mut cache = PrListCache::new();
    let d = h.run_discovery(&mut cache).await;
    let r = h.run_rerun(&mut cache).await;
    assert_eq!(d.repos_polled, 1);
    assert_eq!(r.repos_scanned, 1);
    assert_eq!(
        h.pulls_request_count().await,
        1,
        "one pulls GET for both steps"
    );
}

#[tokio::test]
async fn pr_list_404_counted_once_across_both_steps() {
    let h = Harness::start("list-once-404").await;
    h.mount_pulls_404().await;
    h.mount_repo_200().await;

    let mut cache = PrListCache::new();
    let d = h.run_discovery(&mut cache).await;
    let r = h.run_rerun(&mut cache).await;
    assert_eq!(d.failed_repos, 1);
    assert_eq!(r.failed_repos, 1);
    assert_eq!(h.pulls_request_count().await, 1);
    assert_eq!(h.repo_request_count().await, 1);
    let record = h.record().expect("one failure recorded");
    assert_eq!(
        record.consecutive_failures, 1,
        "second pass must not double-count"
    );
}

fn open_pr_surface(store: &CircuitStore, clock: &FakeClock) {
    for _ in 0..3 {
        store
            .record_failure(PR_SURFACE_SCOPE, "owner/r", clock)
            .expect("record_failure");
    }
    assert_eq!(
        store
            .get_record(PR_SURFACE_SCOPE, "owner/r")
            .expect("get")
            .expect("row")
            .state,
        CircuitState::Open
    );
}

#[test]
fn forced_probe_is_single_flight() {
    let circuit = circuit_mutex(short_circuit_config());
    let clock = FakeClock::new();
    {
        let store = circuit.lock().expect("lock");
        open_pr_surface(&store, &clock);
    }
    clock.advance(1000);
    let store = circuit.lock().expect("lock");
    match admit(&store, &clock, "owner/r").expect("first admit") {
        Admission::Go {
            probing: true,
            probe_at: Some(_),
        } => {}
        other => panic!("first forced probe admits, got {other:?}"),
    }
    match admit(&store, &clock, "owner/r").expect("second admit") {
        Admission::Skip => {}
        other => panic!("second forced probe must skip, got {other:?}"),
    }
}

#[test]
fn failed_forced_probe_readmits_after_max_degraded() {
    let circuit = circuit_mutex(short_circuit_config());
    let clock = FakeClock::new();
    {
        let store = circuit.lock().expect("lock");
        open_pr_surface(&store, &clock);
    }
    clock.advance(1000);
    {
        let store = circuit.lock().expect("lock");
        match admit(&store, &clock, "owner/r").expect("forced admit") {
            Admission::Go { probing: true, .. } => {}
            other => panic!("forced probe admits, got {other:?}"),
        }
        store
            .record_probe_result(PR_SURFACE_SCOPE, "owner/r", false, &clock)
            .expect("failed probe");
        let record = store
            .get_record(PR_SURFACE_SCOPE, "owner/r")
            .expect("get")
            .expect("row");
        assert_eq!(record.state, CircuitState::Open);
        match admit(&store, &clock, "owner/r").expect("immediate re-admit") {
            Admission::Skip => {}
            other => panic!("open interval still blocks, got {other:?}"),
        }
    }
    clock.advance(1000);
    let store = circuit.lock().expect("lock");
    match admit(&store, &clock, "owner/r").expect("later admit") {
        Admission::Go {
            probing: true,
            probe_at: Some(_),
        } => {}
        other => panic!("forced probe re-admits after max_degraded, got {other:?}"),
    }
}

#[test]
fn failed_half_open_probe_readmits_after_max_degraded() {
    let circuit = circuit_mutex(short_circuit_config());
    let clock = FakeClock::new();
    {
        let store = circuit.lock().expect("lock");
        open_pr_surface(&store, &clock);
    }
    clock.advance(100);
    {
        let store = circuit.lock().expect("lock");
        match admit(&store, &clock, "owner/r").expect("half-open admit") {
            Admission::Go { probing: true, .. } => {}
            other => panic!("half-open probe admits, got {other:?}"),
        }
        store
            .record_probe_result(PR_SURFACE_SCOPE, "owner/r", false, &clock)
            .expect("failed probe");
    }
    clock.advance(1000);
    let store = circuit.lock().expect("lock");
    match admit(&store, &clock, "owner/r").expect("later admit") {
        Admission::Go {
            probing: true,
            probe_at: Some(_),
        } => {}
        other => panic!("forced probe admits after failed half-open, got {other:?}"),
    }
}

#[test]
fn half_open_admit_returns_claim_timestamp() {
    let circuit = circuit_mutex(short_circuit_config());
    let clock = FakeClock::new();
    {
        let store = circuit.lock().expect("lock");
        open_pr_surface(&store, &clock);
    }
    clock.advance(100);
    let store = circuit.lock().expect("lock");
    let claimed = match admit(&store, &clock, "owner/r").expect("half-open admit") {
        Admission::Go {
            probing: true,
            probe_at: Some(stamp),
        } => stamp,
        other => panic!("half-open admit must return the claim stamp, got {other:?}"),
    };
    assert_eq!(claimed, clock.now_unix());
    assert_eq!(
        store
            .get_record(PR_SURFACE_SCOPE, "owner/r")
            .expect("get")
            .expect("row")
            .last_probe_at,
        Some(claimed)
    );

    let newer = claimed + 50;
    store
        .conn()
        .execute(
            "UPDATE circuit_state SET last_probe_at = ?1
             WHERE scope = ?2 AND scope_id = ?3",
            rusqlite::params![newer, PR_SURFACE_SCOPE, "owner/r"],
        )
        .expect("plant newer mark");
    store
        .release_probe(PR_SURFACE_SCOPE, "owner/r", claimed)
        .expect("release claimed stamp");
    assert_eq!(
        store
            .get_record(PR_SURFACE_SCOPE, "owner/r")
            .expect("get")
            .expect("row")
            .last_probe_at,
        Some(newer),
        "release must CAS against the admit claim stamp, not a later re-read"
    );
}
