//! These tests exercise the [`caduceus::tick`] module through
//! deterministic local fixtures. They cover the orchestrator's
//! observable outcomes: concurrent lock skip, cadence skip,
//! empty/304 distinction, code happy path, investigation
//! path, label removed before/after worker, retry budget,
//! missing / malformed worker result, finalize-validation
//! vs transport classification, teardown failure, rate
//! limit at fetch / finalize, and metadata finish on all
//! paths.
//!
//! The full-system scenarios (live wiremock, full
//! supervisor) are exercised by Task 7.5's integration
//! suite; this file pins the per-tick controller's
//! decision logic against deterministic local fixtures.

use caduceus::config::{Config, LoadContext, RawConfig, RawSandboxConfig};
use caduceus::error::CaduceusError;
use caduceus::meta::TickOutcome;
use caduceus::orchestration::FailureClass;

#[path = "../fixtures/review_support.rs"]
pub mod review_support;

#[test]
fn exit_code_mapping_table_is_canonical() {
    use caduceus::tick::exit_code_for_tests;
    assert_eq!(exit_code_for_tests(&TickOutcome::Processed), 0);
    assert_eq!(exit_code_for_tests(&TickOutcome::IdleEmpty), 0);
    assert_eq!(exit_code_for_tests(&TickOutcome::SkippedConcurrent), 0);
    assert_eq!(exit_code_for_tests(&TickOutcome::SkippedCadence), 0);
    assert_eq!(exit_code_for_tests(&TickOutcome::RateLimited), 0);
    assert_eq!(exit_code_for_tests(&TickOutcome::Cancelled), 0);
    assert_eq!(exit_code_for_tests(&TickOutcome::Failed), 1);
}

#[test]
fn outcome_for_class_covers_every_failure_class() {
    use caduceus::orchestration::outcome_for_class_for_tests;
    assert!(matches!(
        outcome_for_class_for_tests(FailureClass::RateLimit { reset_at: 0 }),
        TickOutcome::RateLimited
    ));
    assert!(matches!(
        outcome_for_class_for_tests(FailureClass::Cancellation),
        TickOutcome::Cancelled
    ));
    assert!(matches!(
        outcome_for_class_for_tests(FailureClass::Worker),
        TickOutcome::Failed
    ));
    assert!(matches!(
        outcome_for_class_for_tests(FailureClass::Infrastructure),
        TickOutcome::Failed
    ));
}

#[test]
fn classify_error_assigns_cancellation() {
    let err = CaduceusError::Cancelled;
    assert_eq!(
        caduceus::orchestration::classify_error(&err),
        FailureClass::Cancellation
    );
}

#[test]
fn classify_error_assigns_rate_limit() {
    let err = CaduceusError::RateLimited {
        reset_at: 12345,
        remaining: 0,
        limit: Some(5000),
    };
    assert_eq!(
        caduceus::orchestration::classify_error(&err),
        FailureClass::RateLimit { reset_at: 12345 }
    );
}

#[test]
fn classify_error_assigns_worker_for_voice_rejection() {
    // Voice rejections are worker-attributable: the operator
    // is expected to update the allowlist; the worker
    // attempt was made.
    let err = CaduceusError::Other("public-voice: forbidden term matched: \"secret\"".to_string());
    assert_eq!(
        caduceus::orchestration::classify_error(&err),
        FailureClass::Worker
    );
}

#[test]
fn classify_error_assigns_infrastructure_for_http_transport() {
    let io_err = std::io::Error::other("connection reset");
    let err: CaduceusError = io_err.into();
    assert_eq!(
        caduceus::orchestration::classify_error(&err),
        FailureClass::Infrastructure
    );
}

#[test]
fn classify_error_assigns_infrastructure_for_git_transport() {
    let err = CaduceusError::Git {
        operation: "push",
        stderr: "fatal: unable to access".to_string(),
    };
    assert_eq!(
        caduceus::orchestration::classify_error(&err),
        FailureClass::Infrastructure
    );
}

#[test]
fn classify_error_assigns_infrastructure_for_state_corrupt() {
    let err = CaduceusError::StateCorrupt {
        path: std::path::PathBuf::from("/tmp/x"),
        message: "parse: expected `{`".to_string(),
    };
    assert_eq!(
        caduceus::orchestration::classify_error(&err),
        FailureClass::Infrastructure
    );
}

#[test]
fn classify_error_assigns_infrastructure_for_token_resolution() {
    let err = CaduceusError::TokenResolution("gh not found".to_string());
    assert_eq!(
        caduceus::orchestration::classify_error(&err),
        FailureClass::Infrastructure
    );
}

#[test]
fn classify_error_assigns_infrastructure_for_github_api() {
    let err = CaduceusError::GitHubApi {
        status: 500,
        message: "server error".to_string(),
    };
    assert_eq!(
        caduceus::orchestration::classify_error(&err),
        FailureClass::Infrastructure
    );
}

#[test]
fn classify_error_assigns_infrastructure_for_io_and_yaml() {
    let io_err = std::io::Error::other("io");
    let err: CaduceusError = io_err.into();
    assert_eq!(
        caduceus::orchestration::classify_error(&err),
        FailureClass::Infrastructure
    );
    let yaml_err: CaduceusError = serde_yaml::from_str::<u8>(": x").unwrap_err().into();
    assert_eq!(
        caduceus::orchestration::classify_error(&yaml_err),
        FailureClass::Infrastructure
    );
}

#[test]
fn classify_error_assigns_worker_for_worker_variant() {
    let err = CaduceusError::Worker {
        context: "result",
        stderr: "schema mismatch".to_string(),
    };
    assert_eq!(
        caduceus::orchestration::classify_error(&err),
        FailureClass::Worker
    );
}

#[test]
fn failure_class_predicates_agree_with_variant() {
    use caduceus::orchestration::failure_class_predicates_for_tests;
    let worker = FailureClass::Worker;
    let (a, b, c) = failure_class_predicates_for_tests(worker);
    assert!(a);
    assert!(!b);
    assert!(!c);
    let infra = FailureClass::Infrastructure;
    let (a, _, _) = failure_class_predicates_for_tests(infra);
    assert!(!a);
    let rate = FailureClass::RateLimit { reset_at: 1 };
    let (_, b, _) = failure_class_predicates_for_tests(rate);
    assert!(b);
    let cancel = FailureClass::Cancellation;
    let (_, _, c) = failure_class_predicates_for_tests(cancel);
    assert!(c);
}

#[test]
fn run_blocking_reports_failure_for_missing_state_dir() {
    let root = tempfile::tempdir().unwrap();
    let parent = root.path().join("blocked");
    let mut cfg = tick_config(&parent, Vec::new(), None, None);
    cfg.api_base = "http://127.0.0.1:0".into();
    // A file in the validated path blocks recursive cache creation even for root.
    std::fs::write(parent, b"").unwrap();
    let err = caduceus::tick::run_blocking(cfg, false).expect_err("state path is blocked");
    assert!(
        matches!(&err, CaduceusError::Io(e) if e.kind() == std::io::ErrorKind::NotADirectory),
        "{err:?}"
    );
}

#[test]
fn tick_outcome_variants_serialise_snake_case() {
    // The contractually-documented variant names. Each
    // variant serialises to its snake_case JSON form.
    assert_eq!(
        serde_json::to_string(&TickOutcome::Processed).unwrap(),
        "\"processed\""
    );
    assert_eq!(
        serde_json::to_string(&TickOutcome::IdleEmpty).unwrap(),
        "\"idle_empty\""
    );
    assert_eq!(
        serde_json::to_string(&TickOutcome::SkippedConcurrent).unwrap(),
        "\"skipped_concurrent\""
    );
    assert_eq!(
        serde_json::to_string(&TickOutcome::SkippedCadence).unwrap(),
        "\"skipped_cadence\""
    );
    assert_eq!(
        serde_json::to_string(&TickOutcome::RateLimited).unwrap(),
        "\"rate_limited\""
    );
    assert_eq!(
        serde_json::to_string(&TickOutcome::Cancelled).unwrap(),
        "\"cancelled\""
    );
    assert_eq!(
        serde_json::to_string(&TickOutcome::Failed).unwrap(),
        "\"failed\""
    );
}

// ---------------------------------------------------------------------------
// Auto worktree GC integration tests
// ---------------------------------------------------------------------------

use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use caduceus::github::{Client, HttpCache};
use caduceus::issue::IssueKey;
use caduceus::orchestration::SystemClock;
use caduceus::scheduler::{DrainConfig, Pool};
use caduceus::worktree::{create as create_worktree, GitRunner, RepositoryInfo, Worktree};
use caduceus::DaemonLock;
use chrono::Utc;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn tick_config(
    base: &Path,
    watched: Vec<String>,
    gc_disabled: Option<bool>,
    gc_days: Option<u64>,
) -> Config {
    let state_dir = base.join("state");
    let raw = RawConfig {
        state_dir: Some(state_dir),
        watched_repos: Some(watched),
        worktree_gc_disabled: gc_disabled,
        worktree_gc_older_than_days: gc_days,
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
    cfg
}

fn info_for(path: &Path) -> RepositoryInfo {
    RepositoryInfo {
        path: path.to_path_buf(),
        base_branch: "main".to_string(),
        remote_url: "file://localhost/tmp".to_string(),
    }
}

fn init_bare(dir: &Path) {
    std::fs::create_dir_all(dir).expect("mkdir");
    let _ = Command::new("git")
        .args(["init", "--bare", "--initial-branch=main"])
        .arg(dir)
        .output()
        .expect("git init");
}

fn init_clone(bare: &Path, clone: &Path) {
    std::fs::create_dir_all(clone).expect("mkdir");
    let out = Command::new("git")
        .args(["clone", "--quiet"])
        .arg(bare)
        .arg(clone)
        .output()
        .expect("git clone");
    assert!(out.status.success(), "clone failed");
    let _ = Command::new("git")
        .args(["config", "user.email", "test@example.com"])
        .current_dir(clone)
        .output();
    let _ = Command::new("git")
        .args(["config", "user.name", "Tester"])
        .current_dir(clone)
        .output();
    let _ = Command::new("git")
        .args(["config", "commit.gpgsign", "false"])
        .current_dir(clone)
        .output();
    let _ = Command::new("git")
        .args(["checkout", "-q", "-b", "main"])
        .current_dir(clone)
        .output();
    std::fs::write(clone.join("README.md"), "base\n").expect("write");
    let _ = Command::new("git")
        .args(["add", "."])
        .current_dir(clone)
        .output();
    let _ = Command::new("git")
        .args(["-c", "commit.gpgsign=false", "commit", "-m", "init"])
        .current_dir(clone)
        .output();
    let _ = Command::new("git")
        .args(["push", "-u", "origin", "main"])
        .current_dir(clone)
        .output();
}

async fn make_worktree(cfg: &Config, key: IssueKey, run_id: &str) -> Worktree {
    let info = info_for(&cfg.workdir_base.join(&key.owner).join(&key.repo));
    let runner = Arc::new(GitRunner::new(cfg));
    create_worktree(cfg, &runner, &info, &key, run_id)
        .await
        .expect("create worktree")
}

fn seed_stale_review_orphan(cfg: &Config, run_id: &str) -> std::path::PathBuf {
    let dir = cfg
        .repo_storage_root
        .join("worktrees")
        .join("review")
        .join("owner")
        .join("r")
        .join(run_id);
    std::fs::create_dir_all(&dir).expect("review orphan dir");
    backdate_to_older_than(&dir, 2);
    dir
}

fn backdate_to_older_than(path: &Path, days: i64) {
    let past = Utc::now() - chrono::Duration::days(days);
    let stamp = past.format("%Y%m%d%H%M.%S").to_string();
    let out = Command::new("touch")
        .args(["-t", &stamp])
        .arg(path)
        .output()
        .expect("touch");
    assert!(
        out.status.success(),
        "touch -t failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
}

async fn mount_empty_issue_list(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/repos/owner/r/issues"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(server)
        .await;
}

async fn run_tick(
    cfg: Config,
    server: &MockServer,
) -> caduceus::error::CaduceusResult<TickOutcome> {
    mount_empty_issue_list(server).await;
    let mut cfg = cfg;
    cfg.api_base = server.uri();
    let cache = HttpCache::open(&cfg.state_dir).expect("cache opens");
    let client = Client::with_cache(&cfg, cache).expect("client builds");
    let clock: Arc<dyn caduceus::orchestration::Clock> = Arc::new(SystemClock);
    let git = GitRunner::new(&cfg);
    let pool = Arc::new(
        Pool::new(
            cfg.worker_parallelism,
            DrainConfig::from_seconds_and_ms(cfg.drain_timeout_seconds, cfg.backpressure_budget_ms),
        )
        .with_lease_store_dir(
            cfg.state_dir.clone(),
            Duration::from_secs(cfg.worker_lease_ttl_seconds),
        ),
    );
    let services = caduceus::orchestration::Services::production(
        &cfg,
        clock,
        Arc::new(client),
        git,
        Arc::clone(&pool),
        // Disabled watchdog: tick tests must not depend on host disk
        // state. The tick only samples when the guard is enabled.
        std::sync::Arc::new(caduceus::infra::disk::DiskPressureGuard::disabled()),
    );
    caduceus::tick::tick(cfg, services, pool, CancellationToken::new()).await
}

#[tokio::test]
async fn auto_gc_removes_stale_worktree_on_tick() {
    let base = tempfile::Builder::new()
        .prefix("caduceus-tick-test-")
        .tempdir()
        .expect("base");
    let bare = base.path().join("owner.git");
    let clone = base.path().join("owner").join("r");
    init_bare(&bare);
    init_clone(&bare, &clone);

    let cfg = tick_config(base.path(), vec!["owner/r".to_string()], None, None);
    let server = MockServer::start().await;

    let wt = seed_stale_review_orphan(&cfg, "run-stale");
    assert!(wt.exists(), "stale worktree should exist before tick");

    let outcome = run_tick(cfg.clone(), &server).await.expect("tick");
    assert_eq!(outcome, TickOutcome::IdleEmpty);
    assert!(!wt.exists(), "stale worktree should be removed");
    assert!(
        DaemonLock::try_acquire(&cfg.state_dir).unwrap().is_some(),
        "daemon lock must be released after GC"
    );
}

#[tokio::test]
async fn retention_prunes_old_backups_on_tick() {
    let base = tempfile::Builder::new()
        .prefix("caduceus-tick-retention-")
        .tempdir()
        .expect("base");
    let state_dir = base.path().join("state");

    let cfg = tick_config(base.path(), vec!["owner/r".to_string()], None, None);
    // Default run_retention_days is 30; backdate past it.
    let old_bak = state_dir.join(format!("state.json.bak-{}", 1000000));
    std::fs::create_dir_all(&state_dir).expect("mkdir state");
    std::fs::write(&old_bak, b"old").expect("write old bak");
    backdate_to_older_than(&old_bak, 31);

    let fresh_bak = state_dir.join(format!("state.json.bak-{}", 9999999999u64));
    std::fs::write(&fresh_bak, b"fresh").expect("write fresh bak");

    let server = MockServer::start().await;
    let outcome = run_tick(cfg, &server).await.expect("tick");

    assert_eq!(outcome, TickOutcome::IdleEmpty);
    assert!(
        !old_bak.exists(),
        "backdated state.json.bak- must be pruned by the tick"
    );
    assert!(fresh_bak.exists(), "fresh backup must survive the sweep");
}

#[tokio::test]
async fn orphan_temp_artifacts_recovered_on_tick() {
    let base = tempfile::Builder::new()
        .prefix("caduceus-tick-tmp-recovery-")
        .tempdir()
        .expect("base");
    let state_dir = base.path().join("state");
    std::fs::create_dir_all(&state_dir).expect("mkdir state");

    // Orphan from an interrupted atomic write: `<target>.tmp.<16hex>`.
    let orphan = state_dir.join("state.json.tmp.a1b2c3d4e5f6a7b8");
    std::fs::write(&orphan, b"orphan").expect("write orphan");
    // A non-matching `.tmp.` name (suffix is not 16 hex chars) and an
    // operator sentinel must both survive the recovery sweep.
    let non_matching = state_dir.join("state.json.tmp.short");
    std::fs::write(&non_matching, b"keep").expect("write non-matching");
    let sentinel = state_dir.join("operator-note.txt");
    std::fs::write(&sentinel, b"operator data").expect("write sentinel");

    let cfg = tick_config(base.path(), vec!["owner/r".to_string()], None, None);
    let server = MockServer::start().await;
    let outcome = run_tick(cfg, &server).await.expect("tick");

    assert_eq!(outcome, TickOutcome::IdleEmpty);
    assert!(
        !orphan.exists(),
        "orphaned temp must be recovered by the tick"
    );
    assert!(
        non_matching.exists(),
        "non-matching .tmp. name must survive recovery"
    );
    assert_eq!(
        std::fs::read(&sentinel).expect("read sentinel"),
        b"operator data",
        "operator file must be untouched"
    );
}

#[tokio::test]
async fn quarantine_marker_retention_sweep_on_tick() {
    let base = tempfile::Builder::new()
        .prefix("caduceus-tick-quarantine-retention-")
        .tempdir()
        .expect("base");
    let state_dir = base.path().join("state");
    let removed_dir = state_dir.join("fork-quarantine").join(".removed");
    std::fs::create_dir_all(&removed_dir).expect("mkdir marker dir");

    // Default run_retention_days is 30; backdate past it.
    let old_marker = removed_dir.join("1750000000-42@abc123.removed");
    std::fs::write(&old_marker, b"marker").expect("write old marker");
    backdate_to_older_than(&old_marker, 31);

    let fresh_marker = removed_dir.join("1750000100-42@def456.removed");
    std::fs::write(&fresh_marker, b"marker").expect("write fresh marker");

    let operator_file = removed_dir.join("notes.txt");
    std::fs::write(&operator_file, b"keep").expect("write operator file");
    backdate_to_older_than(&operator_file, 31);

    let cfg = tick_config(base.path(), vec!["owner/r".to_string()], None, None);
    let server = MockServer::start().await;
    let outcome = run_tick(cfg, &server).await.expect("tick");

    assert_eq!(outcome, TickOutcome::IdleEmpty);
    assert!(
        !old_marker.exists(),
        "aged quarantine marker must be pruned by the tick"
    );
    assert!(fresh_marker.exists(), "fresh marker must survive the sweep");
    assert!(
        operator_file.exists(),
        "non-marker file must survive the sweep"
    );
}

#[tokio::test]
async fn review_history_retention_sweep_on_tick() {
    use rusqlite::params;

    let base = tempfile::Builder::new()
        .prefix("caduceus-tick-history-retention-")
        .tempdir()
        .expect("base");
    let mut cfg = tick_config(base.path(), vec!["owner/r".to_string()], None, None);
    cfg.state_backend = "sqlite".to_string();
    std::fs::create_dir_all(&cfg.state_dir).expect("mkdir state");

    // Seed history rows directly in SQLite (the tick retention leg
    // is SQL-only and never opens the ReviewStore). Two expired
    // rows share SHA_A with a fresh third row, so both expired
    // rows are prunable; the lone SHA_B row is the newest for its
    // head and must survive despite its age.
    let old = (chrono::Utc::now() - chrono::Duration::days(200)).to_rfc3339();
    let fresh = chrono::Utc::now().to_rfc3339();
    let sha_a = "a".repeat(40);
    let sha_b = "b".repeat(40);
    {
        let conn = caduceus::state::store::open_in(&cfg.state_dir).expect("open store");
        for (run_id, sha, completed_at) in [
            ("hist-old-1", sha_a.as_str(), old.as_str()),
            ("hist-old-2", sha_a.as_str(), old.as_str()),
            ("hist-fresh", sha_a.as_str(), fresh.as_str()),
            ("hist-other-old", sha_b.as_str(), old.as_str()),
        ] {
            conn.execute(
                "INSERT INTO review_history
                 (review_run_id, owner, repo, pull_request, head_sha,
                  review_generation, completed_at, result_json)
                 VALUES (?1, 'owner', 'r', 42, ?2, 1, ?3, '{}')",
                params![run_id, sha, completed_at],
            )
            .expect("seed history row");
        }
    }

    let server = MockServer::start().await;
    let outcome = run_tick(cfg.clone(), &server).await.expect("tick");
    assert_eq!(outcome, TickOutcome::IdleEmpty);

    let conn = caduceus::state::store::open_in(&cfg.state_dir).expect("reopen store");
    let count_for = |run_id: &str| -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM review_history WHERE review_run_id = ?1",
            params![run_id],
            |row| row.get(0),
        )
        .expect("count run rows")
    };
    assert_eq!(count_for("hist-old-1"), 0, "expired superseded row pruned");
    assert_eq!(count_for("hist-old-2"), 0, "expired superseded row pruned");
    assert_eq!(count_for("hist-fresh"), 1, "fresh row retained");
    assert_eq!(
        count_for("hist-other-old"),
        1,
        "newest row per head retained regardless of age"
    );
}

#[tokio::test]
async fn incremental_vacuum_sweep_on_tick() {
    use rusqlite::params;

    let base = tempfile::Builder::new()
        .prefix("caduceus-tick-incremental-vacuum-")
        .tempdir()
        .expect("base");
    let mut cfg = tick_config(base.path(), vec!["owner/r".to_string()], None, None);
    cfg.state_backend = "sqlite".to_string();
    std::fs::create_dir_all(&cfg.state_dir).expect("mkdir state");

    // Seed an INCREMENTAL store whose tail pages are on the
    // freelist (insert bulk, delete the tail, checkpoint), the
    // shape retention deletions leave behind. auto_vacuum is a
    // file-format pragma set before schema creation, so the raw
    // connection sets it on the empty file first.
    let db_path = cfg.state_dir.join(caduceus::store::DB_FILENAME);
    {
        let raw = rusqlite::Connection::open(&db_path).expect("open raw db");
        raw.execute_batch("PRAGMA auto_vacuum=INCREMENTAL; PRAGMA journal_mode=WAL;")
            .expect("set pragmas on empty file");
    }
    {
        let conn = caduceus::state::store::open_in(&cfg.state_dir).expect("open store");
        conn.execute_batch("CREATE TABLE vacuum_probe (data TEXT NOT NULL);")
            .expect("create probe table");
        let payload = "x".repeat(8192);
        for _ in 0..300 {
            conn.execute(
                "INSERT INTO vacuum_probe (data) VALUES (?1)",
                params![payload],
            )
            .expect("seed probe row");
        }
    }
    caduceus::state::store::checkpoint_wal(&cfg.state_dir).expect("checkpoint inserts");
    caduceus::state::store::open_in(&cfg.state_dir)
        .expect("reopen store")
        .execute_batch("DELETE FROM vacuum_probe WHERE rowid > 10;")
        .expect("delete tail probe rows");
    caduceus::state::store::checkpoint_wal(&cfg.state_dir).expect("checkpoint deletes");

    let before = caduceus::state::store::store_report(&cfg.state_dir).expect("report before");
    assert_eq!(before.auto_vacuum_mode, "incremental");
    assert!(
        before.freelist_pages > 0,
        "fixture must start with freelist pages, got {}",
        before.freelist_pages
    );
    let size_before = std::fs::metadata(&db_path).expect("db metadata").len();

    let server = MockServer::start().await;
    let outcome = run_tick(cfg.clone(), &server).await.expect("tick");
    assert_eq!(outcome, TickOutcome::IdleEmpty);

    let after = caduceus::state::store::store_report(&cfg.state_dir).expect("report after");
    let size_after = std::fs::metadata(&db_path).expect("db metadata").len();
    assert!(
        after.freelist_pages < before.freelist_pages,
        "tick vacuum must shrink the freelist: {} -> {}",
        before.freelist_pages,
        after.freelist_pages
    );
    assert!(
        size_after < size_before,
        "tick vacuum must shrink state.db: {size_before} -> {size_after}"
    );
}

#[tokio::test]
async fn run_artifact_retention_sweep_on_tick() {
    let base = tempfile::Builder::new()
        .prefix("caduceus-tick-runs-retention-")
        .tempdir()
        .expect("base");
    let state_dir = base.path().join("state");
    let runs_dir = state_dir.join("runs");

    let cfg = tick_config(base.path(), vec!["owner/r".to_string()], None, None);
    // Default run_retention_days is 30; backdate past it.
    std::fs::create_dir_all(&runs_dir).expect("mkdir runs");
    let old_log = runs_dir.join("old-run.log");
    std::fs::write(&old_log, b"old transcript").expect("write old log");
    let old_result = runs_dir.join("old-run.result.json");
    std::fs::write(&old_result, b"{}").expect("write old result");
    backdate_to_older_than(&old_log, 31);
    backdate_to_older_than(&old_result, 31);

    let fresh_log = runs_dir.join("fresh-run.log");
    std::fs::write(&fresh_log, b"fresh transcript").expect("write fresh log");
    let fresh_result = runs_dir.join("fresh-run.result.json");
    std::fs::write(&fresh_result, b"{}").expect("write fresh result");

    let server = MockServer::start().await;
    let outcome = run_tick(cfg, &server).await.expect("tick");

    assert_eq!(outcome, TickOutcome::IdleEmpty);
    assert!(
        !old_log.exists(),
        "old transcript must be pruned by the tick"
    );
    assert!(
        !old_result.exists(),
        "old result must be pruned by the tick"
    );
    assert!(
        fresh_log.exists(),
        "fresh transcript must survive the sweep"
    );
    assert!(fresh_result.exists(), "fresh result must survive the sweep");
}

#[tokio::test]
async fn oci_run_dir_retention_sweep_on_tick() {
    let base = tempfile::Builder::new()
        .prefix("caduceus-tick-oci-runs-retention-")
        .tempdir()
        .expect("base");
    let state_dir = base.path().join("state");
    let oci_runs = state_dir.join("oci-runs");

    let cfg = tick_config(base.path(), vec!["owner/r".to_string()], None, None);
    // Default run_retention_days is 30; backdate past it.
    let old_dir = oci_runs.join("old-run");
    std::fs::create_dir_all(old_dir.join("output")).expect("mkdir old run");
    let old_log = old_dir.join("engine.log");
    std::fs::write(&old_log, b"old engine log").expect("write old engine.log");
    backdate_to_older_than(&old_log, 31);
    backdate_to_older_than(&old_dir.join("output"), 31);
    backdate_to_older_than(&old_dir, 31);

    let fresh_dir = oci_runs.join("fresh-run");
    std::fs::create_dir_all(fresh_dir.join("output")).expect("mkdir fresh run");
    std::fs::write(fresh_dir.join("engine.log"), b"fresh engine log")
        .expect("write fresh engine.log");

    let server = MockServer::start().await;
    let outcome = run_tick(cfg, &server).await.expect("tick");

    assert_eq!(outcome, TickOutcome::IdleEmpty);
    assert!(
        !old_dir.exists(),
        "old oci-runs dir must be pruned by the tick"
    );
    assert!(
        fresh_dir.exists(),
        "fresh oci-runs dir must survive the sweep"
    );
}

fn lease_row_exists(state_dir: &Path, key: &str) -> bool {
    let conn = caduceus::state::store::open_in(state_dir).expect("open store");
    conn.query_row(
        "SELECT 1 FROM leases WHERE issue_key = ?1",
        rusqlite::params![key],
        |row| row.get::<_, i64>(0),
    )
    .is_ok()
}

/// The tick lease sweep derives its grace as
/// `max(worker_lease_ttl_seconds, run_timeout_seconds)`
/// plus the supervisor-teardown allowance: a row past that
/// combined cutoff is swept; rows inside either component
/// survive. Pins the zombie-guard bound end-to-end (a
/// TTL-only grace would delete `tick-gc/max-grace`).
#[tokio::test]
async fn lease_retention_sweep_on_tick_uses_max_grace_plus_teardown() {
    let base = tempfile::Builder::new()
        .prefix("caduceus-tick-lease-gc-")
        .tempdir()
        .expect("base");
    let state_dir = base.path().join("state");

    let mut cfg = tick_config(base.path(), vec!["owner/r".to_string()], None, None);
    cfg.worker_lease_ttl_seconds = 600;
    cfg.run_timeout_seconds = 7200;
    // tick_config sets no sandbox section, so the tick applies
    // the default stop/kill bounds to the allowance.
    let allowance = i64::try_from(
        caduceus::config::DEFAULT_SANDBOX_STOP_TIMEOUT_SECONDS
            + 4 * caduceus::config::DEFAULT_SANDBOX_KILL_TIMEOUT_SECONDS
            + 60,
    )
    .expect("allowance fits i64");
    let now = Utc::now().timestamp();
    std::fs::create_dir_all(&state_dir).expect("mkdir state");
    {
        let conn = caduceus::state::store::open_in(&state_dir).expect("open store");
        for (key, expires_at, state) in [
            ("tick-gc/aged", now - 7200 - allowance - 100, "released"),
            ("tick-gc/allowance", now - 7200 - 5, "held"),
            ("tick-gc/max-grace", now - 4000, "released"),
            ("tick-gc/fresh", now + 600, "held"),
        ] {
            conn.execute(
                "INSERT INTO leases (issue_key, owner_id, fencing_token, expires_at, state)
                 VALUES (?1, 'daemon-test', 1, ?2, ?3)",
                rusqlite::params![key, expires_at, state],
            )
            .expect("seed lease row");
        }
    }

    let server = MockServer::start().await;
    let outcome = run_tick(cfg, &server).await.expect("tick");

    assert_eq!(outcome, TickOutcome::IdleEmpty);
    assert!(
        !lease_row_exists(&state_dir, "tick-gc/aged"),
        "row past max+allowance cutoff must be swept"
    );
    assert!(
        lease_row_exists(&state_dir, "tick-gc/allowance"),
        "row inside the teardown allowance must survive"
    );
    assert!(
        lease_row_exists(&state_dir, "tick-gc/max-grace"),
        "row inside the timeout grace must survive (max, not TTL alone)"
    );
    assert!(lease_row_exists(&state_dir, "tick-gc/fresh"));
}

/// A failing lease sweep (here: `leases` replaced by
/// a view so the DELETE errors) is swallowed — the tick
/// still completes normally.
#[tokio::test]
async fn lease_gc_failure_does_not_abort_tick() {
    let base = tempfile::Builder::new()
        .prefix("caduceus-tick-lease-gc-fail-")
        .tempdir()
        .expect("base");
    let state_dir = base.path().join("state");

    let cfg = tick_config(base.path(), vec!["owner/r".to_string()], None, None);
    std::fs::create_dir_all(&state_dir).expect("mkdir state");
    {
        let conn = caduceus::state::store::open_in(&state_dir).expect("open store");
        conn.execute("DROP TABLE leases", [])
            .expect("drop leases table");
        conn.execute("CREATE VIEW leases AS SELECT 1 AS issue_key", [])
            .expect("view replaces leases");
    }

    let server = MockServer::start().await;
    let outcome = run_tick(cfg, &server).await.expect("tick");
    assert_eq!(
        outcome,
        TickOutcome::IdleEmpty,
        "tick completes despite the broken lease sweep"
    );
}

#[tokio::test]
async fn auto_gc_disabled_leaves_stale_worktree_intact() {
    let base = tempfile::Builder::new()
        .prefix("caduceus-tick-test-")
        .tempdir()
        .expect("base");
    let bare = base.path().join("owner.git");
    let clone = base.path().join("owner").join("r");
    init_bare(&bare);
    init_clone(&bare, &clone);

    let cfg = tick_config(base.path(), vec!["owner/r".to_string()], Some(true), None);
    let server = MockServer::start().await;

    let wt = seed_stale_review_orphan(&cfg, "run-disabled");

    let outcome = run_tick(cfg, &server).await.expect("tick");
    assert_eq!(outcome, TickOutcome::IdleEmpty);
    assert!(wt.exists(), "disabled GC must not remove worktree");
}

#[tokio::test]
async fn auto_gc_skips_when_daemon_lock_is_contended() {
    let base = tempfile::Builder::new()
        .prefix("caduceus-tick-test-")
        .tempdir()
        .expect("base");
    let bare = base.path().join("owner.git");
    let clone = base.path().join("owner").join("r");
    init_bare(&bare);
    init_clone(&bare, &clone);

    let cfg = tick_config(base.path(), vec!["owner/r".to_string()], None, None);
    let server = MockServer::start().await;

    let wt = seed_stale_review_orphan(&cfg, "run-contended");

    let _lock = DaemonLock::try_acquire(&cfg.state_dir)
        .expect("try_acquire")
        .expect("lock is free");
    let outcome = run_tick(cfg.clone(), &server).await.expect("tick");
    assert_eq!(outcome, TickOutcome::IdleEmpty);
    assert!(wt.exists(), "contended lock must skip GC");
}

#[tokio::test]
async fn auto_gc_does_not_run_on_cadence_skipped_tick() {
    let base = tempfile::Builder::new()
        .prefix("caduceus-tick-test-")
        .tempdir()
        .expect("base");
    let bare = base.path().join("owner.git");
    let clone = base.path().join("owner").join("r");
    init_bare(&bare);
    init_clone(&bare, &clone);

    let cfg = tick_config(base.path(), vec!["owner/r".to_string()], None, None);
    let server = MockServer::start().await;

    // First tick succeeds and records last_tick_finished.
    let outcome = run_tick(cfg.clone(), &server).await.expect("first tick");
    assert_eq!(outcome, TickOutcome::IdleEmpty);

    // Create a stale worktree between ticks.
    let wt = seed_stale_review_orphan(&cfg, "run-cadence");

    // Second tick should be skipped by the cadence gate before GC runs.
    let outcome = run_tick(cfg, &server).await.expect("second tick");
    assert_eq!(outcome, TickOutcome::SkippedCadence);
    assert!(wt.exists(), "cadence skip must leave worktree intact");
}

#[tokio::test]
async fn auto_gc_error_path_returns_normal_tick_outcome() {
    let base = tempfile::Builder::new()
        .prefix("caduceus-tick-test-")
        .tempdir()
        .expect("base");
    let bare = base.path().join("owner.git");
    let clone = base.path().join("owner").join("r");
    init_bare(&bare);
    init_clone(&bare, &clone);

    let cfg = tick_config(base.path(), vec!["owner/r".to_string()], None, None);
    let server = MockServer::start().await;

    let wt = seed_stale_review_orphan(&cfg, "run-error");

    // A bogus mirror directory makes the review GC's
    // `git worktree list` fail, forcing the error path.
    let bogus_mirror = cfg
        .repo_storage_root
        .join("mirrors")
        .join("owner")
        .join("r.git");
    std::fs::create_dir_all(&bogus_mirror).expect("bogus mirror dir");

    let outcome = run_tick(cfg, &server).await.expect("tick");
    assert_eq!(outcome, TickOutcome::IdleEmpty);
    assert!(wt.exists(), "GC error must not remove worktree");
}

#[tokio::test]
#[serial_test::serial]
async fn tick_ignores_foreign_worktrees_under_workdir_base_without_log_spam() {
    use caduceus::infra::logging::build_test_subscriber;

    let base = tempfile::Builder::new()
        .prefix("caduceus-tick-foreign-")
        .tempdir()
        .expect("base");
    let bare = base.path().join("owner.git");
    let clone = base.path().join("owner").join("r");
    init_bare(&bare);
    init_clone(&bare, &clone);

    let mut cfg = tick_config(base.path(), vec!["owner/r".to_string()], None, None);
    cfg.github_token = Some("ghp_tick_foreign_test_token".to_string());
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/r/pulls"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&server)
        .await;

    let foreign = base.path().join("foreign-wt");
    let add = Command::new("git")
        .args(["-C", clone.to_str().expect("utf8 clone")])
        .args(["worktree", "add", "-b", "foreign-branch"])
        .arg(&foreign)
        .output()
        .expect("git worktree add foreign");
    assert!(
        add.status.success(),
        "foreign worktree add failed: {}",
        String::from_utf8_lossy(&add.stderr)
    );

    let key = IssueKey {
        owner: "owner".to_string(),
        repo: "r".to_string(),
        number: 9,
    };
    let legacy = make_worktree(&cfg, key, "run-legacy-foreign").await;
    backdate_to_older_than(&legacy.path, 2);
    backdate_to_older_than(&foreign, 2);
    // Positive control: a stale review orphan must be swept by the
    // same tick, proving reap actually ran.
    let reap_proof = seed_stale_review_orphan(&cfg, "run-reap-proof");

    let capture = base.path().join("events.log");
    let file = std::fs::File::create(&capture).expect("capture file");
    let subscriber = build_test_subscriber(std::sync::Mutex::new(file));
    let outcome = {
        let _guard = tracing::subscriber::set_default(subscriber);
        tracing::callsite::rebuild_interest_cache();
        // first_iteration=false: startup OCI reconciliation is
        // unrelated to reap and warns based on host sandbox/docker
        // state; the legacy registration sweep and reap still run.
        mount_empty_issue_list(&server).await;
        let mut tick_cfg = cfg.clone();
        tick_cfg.api_base = server.uri();
        let cache = HttpCache::open(&tick_cfg.state_dir).expect("cache opens");
        let client = Client::with_cache(&tick_cfg, cache).expect("client builds");
        let clock: Arc<dyn caduceus::orchestration::Clock> = Arc::new(SystemClock);
        let pool = Arc::new(
            Pool::new(
                tick_cfg.worker_parallelism,
                DrainConfig::from_seconds_and_ms(
                    tick_cfg.drain_timeout_seconds,
                    tick_cfg.backpressure_budget_ms,
                ),
            )
            .with_lease_store_dir(
                tick_cfg.state_dir.clone(),
                Duration::from_secs(tick_cfg.worker_lease_ttl_seconds),
            ),
        );
        let services = caduceus::orchestration::Services::production(
            &tick_cfg,
            clock,
            Arc::new(client),
            GitRunner::new(&tick_cfg),
            Arc::clone(&pool),
            std::sync::Arc::new(caduceus::infra::disk::DiskPressureGuard::disabled()),
        );
        let mut set: tokio::task::JoinSet<(
            caduceus::error::CaduceusResult<TickOutcome>,
            Option<u16>,
        )> = tokio::task::JoinSet::new();
        let outcome = caduceus::tick::tick_inner(
            tick_cfg,
            services,
            pool,
            CancellationToken::new(),
            &mut set,
            true,
            false,
        )
        .await
        .expect("tick");
        outcome
    };
    tracing::callsite::rebuild_interest_cache();

    assert_eq!(outcome, TickOutcome::IdleEmpty);
    assert!(foreign.exists(), "foreign worktree must survive the tick");
    assert!(
        legacy.path.exists(),
        "legacy worktree must survive the tick"
    );
    assert!(
        !reap_proof.exists(),
        "stale review orphan must be swept, proving reap ran"
    );

    let body = std::fs::read_to_string(&capture).expect("read capture");
    let mut saw_review_gc = false;
    for line in body.lines() {
        let value: serde_json::Value = serde_json::from_str(line).expect("JSON log line");
        let level = value["level"].as_str().unwrap_or("");
        assert!(
            level != "WARN" && level != "ERROR",
            "tick must not log WARN/ERROR for foreign worktrees: {line}"
        );
        let message = value["fields"]["message"].as_str().unwrap_or("");
        let legacy_gc_spam = value["target"].as_str() == Some("caduceus::worktree::gc")
            && message.starts_with("worktree gc:");
        assert!(
            !line.contains("refusing to remove")
                && !line.contains("path escapes")
                && !legacy_gc_spam,
            "tick must not spam legacy gc lines: {line}"
        );
        if line.contains("review worktree gc completed") {
            saw_review_gc = true;
        }
    }
    assert!(saw_review_gc, "review worktree gc must run on the tick");
}

#[tokio::test]
async fn ci_rejection_retention_sweep_on_tick() {
    let base = tempfile::Builder::new()
        .prefix("caduceus-tick-ci-retention-")
        .tempdir()
        .expect("base");
    let cfg = tick_config(base.path(), vec!["owner/r".to_string()], None, None);
    std::fs::create_dir_all(&cfg.state_dir).expect("mkdir state");

    // Default run_retention_days is 30: a rejection last checked
    // 40 days ago prunes on the tick; yesterday's survives.
    let repo = caduceus::review::RepositoryId {
        owner: "owner".to_string(),
        repo: "r".to_string(),
    };
    let store =
        caduceus::state::review::ReviewStore::open(&cfg.state_dir).expect("review store opens");
    let now = Utc::now();
    store
        .record_ci_rejection_at(&repo, 7, "old-head", now - chrono::Duration::days(40))
        .expect("seed old rejection");
    store
        .record_ci_rejection_at(&repo, 7, "fresh-head", now - chrono::Duration::days(1))
        .expect("seed fresh rejection");
    drop(store);

    let server = MockServer::start().await;
    let outcome = run_tick(cfg.clone(), &server).await.expect("tick");
    assert_eq!(outcome, TickOutcome::IdleEmpty);

    let store =
        caduceus::state::review::ReviewStore::open(&cfg.state_dir).expect("review store reopens");
    assert!(
        store.ci_rejection(&repo, 7, "old-head").unwrap().is_none(),
        "expired CI rejection pruned by the tick"
    );
    assert!(
        store
            .ci_rejection(&repo, 7, "fresh-head")
            .unwrap()
            .is_some(),
        "fresh CI rejection survives the sweep"
    );
}

fn read_state_meta(state_dir: &std::path::Path) -> caduceus::meta::StateMeta {
    caduceus::meta::load(state_dir).expect("state meta loads")
}

// Tick-level companion to the gate-level arbiter in
// cadence_test.rs: a real cadence-skipped tick must keep the
// last completed tick's window in state_meta.json.
#[tokio::test]
async fn cadence_skipped_tick_keeps_last_tick_finished() {
    let base = tempfile::Builder::new()
        .prefix("caduceus-tick-test-")
        .tempdir()
        .expect("base");
    let bare = base.path().join("owner.git");
    let clone = base.path().join("owner").join("r");
    init_bare(&bare);
    init_clone(&bare, &clone);

    let cfg = tick_config(base.path(), vec!["owner/r".to_string()], None, None);
    let server = MockServer::start().await;

    // First tick completes and records last_tick_finished.
    let outcome = run_tick(cfg.clone(), &server).await.expect("first tick");
    assert_eq!(outcome, TickOutcome::IdleEmpty);
    let meta_after_first = read_state_meta(&cfg.state_dir);

    // Second tick fires immediately → cadence skip (default
    // poll_interval_seconds is 120; the two ticks are ms apart).
    let outcome = run_tick(cfg.clone(), &server).await.expect("second tick");
    assert_eq!(outcome, TickOutcome::SkippedCadence);
    let meta_after_skip = read_state_meta(&cfg.state_dir);

    // The skip must not have advanced the window or slid
    // next_allowed_poll_at, but must record its outcome.
    assert_eq!(
        meta_after_skip.last_tick_finished, meta_after_first.last_tick_finished,
        "skipped tick must not advance last_tick_finished"
    );
    assert_eq!(
        meta_after_skip.next_allowed_poll_at, meta_after_first.next_allowed_poll_at,
        "skipped tick must not slide next_allowed_poll_at"
    );
    assert_eq!(
        meta_after_skip.last_outcome,
        Some(TickOutcome::SkippedCadence)
    );
}

// Companion to the seam-level arbiter in awaiting_review_test.rs:
// the real tick must thread cfg.poll_interval_seconds into the
// success-path recording (it used to pass a hard-coded 0, leaving
// next_allowed_poll_at at the tick's own start time).
#[tokio::test]
async fn successful_tick_projects_next_allowed_poll_one_interval_ahead() {
    let base = tempfile::Builder::new()
        .prefix("caduceus-tick-test-")
        .tempdir()
        .expect("base");
    let bare = base.path().join("owner.git");
    let clone = base.path().join("owner").join("r");
    init_bare(&bare);
    init_clone(&bare, &clone);

    let cfg = tick_config(base.path(), vec!["owner/r".to_string()], None, None);
    let server = MockServer::start().await;
    let before = Utc::now();

    let outcome = run_tick(cfg.clone(), &server).await.expect("tick");
    assert_eq!(outcome, TickOutcome::IdleEmpty);

    let meta = read_state_meta(&cfg.state_dir);
    let next = meta
        .next_allowed_poll_at
        .expect("success path sets next_allowed_poll_at");
    let delta = (next - before).num_seconds();
    assert!(
        (119..=180).contains(&delta),
        "next_allowed_poll_at should be ~one interval (120s) past the tick start; got {delta}"
    );
}

#[tokio::test]
async fn tick_inner_retains_carried_task_and_ignores_issue_entries() {
    // Loop-mode retention + fossil-ignore: a task already in
    // the shared JoinSet must survive iterations untouched (not
    // drained), while legacy issue-queue fossils (`state.json`,
    // `claims/`) are ignored entirely — the tick never reads,
    // modifies, reaps, or quarantines them.
    // The carried task is a sentinel-blocked async task injected
    // directly into the set; assertions are on set membership +
    // the entries being untouched.
    let base = tempfile::Builder::new()
        .prefix("caduceus-tick-retain-")
        .tempdir()
        .expect("tempdir");
    let root = base.path();
    let bare = root.join("owner").join("r.git");
    init_bare(&bare);
    let clone = root.join("owner").join("r");
    init_clone(&bare, &clone);

    let sentinel = root.join("worker-release");
    let mut cfg = tick_config(root, vec!["owner/r".to_string()], None, None);
    cfg.worker_parallelism = 4;
    cfg.per_repo_parallelism = 4;
    cfg.poll_interval_seconds = 0;

    let server = MockServer::start().await;
    mount_empty_issue_list(&server).await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/r/pulls"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&server)
        .await;
    for n in [1u64, 2u64] {
        Mock::given(method("GET"))
            .and(path(format!("/repos/owner/r/issues/{n}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "number": n, "title": "t", "body": "b", "state": "open",
                "labels": [{"name": "autofix"}], "user": {"login": "owner"}
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/repos/owner/r/issues/{n}/comments")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/repos/owner/r/issues/{n}/events")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .mount(&server)
            .await;
    }
    cfg.api_base = server.uri();

    // Fossil issue-queue state, as left by an older binary: the
    // tick must neither read nor modify these bytes.
    let fossil_entry = |number: u64| {
        format!(
            r#"{{"key":{{"owner":"owner","repo":"r","number":{number}}},"phase":"queued","ticket_type":"code","attempts":0,"last_error":null,"last_run_id":null,"next_attempt_at":null,"finalization":null,"queued_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z","generation":1,"blocked_source":null,"blocked_recovery_hint":null}}"#
        )
    };
    let fossil1 = format!(
        r#"{{"version":2,"entries":{{"owner/r#1":{}}}}}"#,
        fossil_entry(1)
    );
    std::fs::create_dir_all(&cfg.state_dir).expect("state dir");
    std::fs::write(cfg.state_dir.join("state.json"), &fossil1).expect("seed fossil state.json");

    // Seed a stale issue claim file (dead pid, ancient start):
    // stop-use means the tick neither reaps nor quarantines it.
    let claims_dir = cfg.state_dir.join("claims");
    std::fs::create_dir_all(&claims_dir).expect("claims dir");
    let stale_claim = claims_dir.join("stale-stopuse.claim");
    std::fs::write(
        &stale_claim,
        serde_json::json!({
            "version": 1,
            "key": {"owner": "owner", "repo": "r", "number": 1},
            "run_id": "stale-run",
            "pid": 4_000_001_u32,
            "process_start_identity": "<boot>:0",
            "started_at": "2001-01-01T00:00:00Z",
            "worktree_path": null,
        })
        .to_string(),
    )
    .expect("seed stale claim file");

    let cache = HttpCache::open(&cfg.state_dir).expect("cache opens");
    let client = Client::with_cache(&cfg, cache).expect("client builds");
    let clock: Arc<dyn caduceus::orchestration::Clock> = Arc::new(SystemClock);
    let pool = Arc::new(
        Pool::new(
            4,
            DrainConfig::from_seconds_and_ms(cfg.drain_timeout_seconds, cfg.backpressure_budget_ms),
        )
        .with_lease_store_dir(
            cfg.state_dir.clone(),
            Duration::from_secs(cfg.worker_lease_ttl_seconds),
        )
        .with_per_repo_parallelism(4),
    );
    let services = caduceus::orchestration::Services::production(
        &cfg,
        clock,
        Arc::new(client),
        GitRunner::new(&cfg),
        Arc::clone(&pool),
        Arc::new(caduceus::infra::disk::DiskPressureGuard::disabled()),
    );
    let mut set: tokio::task::JoinSet<(caduceus::error::CaduceusResult<TickOutcome>, Option<u16>)> =
        tokio::task::JoinSet::new();
    let token = CancellationToken::new();

    // Injected in-flight task standing in for a review dispatched by
    // an earlier iteration. It blocks until the sentinel appears.
    let release = sentinel.clone();
    let carried_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let carried_flag = Arc::clone(&carried_done);
    set.spawn(async move {
        while !release.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        carried_flag.store(true, std::sync::atomic::Ordering::SeqCst);
        (Ok(TickOutcome::Processed), None)
    });

    let first = tokio::time::timeout(
        Duration::from_secs(30),
        caduceus::tick::tick_inner(
            cfg.clone(),
            services.clone(),
            Arc::clone(&pool),
            token.clone(),
            &mut set,
            false,
            true,
        ),
    )
    .await
    .expect("iteration 1 must not time out")
    .expect("iteration 1 succeeds");
    assert!(
        !carried_done.load(std::sync::atomic::Ordering::SeqCst),
        "carried task still running after iteration 1: {first:?}"
    );
    assert_eq!(
        set.len(),
        1,
        "carried task retained; no issue worker dispatched"
    );
    assert_eq!(
        std::fs::read(cfg.state_dir.join("state.json")).expect("state.json survives"),
        fossil1.as_bytes(),
        "legacy state.json untouched by the tick (iteration 1)"
    );

    let fossil2 = format!(
        r#"{{"version":2,"entries":{{"owner/r#1":{},"owner/r#2":{}}}}}"#,
        fossil_entry(1),
        fossil_entry(2)
    );
    std::fs::write(cfg.state_dir.join("state.json"), &fossil2).expect("seed fossil issue 2");
    let second = tokio::time::timeout(
        Duration::from_secs(30),
        caduceus::tick::tick_inner(
            cfg.clone(),
            services.clone(),
            Arc::clone(&pool),
            token.clone(),
            &mut set,
            false,
            false,
        ),
    )
    .await
    .expect("iteration 2 must not time out")
    .expect("iteration 2 succeeds");
    assert!(
        !carried_done.load(std::sync::atomic::Ordering::SeqCst),
        "carried task still running after iteration 2: {second:?}"
    );
    assert_eq!(
        set.len(),
        1,
        "carried task still retained; no worker dispatched for issue 2"
    );
    assert_eq!(
        std::fs::read(cfg.state_dir.join("state.json")).expect("state.json survives"),
        fossil2.as_bytes(),
        "legacy state.json untouched by the tick (iteration 2)"
    );

    assert!(
        stale_claim.exists(),
        "stale claim file left untouched by stop-use tick"
    );
    assert!(
        !claims_dir.join("corrupt").exists(),
        "no claim quarantine under stop-use"
    );

    std::fs::write(&sentinel, "").expect("release carried task");
    let mut finished = 0;
    while let Some(joined) = set.join_next().await {
        let _ = joined.expect("worker task did not panic");
        finished += 1;
    }
    assert_eq!(
        finished, 1,
        "only the carried task was ever spawned: {finished}"
    );
    assert!(
        carried_done.load(std::sync::atomic::Ordering::SeqCst),
        "carried task completed after release"
    );
}

#[tokio::test]
async fn run_with_config_long_lived_cancels_promptly_when_idle() {
    // Public loop path: with an empty queue the long-lived loop must
    // iterate (paced by poll_interval) and return Cancelled promptly
    // after token cancellation, without dispatching anything.
    let base = tempfile::Builder::new()
        .prefix("caduceus-tick-loopidle-")
        .tempdir()
        .expect("tempdir");
    let root = base.path();
    let mut cfg = tick_config(root, vec!["owner/r".to_string()], None, None);
    cfg.poll_interval_seconds = 1;

    let server = MockServer::start().await;
    mount_empty_issue_list(&server).await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/r/pulls"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&server)
        .await;
    cfg.api_base = server.uri();

    let pool = Arc::new(
        Pool::new(
            4,
            DrainConfig::from_seconds_and_ms(cfg.drain_timeout_seconds, cfg.backpressure_budget_ms),
        )
        .with_lease_store_dir(
            cfg.state_dir.clone(),
            Duration::from_secs(cfg.worker_lease_ttl_seconds),
        )
        .with_per_repo_parallelism(4),
    );
    let token = CancellationToken::new();
    let joined = tokio::task::LocalSet::new()
        .run_until(async move {
            let handle = tokio::task::spawn_local(caduceus::tick::run_with_config(
                cfg.clone(),
                pool,
                token.clone(),
                true,
            ));
            tokio::time::sleep(Duration::from_millis(2500)).await;
            token.cancel();
            tokio::time::timeout(Duration::from_secs(10), handle)
                .await
                .expect("loop must return promptly after cancellation")
                .expect("loop task did not panic")
        })
        .await;
    assert!(matches!(joined, Ok(TickOutcome::Cancelled)), "{joined:?}");
}

async fn wait_for_loop_lock_refusal(state_dir: &std::path::Path, budget_secs: u64) -> bool {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(budget_secs);
    while tokio::time::Instant::now() < deadline {
        if let Err(err) = caduceus::migrate_to_sqlite::rebuild_incremental_vacuum(state_dir, false)
        {
            if format!("{err:?}").contains("loop.lock") {
                return true;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

#[tokio::test]
async fn live_loops_exclude_vacuum_rebuild_via_shared_loop_lock() {
    // Shared `loop.lock`: a live `run --loop` process excludes
    // vacuum rebuild between iterations too (when the tick-scoped
    // scheduler lock is dropped), a second overlapping loop
    // coexists under the shared flock, and the rebuild proceeds
    // only after every loop has exited.
    let base = tempfile::Builder::new()
        .prefix("caduceus-tick-liveloop-")
        .tempdir()
        .expect("tempdir");
    let root = base.path();
    let mut cfg = tick_config(root, vec!["owner/r".to_string()], None, None);
    cfg.poll_interval_seconds = 30;
    std::fs::create_dir_all(&cfg.state_dir).expect("state dir");
    {
        let conn = caduceus::store::open_in(&cfg.state_dir).expect("seed store");
        drop(conn);
    }

    let server = MockServer::start().await;
    mount_empty_issue_list(&server).await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/r/pulls"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&server)
        .await;
    cfg.api_base = server.uri();

    let state_dir = cfg.state_dir.clone();
    let make_pool = |cfg: &Config| {
        Arc::new(
            Pool::new(
                2,
                DrainConfig::from_seconds_and_ms(
                    cfg.drain_timeout_seconds,
                    cfg.backpressure_budget_ms,
                ),
            )
            .with_lease_store_dir(
                cfg.state_dir.clone(),
                Duration::from_secs(cfg.worker_lease_ttl_seconds),
            ),
        )
    };
    let cfg_loop = cfg.clone();
    let state_dir_loop = state_dir.clone();
    tokio::task::LocalSet::new()
        .run_until(async move {
            let state_dir = &state_dir_loop;
            let token1 = CancellationToken::new();
            let loop1 = tokio::task::spawn_local(caduceus::tick::run_with_config(
                cfg_loop.clone(),
                make_pool(&cfg_loop),
                token1.clone(),
                true,
            ));
            // Let the spawned loop take its shared lock before the
            // first rebuild attempt; the poll below absorbs the
            // scheduler-held first tick.
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(
                wait_for_loop_lock_refusal(state_dir, 15).await,
                "live loop must exclude rebuild via loop.lock between iterations"
            );

            // Second overlapping loop (rolling restart) shares the flock.
            let token2 = CancellationToken::new();
            let loop2 = tokio::task::spawn_local(caduceus::tick::run_with_config(
                cfg_loop.clone(),
                make_pool(&cfg_loop),
                token2.clone(),
                true,
            ));
            tokio::time::sleep(Duration::from_millis(500)).await;
            assert!(
                wait_for_loop_lock_refusal(state_dir, 5).await,
                "overlapping loops must still exclude rebuild"
            );

            // The first loop exits while the second outlives it:
            // the remaining loop's shared lock alone must still
            // exclude the rebuild.
            token1.cancel();
            let joined1 = tokio::time::timeout(Duration::from_secs(10), loop1)
                .await
                .expect("first loop must return after cancellation")
                .expect("first loop task did not panic");
            assert!(matches!(joined1, Ok(TickOutcome::Cancelled)), "{joined1:?}");

            assert!(
                wait_for_loop_lock_refusal(state_dir, 5).await,
                "remaining live loop must still exclude rebuild"
            );

            token2.cancel();
            let joined2 = tokio::time::timeout(Duration::from_secs(10), loop2)
                .await
                .expect("second loop must return after cancellation")
                .expect("second loop task did not panic");
            assert!(matches!(joined2, Ok(TickOutcome::Cancelled)), "{joined2:?}");
        })
        .await;

    let report = caduceus::migrate_to_sqlite::rebuild_incremental_vacuum(&state_dir, false)
        .expect("rebuild proceeds after every loop exits");
    assert!(
        matches!(
            report.outcome,
            caduceus::migrate_to_sqlite::VacuumRebuildOutcome::Rebuilt { .. }
        ),
        "expected Rebuilt, got {:?}",
        report.outcome
    );
}

#[test]
fn tick_error_exits_only_for_terminal_class() {
    // Gen-1 warning pin: transient tick errors warn-and-
    // continue in the long-lived loop; only Terminal
    // (refuse-to-operate) errors exit the process.
    assert!(
        !caduceus::tick::tick_error_exits(&CaduceusError::GitHubApi {
            status: 403,
            message: "secondary rate limit exceeded".to_string(),
        }),
        "secondary-rate-limit 403 (Infrastructure) must not exit the loop"
    );
    assert!(
        caduceus::tick::tick_error_exits(&CaduceusError::LlmApi {
            status: 401,
            message: "bad credentials".to_string(),
        }),
        "deterministic LLM auth fault (Terminal) must exit the loop"
    );
    assert!(
        !caduceus::tick::tick_error_exits(&CaduceusError::RateLimited {
            reset_at: 60,
            remaining: 0,
            limit: None,
        }),
        "typed primary rate limit is not terminal"
    );
    assert!(
        caduceus::tick::tick_error_exits(&CaduceusError::StateCorrupt {
            path: std::path::PathBuf::from("state_meta.json"),
            message: "parse state_meta: expected value".to_string(),
        }),
        "corrupt state is deterministic local: exits immediately"
    );
    assert!(
        caduceus::tick::tick_error_exits(&CaduceusError::StoreVersionUnsupported {
            backend: "json",
            path: std::path::PathBuf::from("state_meta.json"),
            found: 99,
            supported: 3,
            guidance: "upgrade or reinitialise".to_string(),
        }),
        "unsupported store version is deterministic local: exits immediately"
    );
    assert!(
        caduceus::tick::tick_error_exits(&CaduceusError::Config("bad key".to_string())),
        "config errors are deterministic local: exit immediately"
    );
    // GitHubApi 401 is a deterministic remote
    // failure (dead credential) and exits immediately.
    // 404 no longer does: per-repo poll 404s are
    // diagnosed per-repo inside the poll, and any other
    // escaping 404 warn-and-continues under the
    // wall-clock window instead of exiting at once.
    assert!(
        caduceus::tick::tick_error_exits(&CaduceusError::GitHubApi {
            status: 401,
            message: "bad credentials".to_string(),
        }),
        "GitHubApi 401 must exit the loop immediately"
    );
    assert!(
        !caduceus::tick::tick_error_exits(&CaduceusError::GitHubApi {
            status: 404,
            message: "not found".to_string(),
        }),
        "GitHubApi 404 must not exit the loop immediately (#833)"
    );
    assert!(
        !caduceus::tick::tick_error_exits(&CaduceusError::GitHubApi {
            status: 500,
            message: "transient".to_string(),
        }),
        "GitHubApi 500 is transient: warn-and-continue"
    );
}

/// Settable clock for the wall-clock streak-bound pins:
/// the test advances it explicitly (plus a slow
/// background advancer so the cadence gate, which also
/// reads `services.clock`, stays satisfied at poll=1).
struct StepClock(std::sync::Arc<std::sync::Mutex<chrono::DateTime<chrono::Utc>>>);

impl caduceus::Clock for StepClock {
    fn now(&self) -> chrono::DateTime<chrono::Utc> {
        *self.0.lock().expect("step clock mutex")
    }
}

#[tokio::test]
async fn long_lived_loop_flushes_dirty_cache_before_shutdown() {
    let base = tempfile::tempdir().unwrap();
    let server = MockServer::start().await;
    let mut cfg = tick_config(base.path(), vec![], None, None);
    cfg.poll_interval_seconds = 1;
    cfg.api_base = server.uri();
    let cache = cfg.state_dir.join("cache/http.json");
    Mock::given(method("GET"))
        .and(path("/user/repos"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("etag", "\"repos\"")
                .set_body_json(serde_json::json!([])),
        )
        .mount(&server)
        .await;
    let pool = caduceus::tick::build_worker_pool(&cfg);
    let time = Arc::new(std::sync::Mutex::new(Utc::now()));
    let clock = Arc::new(StepClock(Arc::clone(&time)));
    let cancel = CancellationToken::new();
    let inspect = async {
        while server.received_requests().await.unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!cache.exists());
        *time.lock().unwrap() += chrono::Duration::seconds(300);
        while !cache.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(std::fs::read_to_string(cache)
            .unwrap()
            .contains("/user/repos"));
        cancel.cancel();
    };
    let run = caduceus::tick::run_with_config_and_clock(cfg, pool, cancel.clone(), true, clock);
    let (outcome, ()) =
        tokio::time::timeout(Duration::from_secs(8), async { tokio::join!(run, inspect) })
            .await
            .unwrap();
    assert_eq!(outcome.unwrap(), TickOutcome::Cancelled);
}

#[tokio::test]
async fn run_with_config_long_lived_exits_after_error_window() {
    // The long-lived loop's continuous-error bound is
    // wall-clock (60min on `services.clock`), not a tick
    // count. First: a plain transient 500 fails every
    // tick at poll=1 (repository-discovery API: no watched repos
    // configured, so every tick paginates /user/repos); after >30
    // tick-count bound) the loop must STILL be alive inside
    // the window. Then: the fake clock jumps past 60min
    // and the next error exits Err so the
    // supervisor/operator sees the failure.
    let base = tempfile::Builder::new()
        .prefix("caduceus-tick-loopwindow-")
        .tempdir()
        .expect("tempdir");
    let root = base.path();
    let mut cfg = tick_config(root, vec![], None, None);
    cfg.poll_interval_seconds = 1;

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/user/repos"))
        .respond_with(
            ResponseTemplate::new(500)
                .set_body_json(serde_json::json!({"message": "internal server error"})),
        )
        .mount(&server)
        .await;
    cfg.api_base = server.uri();

    let pool = Arc::new(
        Pool::new(
            4,
            DrainConfig::from_seconds_and_ms(cfg.drain_timeout_seconds, cfg.backpressure_budget_ms),
        )
        .with_lease_store_dir(
            cfg.state_dir.clone(),
            Duration::from_secs(cfg.worker_lease_ttl_seconds),
        )
        .with_per_repo_parallelism(4),
    );
    let clock_cell = std::sync::Arc::new(std::sync::Mutex::new(chrono::Utc::now()));
    let clock: std::sync::Arc<dyn caduceus::Clock> =
        std::sync::Arc::new(StepClock(clock_cell.clone()));
    let token = CancellationToken::new();
    let joined = tokio::task::LocalSet::new()
        .run_until(async move {
            // Advance +1 fake second per 15ms real so the cadence
            // gate stays satisfied at poll=1 without nearing the
            // 60min window during phase 1.
            let advancer_cell = clock_cell.clone();
            tokio::task::spawn_local(async move {
                loop {
                    tokio::time::sleep(Duration::from_millis(15)).await;
                    *advancer_cell.lock().expect("step clock mutex") +=
                        chrono::Duration::seconds(1);
                }
            });
            let handle = tokio::task::spawn_local(caduceus::tick::run_with_config_and_clock_paced(
                cfg.clone(),
                pool,
                token,
                true,
                clock,
                Duration::from_millis(20),
            ));
            // First: wait for >30 failing polls, then
            // assert the loop is still alive.
            let deadline = std::time::Instant::now() + Duration::from_secs(120);
            loop {
                let requests = server.received_requests().await.unwrap_or_default();
                let polls = requests
                    .iter()
                    .filter(|r| r.url.path() == "/user/repos")
                    .count();
                if polls > 30 {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "failing polls did not accumulate past the old tick-count bound"
                );
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            assert!(
                !handle.is_finished(),
                "loop must survive >30 consecutive errors inside the wall-clock window"
            );
            // Then: jump past the window; the next error
            // must exit.
            *clock_cell.lock().expect("step clock mutex") += chrono::Duration::seconds(3601);
            tokio::time::timeout(Duration::from_secs(30), handle)
                .await
                .expect("loop must exit after the error window elapses")
                .expect("loop task did not panic")
        })
        .await;
    let err = joined.expect_err("persistent failures must surface as Err");
    assert!(
        err.to_string().contains("500"),
        "surfaced error is the persistent poll failure: {err}"
    );
}

#[tokio::test]
async fn run_with_config_long_lived_exits_on_corrupt_state() {
    // Gen-2 warning pin (corrupt-state example): a permanent
    // deterministic local tick failure (StateCorrupt on
    // every tick) exits the loop immediately instead of
    // warn-looping forever.
    let base = tempfile::Builder::new()
        .prefix("caduceus-tick-loopcorrupt-")
        .tempdir()
        .expect("tempdir");
    let root = base.path();
    let mut cfg = tick_config(root, vec!["owner/r".to_string()], None, None);
    cfg.poll_interval_seconds = 1;
    std::fs::create_dir_all(&cfg.state_dir).expect("state dir");
    std::fs::write(cfg.state_dir.join("state_meta.json"), "not json{{{")
        .expect("corrupt meta fixture");

    let pool = Arc::new(
        Pool::new(
            4,
            DrainConfig::from_seconds_and_ms(cfg.drain_timeout_seconds, cfg.backpressure_budget_ms),
        )
        .with_lease_store_dir(
            cfg.state_dir.clone(),
            Duration::from_secs(cfg.worker_lease_ttl_seconds),
        )
        .with_per_repo_parallelism(4),
    );
    let token = CancellationToken::new();
    let joined = tokio::task::LocalSet::new()
        .run_until(async move {
            let handle = tokio::task::spawn_local(caduceus::tick::run_with_config(
                cfg.clone(),
                pool,
                token,
                true,
            ));
            tokio::time::timeout(Duration::from_secs(20), handle)
                .await
                .expect("loop must exit on persistent corrupt state")
                .expect("loop task did not panic")
        })
        .await;
    let err = joined.expect_err("corrupt state must surface as Err");
    assert!(
        err.to_string().contains("corrupt state file"),
        "surfaced error names the corrupt state: {err}"
    );
}

#[tokio::test]
async fn run_with_config_long_lived_continues_after_tick_errors() {
    // Regression: a tick whose GitHub poll
    // fails with an untyped 403 (no Retry-After header, no
    // secondary-limit message -> GitHubApi ->
    // Infrastructure) must warn-and-continue in the
    // long-lived loop, not exit run_with_config. Before
    // the fix the loop broke Err on the first tick; the
    // handle resolved Err(GitHubApi 403) long before the
    // cancellation below. (Secondary-shaped 403s now type
    // as RateLimited in the client — see the survival pin
    // below — so this pin uses a plain Forbidden body to
    // keep covering the untyped path.)
    let base = tempfile::Builder::new()
        .prefix("caduceus-tick-loop403-")
        .tempdir()
        .expect("tempdir");
    let root = base.path();
    let mut cfg = tick_config(root, vec!["owner/r".to_string()], None, None);
    cfg.poll_interval_seconds = 1;

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/r/issues"))
        .respond_with(
            ResponseTemplate::new(403).set_body_json(serde_json::json!({"message": "Forbidden"})),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/r/pulls"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&server)
        .await;
    cfg.api_base = server.uri();

    let pool = Arc::new(
        Pool::new(
            4,
            DrainConfig::from_seconds_and_ms(cfg.drain_timeout_seconds, cfg.backpressure_budget_ms),
        )
        .with_lease_store_dir(
            cfg.state_dir.clone(),
            Duration::from_secs(cfg.worker_lease_ttl_seconds),
        )
        .with_per_repo_parallelism(4),
    );
    let token = CancellationToken::new();
    let joined = tokio::task::LocalSet::new()
        .run_until(async move {
            let handle = tokio::task::spawn_local(caduceus::tick::run_with_config(
                cfg.clone(),
                pool,
                token.clone(),
                true,
            ));
            tokio::time::sleep(Duration::from_millis(2500)).await;
            token.cancel();
            tokio::time::timeout(Duration::from_secs(10), handle)
                .await
                .expect("loop must return promptly after cancellation")
                .expect("loop task did not panic")
        })
        .await;
    assert!(matches!(joined, Ok(TickOutcome::Cancelled)), "{joined:?}");
}

const RECONCILE_DOCKER: &str = r#"#!/bin/sh
set -eu
cd "$(dirname "$0")"
echo "$1" >> calls
case "$1" in
  ps)
    printf '%s\0' "$@" >> listing
    if [ -f deny ]; then echo "fixture denied listing" >&2; exit 125; fi
    if [ -f ps-output ]; then cat ps-output; fi ;;
  stop) : > stopped ;;
  rm) : > removed ;;
  inspect) echo "not found" >&2; exit 1 ;;
  *) exit 125 ;;
esac
"#;

fn assert_listing(daemon_id: &str) {
    use caduceus::executor::oci_lifecycle::{
        daemon_discovery_template_for_tests, ps_run_template_for_tests,
    };
    let format = format!(
        "{{{{.ID}}}}\t{}\t{}",
        daemon_discovery_template_for_tests(),
        ps_run_template_for_tests()
    );
    assert_eq!(
        std::fs::read_to_string("listing").unwrap(),
        format!("ps\0-a\0--filter\0label=caduceus.daemon_id={daemon_id}\0--format\0{format}\0")
    );
    std::fs::remove_file("listing").unwrap();
}

fn reconcile_config(root: &Path) -> Config {
    let mut cfg = tick_config(root, vec!["owner/r".into()], None, None);
    cfg.sandbox = Config::test_defaults(root).sandbox;
    cfg.review = Some(review_support::oci_without_ci());
    cfg.poll_interval_seconds = 0;
    cfg.state_backend = "sqlite".into();
    cfg
}

async fn assert_listing_denied(cfg: &Config, server: &MockServer) {
    let requests = server.received_requests().await.unwrap().len();
    std::fs::write("deny", "").unwrap();
    let err = run_tick(cfg.clone(), server)
        .await
        .expect_err("failed listing must abort startup");
    assert!(
        matches!(&err, CaduceusError::OciEngineUnavailable { detail }
        if detail.trim() == "fixture denied listing"),
        "{err:?}"
    );
    assert_eq!(server.received_requests().await.unwrap().len(), requests);
    std::fs::remove_file("deny").unwrap();
}

async fn assert_empty_store_denial(server: &MockServer) {
    use caduceus::review::{RepositoryId, ReviewTarget};
    use caduceus::state::meta::MetaStore;
    use caduceus::state::review::{ReviewPhase, ReviewStore};

    let root = tempfile::tempdir().unwrap();
    let cfg = reconcile_config(root.path());
    let store = ReviewStore::open_sqlite(&cfg.state_dir).unwrap();
    store
        .enqueue_review(&ReviewTarget {
            repository: RepositoryId {
                owner: "owner".into(),
                repo: "r".into(),
            },
            pull_request: 1,
            head_sha: "a".repeat(40),
            base_sha: "b".repeat(40),
            base_ref: "main".into(),
            merge_base: "b".repeat(40),
        })
        .unwrap();
    let queued = store.review_queue_snapshot().unwrap();
    assert_eq!(queued.entries.len(), 1);
    assert_eq!(
        queued.entries.values().next().unwrap().phase,
        ReviewPhase::Queued
    );
    let db = caduceus::state::store::open_in(&cfg.state_dir).unwrap();
    let assert_idle = || {
        let counts: (i64, i64) = db
            .query_row(
                "SELECT (SELECT count(*) FROM oci_runs), (SELECT count(*) FROM leases)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(counts, (0, 0));
        assert_eq!(std::fs::read_dir(store.claims_dir()).unwrap().count(), 0);
        assert_eq!(store.review_queue_snapshot().unwrap(), queued);
    };
    assert_idle();
    assert_listing_denied(&cfg, server).await;
    assert_idle();
    let id = MetaStore::open_sqlite(&cfg.state_dir)
        .unwrap()
        .get_or_create_installation_uuid()
        .unwrap();
    assert_listing(&id);
}

async fn assert_discovery_since(server: &MockServer, start: usize) {
    assert!(server.received_requests().await.unwrap()[start..]
        .iter()
        .any(|r| r.method.as_str() == "GET" && r.url.path() == "/repos/owner/r/pulls"));
}

#[tokio::test]
async fn oci_reconcile_first_iteration_only_spares_cohort_straggler() {
    use std::io::Write;
    use std::os::unix::{fs::PermissionsExt, process::CommandExt};

    const CHILD: &str = "caduceus-reconcile-test-child";
    const VERIFIED: &str = "verified straggler survival and startup teardown";

    // Only this exact re-exec gets the private working directory and docker on PATH.
    if std::env::args_os().next().as_deref() != Some(std::ffi::OsStr::new(CHILD)) {
        let stub = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .expect("stub tempdir");
        let dir = stub.path().canonicalize().expect("absolute stub path");
        let docker = dir.join("docker");
        std::fs::File::create_new(&docker)
            .expect("create docker stub")
            .write_all(RECONCILE_DOCKER.as_bytes())
            .expect("write docker stub");
        std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o700))
            .expect("chmod docker stub");
        // The missing-binary control must never fall through to a host engine.
        for tool in ["git", "dirname", "cat"] {
            std::os::unix::fs::symlink(which::which(tool).unwrap(), dir.join(tool)).unwrap();
        }
        let output = Command::new(std::env::current_exe().expect("tick test executable"))
            .arg0(CHILD)
            .current_dir(&dir)
            .args([
                "--exact",
                "oci_reconcile_first_iteration_only_spares_cohort_straggler",
                "--nocapture",
            ])
            .env_clear()
            .env("HOME", &dir)
            .env("TMPDIR", &dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("PATH", std::env::join_paths([&dir]).expect("stub PATH"))
            .output()
            .expect("run reconciliation child");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stderr.lines().any(|line| line == VERIFIED),
            "reconciliation child failed or did not run ({}):\n{}\n{stderr}",
            output.status,
            String::from_utf8_lossy(&output.stdout)
        );
        return;
    }
    let stub_dir = std::env::current_dir().expect("child working directory");
    assert_eq!(std::env::var_os("PATH").unwrap(), stub_dir.as_os_str());
    let docker = stub_dir.join("docker");
    assert_eq!(std::fs::read_to_string(&docker).unwrap(), RECONCILE_DOCKER);
    nix::unistd::access(&docker, nix::unistd::AccessFlags::X_OK).expect("executable docker stub");
    let stopped = stub_dir.join("stopped");
    let calls = || std::fs::read_to_string(stub_dir.join("calls")).expect("engine calls");

    // Regression pin for the 137 supervision deaths (Owen/Marta):
    // a run dispatched in cohort N that is still Running when
    // iteration N+1 starts must NOT be torn down by step 3.1
    // startup recovery. Reconcile is startup-only: first
    // iteration runs it, later iterations must not invoke any
    // stop argv against the straggler's container.
    use caduceus::state::meta::MetaStore;
    use caduceus::state::oci_run::{ContainerRunRow, OciLifecycleState, OciRunDao, OciRunState};

    let root = tempfile::tempdir().expect("tempdir");
    let bare = root.path().join("bare.git");
    init_bare(&bare);
    init_clone(&bare, &root.path().join("owner").join("r"));

    let sentinel = root.path().join("worker-release");
    let mut cfg = reconcile_config(root.path());
    assert!(cfg.sandbox.is_some(), "pin needs the sandbox gate open");
    assert_eq!(
        cfg.sandbox().engine,
        caduceus::executor::SandboxEngine::Docker
    );
    let server = MockServer::start().await;
    assert_empty_store_denial(&server).await;
    assert_eq!(calls(), "ps\n");
    mount_empty_issue_list(&server).await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/r/pulls"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&server)
        .await;
    cfg.api_base = server.uri();

    let client = Client::with_config(&cfg).expect("client builds");
    let clock: Arc<dyn caduceus::orchestration::Clock> = Arc::new(SystemClock);
    let pool = Arc::new(
        Pool::new(
            4,
            DrainConfig::from_seconds_and_ms(cfg.drain_timeout_seconds, cfg.backpressure_budget_ms),
        )
        .with_lease_store_dir(
            cfg.state_dir.clone(),
            Duration::from_secs(cfg.worker_lease_ttl_seconds),
        )
        .with_per_repo_parallelism(4),
    );
    let services = caduceus::orchestration::Services::production(
        &cfg,
        clock,
        Arc::new(client),
        GitRunner::new(&cfg),
        Arc::clone(&pool),
        Arc::new(caduceus::infra::disk::DiskPressureGuard::disabled()),
    );
    let mut set: tokio::task::JoinSet<(caduceus::error::CaduceusResult<TickOutcome>, Option<u16>)> =
        tokio::task::JoinSet::new();
    let token = CancellationToken::new();

    // Carried in-flight task: the previous cohort's straggler,
    // retained in the JoinSet across iterations (real shape).
    let release = sentinel.clone();
    set.spawn(async move {
        while !release.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        (Ok(TickOutcome::Processed), None)
    });

    // Iteration 1 (first=true): startup recovery runs (nothing to
    // reconcile yet) and the installation UUID is established.
    tokio::time::timeout(
        Duration::from_secs(30),
        caduceus::tick::tick_inner(
            cfg.clone(),
            services.clone(),
            Arc::clone(&pool),
            token.clone(),
            &mut set,
            false,
            true,
        ),
    )
    .await
    .expect("iteration 1 must not time out")
    .expect("iteration 1 succeeds");
    assert_eq!(calls(), "ps\nps\n");
    assert_discovery_since(&server, 0).await;

    // The straggler's durable row + labeled container now exist,
    // still Running — exactly the state reconcile used to kill.
    let daemon_id = MetaStore::open_sqlite(&cfg.state_dir)
        .expect("meta opens")
        .get_or_create_installation_uuid()
        .expect("installation uuid");
    assert_listing(&daemon_id);
    let dao =
        OciRunDao::new(caduceus::state::store::open_in(&cfg.state_dir).expect("state db opens"));
    dao.insert(&ContainerRunRow {
        run_id: "straggler-run".to_string(),
        container_id: Some("live-container".to_string()),
        state: OciLifecycleState::Running,
        engine: "Docker".to_string(),
        created_at: "2026-01-01T00:00:00Z".to_string(),
        updated_at: "2026-01-01T00:00:00Z".to_string(),
        daemon_id: daemon_id.clone(),
        issue_id: "owner/repo#1".to_string(),
        worker_command_sha256: "test-command-sha".to_string(),
    })
    .expect("insert straggler row");
    let snapshot = || {
        let row = dao.get("straggler-run").unwrap().unwrap();
        assert_eq!(row.state, OciLifecycleState::Running);
        assert_eq!(row.container_id.as_deref(), Some("live-container"));
        (
            row.run_id,
            row.container_id,
            row.state,
            row.engine,
            row.created_at,
            row.updated_at,
            row.daemon_id,
            row.issue_id,
            row.worker_command_sha256,
        )
    };
    let active = snapshot();
    writeln!(
        std::fs::File::create_new(stub_dir.join("ps-output")).expect("create private ps output"),
        "live-container\t{daemon_id}\tstraggler-run"
    )
    .expect("publish straggler to docker stub");

    // Iteration 2 (first=false): reconcile must be gated off — no
    // stop argv, row untouched, carried task still supervised.
    tokio::time::timeout(
        Duration::from_secs(30),
        caduceus::tick::tick_inner(
            cfg.clone(),
            services.clone(),
            Arc::clone(&pool),
            token.clone(),
            &mut set,
            false,
            false,
        ),
    )
    .await
    .expect("iteration 2 must not time out")
    .expect("iteration 2 succeeds");
    assert!(
        !stopped.exists(),
        "iteration 2 must not stop the still-running straggler's container"
    );
    assert_eq!(snapshot(), active);
    assert!(!set.is_empty(), "carried task still supervised");
    assert_eq!(calls(), "ps\nps\n");

    assert_listing_denied(&cfg, &server).await;
    assert_eq!(snapshot(), active);
    assert_listing(&daemon_id);
    assert_eq!(calls(), "ps\nps\nps\n");
    let requests = server.received_requests().await.unwrap().len();
    std::fs::rename(&docker, "disabled").unwrap();
    run_tick(cfg.clone(), &server)
        .await
        .expect("absent binary skips recovery");
    assert_eq!(snapshot(), active);
    assert_discovery_since(&server, requests).await;
    std::fs::rename("disabled", &docker).unwrap();
    assert_eq!(calls(), "ps\nps\nps\n");

    // Control (first=true again): startup recovery is armed and
    // does tear the labeled container down — proving the shim and
    // gate wiring, so the iteration-2 assertions discriminate.
    tokio::time::timeout(
        Duration::from_secs(30),
        caduceus::tick::tick_inner(
            cfg.clone(),
            services.clone(),
            Arc::clone(&pool),
            token.clone(),
            &mut set,
            false,
            true,
        ),
    )
    .await
    .expect("control iteration must not time out")
    .expect("control iteration succeeds");
    assert!(
        stopped.exists(),
        "first-iteration control must run startup reconciliation teardown"
    );
    assert_eq!(calls(), "ps\nps\nps\nps\nstop\nrm\ninspect\n");
    assert_listing(&daemon_id);
    assert_eq!(
        dao.get("straggler-run").unwrap().unwrap().state,
        OciLifecycleState::Removed
    );

    std::fs::write(&sentinel, "").expect("release carried task");
    while let Some(joined) = set.join_next().await {
        let _ = joined.expect("carried task did not panic");
    }
    eprintln!("{VERIFIED}");
}

#[tokio::test]
async fn run_with_config_long_lived_survives_secondary_rate_limit_403() {
    // Survival pin (discriminating): GitHub secondary
    // rate limits arrive as 403 + Retry-After. The client
    // types them RateLimited, which the tick classifies as
    // a non-fatal Ok outcome, so the loop's error streak
    // never accrues. The StepClock jump past the 60-minute
    // window is the discriminator: an untyped GitHubApi
    // 403 regression would accrue a streak from the first
    // poll and exit on the next tick after the jump.
    //
    // Retry-After is 30 (not a realistic 120) so the
    // advancer at +1 fake sec/100ms real clears the gate
    // in ~3 real seconds instead of ~12; the gate still
    // blocks multiple prechecks, exercising the same path.
    let base = tempfile::Builder::new()
        .prefix("caduceus-tick-loopsecondary-")
        .tempdir()
        .expect("tempdir");
    let root = base.path();
    let mut cfg = tick_config(root, vec!["owner/r".to_string()], None, None);
    cfg.poll_interval_seconds = 1;
    cfg.review = Some(review_support::oci_without_ci());

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/owner/r/pulls"))
        .respond_with(
            ResponseTemplate::new(403)
                .insert_header("Retry-After", "30")
                .set_body_json(
                    serde_json::json!({"message": "You have exceeded a secondary rate limit"}),
                ),
        )
        .mount(&server)
        .await;
    cfg.api_base = server.uri();

    let pool = Arc::new(
        Pool::new(
            4,
            DrainConfig::from_seconds_and_ms(cfg.drain_timeout_seconds, cfg.backpressure_budget_ms),
        )
        .with_lease_store_dir(
            cfg.state_dir.clone(),
            Duration::from_secs(cfg.worker_lease_ttl_seconds),
        )
        .with_per_repo_parallelism(4),
    );
    let clock_cell = std::sync::Arc::new(std::sync::Mutex::new(chrono::Utc::now()));
    let clock: std::sync::Arc<dyn caduceus::Clock> =
        std::sync::Arc::new(StepClock(clock_cell.clone()));
    let token = CancellationToken::new();
    let joined = tokio::task::LocalSet::new()
        .run_until(async move {
            // Slow advancer (+1 fake second per 100ms real)
            // keeps the cadence gate satisfied at poll=1.
            let advancer_cell = clock_cell.clone();
            tokio::task::spawn_local(async move {
                loop {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    *advancer_cell.lock().expect("step clock mutex") +=
                        chrono::Duration::seconds(1);
                }
            });
            let handle = tokio::task::spawn_local(caduceus::tick::run_with_config_and_clock(
                cfg.clone(),
                pool,
                token.clone(),
                true,
                clock,
            ));
            // First: two paced polls (the cadence gate
            // admits the second only once the fake clock
            // passes the Retry-After gate).
            let deadline = std::time::Instant::now() + Duration::from_secs(120);
            loop {
                let requests = server.received_requests().await.unwrap_or_default();
                let polls = requests
                    .iter()
                    .filter(|r| r.url.path() == "/repos/owner/r/pulls")
                    .count();
                if polls >= 2 {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "secondary-limited polls did not accumulate"
                );
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            assert!(
                !handle.is_finished(),
                "typed rate-limit ticks must not exit the loop"
            );
            // Then: jump far past the 60-minute error
            // window. Typed RateLimited ticks return Ok, so
            // no streak accrues and the loop survives; an
            // untyped GitHubApi 403 regression would exit
            // on the next tick here.
            *clock_cell.lock().expect("step clock mutex") += chrono::Duration::seconds(7201);
            let deadline = std::time::Instant::now() + Duration::from_secs(60);
            loop {
                let requests = server.received_requests().await.unwrap_or_default();
                let polls = requests
                    .iter()
                    .filter(|r| r.url.path() == "/repos/owner/r/pulls")
                    .count();
                if polls >= 3 {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "loop stopped polling after the window jump"
                );
                assert!(
                    !handle.is_finished(),
                    "loop must survive sustained typed rate limits across the window jump"
                );
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            assert!(
                !handle.is_finished(),
                "loop must survive sustained typed rate limits across the window jump"
            );
            token.cancel();
            let outcome = tokio::time::timeout(Duration::from_secs(10), handle)
                .await
                .expect("loop must return promptly after cancellation")
                .expect("loop task did not panic");
            let requests = server.received_requests().await.unwrap_or_default();
            let polls = requests
                .iter()
                .filter(|r| r.url.path() == "/repos/owner/r/pulls")
                .count();
            (outcome, polls)
        })
        .await;
    let (outcome, polls) = joined;
    assert!(matches!(outcome, Ok(TickOutcome::Cancelled)), "{outcome:?}");
    assert!(
        polls >= 3,
        "sustained paced polls actually happened: {polls}"
    );
}

/// Fake tick + listener pair for the cancel race: the listener
/// cancels the shared token and returns, like `listen_on` after its
/// pool drain. The tick finalizes only after observing the
/// cancellation and crossing another await, so dropping the tick
/// future at the cancel instant leaves the flag false — drop-side
/// finalization (cache flush, run guards) cannot set it.
async fn run_cancel_race(long_lived: bool) -> (caduceus::error::CaduceusResult<TickOutcome>, bool) {
    use std::sync::atomic::{AtomicBool, Ordering};

    let finalized = Arc::new(AtomicBool::new(false));
    let token = CancellationToken::new();
    let tick_finalized = Arc::clone(&finalized);
    let tick_token = token.clone();
    let mut tick_fut = std::pin::pin!(async move {
        tick_token.cancelled().await;
        tokio::time::sleep(Duration::from_millis(10)).await;
        tick_finalized.store(true, Ordering::SeqCst);
        Ok::<TickOutcome, CaduceusError>(TickOutcome::Processed)
    });
    let listener_token = token.clone();
    let listener = async move {
        listener_token.cancel();
        Ok::<(), std::io::Error>(())
    };
    let outcome =
        caduceus::tick::race_tick_with_listener(tick_fut.as_mut(), listener, long_lived).await;
    (outcome, finalized.load(Ordering::SeqCst))
}

#[tokio::test]
async fn oneshot_cancel_awaits_tick_finalization() {
    // One-shot cancel discards the tick outcome (Cancelled / exit 0)
    // but must still await the tick so finalization completes.
    let (outcome, finalized) = run_cancel_race(false).await;
    assert!(matches!(outcome, Ok(TickOutcome::Cancelled)), "{outcome:?}");
    assert!(
        finalized,
        "one-shot cancel must await tick finalization before returning"
    );
}

#[tokio::test]
async fn long_lived_cancel_awaits_tick_and_returns_its_outcome() {
    let (outcome, finalized) = run_cancel_race(true).await;
    assert!(matches!(outcome, Ok(TickOutcome::Processed)), "{outcome:?}");
    assert!(
        finalized,
        "long-lived cancel must await tick finalization before returning"
    );
}
