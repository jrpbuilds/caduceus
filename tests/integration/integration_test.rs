//! Process-level checks for discovery, review admission and shutdown against loopback GitHub.

#[path = "../fixtures/mod.rs"]
mod fixtures;

mod run {
    use super::fixtures::{tempdir, MockGitHub};
    use caduceus::config::Config;
    use caduceus::error::CaduceusError;
    use caduceus::meta::{MetaStore, StateMeta, TickOutcome};
    use caduceus::review::{RepositoryId, ReviewTarget};
    use caduceus::state::review::{ReviewPhase, ReviewStore};
    use caduceus::state::LoopLock;
    use chrono::Utc;
    use nix::sys::signal::{kill, Signal};
    use nix::unistd::Pid;
    use rusqlite::OptionalExtension;
    use serde_json::{json, Value};
    use std::fs;
    use std::path::PathBuf;
    use std::process::Stdio;
    use std::time::Duration;
    use tokio::process::{Child, Command};
    use tokio::time::{sleep, timeout};
    use wiremock::matchers::{method, path, query_param, query_param_is_missing};
    use wiremock::{Mock, ResponseTemplate};

    const REPOS: &str = "/user/repos";
    const DEADLINE: Duration = Duration::from_secs(15);
    const INTERVAL: i64 = 3600;

    struct Cli {
        dir: PathBuf,
        gh: MockGitHub,
        config: Value,
    }

    impl Cli {
        async fn new() -> Self {
            let dir = tempdir("run-cli");
            let gh = MockGitHub::start().await;
            assert!(gh.server().address().ip().is_loopback());
            let config = json!({
                "state_dir": dir,
                "state_backend": "json",
                "api_base": gh.uri(),
                "poll_interval_seconds": INTERVAL,
                "review": {},
            });
            Self { dir, gh, config }
        }

        async fn healthy() -> Self {
            let cli = Self::new().await;
            cli.gh.mount("GET", REPOS, json!([])).await;
            cli
        }

        fn command(&self) -> Command {
            let config = self.dir.join("config.yaml");
            fs::write(&config, serde_yaml::to_string(&self.config).unwrap()).unwrap();
            assert_eq!(Config::load_from(&config).unwrap().api_base, self.gh.uri());
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_caduceus"));
            cmd.arg("run")
                .env_clear()
                .current_dir(&self.dir)
                .env("HOME", &self.dir)
                .env("TMPDIR", &self.dir)
                .env("PATH", self.dir.join("empty-bin"))
                .env("CADUCEUS_CONFIG", config)
                .env("CADUCEUS_GITHUB_TOKEN", "local-test-token")
                .env("HTTPS_PROXY", self.gh.uri())
                .env("HTTP_PROXY", self.gh.uri())
                .env("NO_PROXY", "127.0.0.1")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(fs::File::create(self.dir.join("stderr")).unwrap())
                .kill_on_drop(true);
            cmd
        }

        async fn wait(&self, mut child: Child, expected: i32) {
            let status = match timeout(DEADLINE, child.wait()).await {
                Ok(result) => result.unwrap(),
                Err(_) => {
                    child.kill().await.unwrap();
                    panic!("run exceeded its deadline");
                }
            };
            let log = fs::read_to_string(self.dir.join("stderr")).unwrap();
            assert_eq!(status.code(), Some(expected), "unexpected run exit: {log}");
            assert!(!log.contains("panicked at"), "{log}");
        }

        async fn once(&self, expected: i32) {
            self.wait(self.command().spawn().unwrap(), expected).await;
        }

        async fn gets(&self, expected: &[&str]) {
            let requests = self.gh.recorded_requests().await;
            let paths: Vec<_> = requests
                .iter()
                .map(|r| {
                    assert_eq!(r.method.as_str(), "GET", "{r:?}");
                    r.url.path()
                })
                .collect();
            assert_eq!(paths, expected, "unexpected GitHub requests");
        }

        fn meta(&self, outcome: TickOutcome) -> StateMeta {
            let bytes = fs::read(self.dir.join("state_meta.json")).unwrap();
            let meta: StateMeta = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(meta.last_outcome, Some(outcome), "{meta:?}");
            assert!(meta.last_tick_started.is_some() && meta.last_tick_finished.is_some());
            meta
        }

        async fn repeat_after_cadence(&self, first: &StateMeta, outcome: TickOutcome) -> StateMeta {
            // A normal cadence skip must no longer be possible on restart.
            let interval =
                chrono::Duration::seconds(self.config["poll_interval_seconds"].as_i64().unwrap());
            let previous = first.last_tick_finished.unwrap();
            let due = previous + interval;
            if let Ok(delay) = (due - Utc::now()).to_std() {
                assert!(delay <= DEADLINE);
                sleep(delay).await;
            }
            self.once(0).await;
            let second = self.meta(outcome);
            let started = second.last_tick_started.unwrap();
            let finished = second.last_tick_finished.unwrap();
            assert!(started >= due);
            assert!(finished >= started && finished > previous);
            if outcome == TickOutcome::IdleEmpty {
                assert_eq!(second.next_allowed_poll_at, Some(finished + interval));
            }
            second
        }

        async fn restart_within_cadence(&self, first: &StateMeta) {
            assert!(first.next_allowed_poll_at.is_some());
            self.once(0).await;
            let second = self.meta(TickOutcome::SkippedCadence);
            assert_eq!(second.last_tick_finished, first.last_tick_finished);
            assert_eq!(second.next_allowed_poll_at, first.next_allowed_poll_at);
            self.gets(&[REPOS]).await;
        }
    }

    #[tokio::test]
    async fn discovery_preserves_legacy_bytes_and_cadence() {
        let fossil = json!({"version": 2, "entries": {"octocat/hello-world#1": {
            "key": {"owner": "octocat", "repo": "hello-world", "number": 1},
            "phase": "awaiting_review", "ticket_type": "code", "attempts": 1,
            "last_error": null, "last_run_id": null, "next_attempt_at": null,
            "finalization": null, "generation": 1,
            "queued_at": "2026-01-01T00:00:00Z", "updated_at": "2026-01-01T00:00:00Z",
            "blocked_source": null, "blocked_recovery_hint": null
        }}})
        .to_string();
        for legacy in [None, Some(fossil.as_str()), Some("not json {")] {
            let cli = Cli::healthy().await;
            let file = cli.dir.join("state.json");
            if let Some(text) = legacy {
                fs::write(&file, text).unwrap();
            }
            cli.once(0).await;
            cli.gets(&[REPOS]).await;
            let first = cli.meta(TickOutcome::IdleEmpty);
            assert_eq!(first.last_http_status, None);
            assert_eq!(
                first.next_allowed_poll_at,
                Some(first.last_tick_finished.unwrap() + chrono::Duration::seconds(INTERVAL))
            );
            match legacy {
                Some(text) => assert_eq!(fs::read(&file).unwrap(), text.as_bytes()),
                None => {
                    assert!(!file.exists());
                    cli.restart_within_cadence(&first).await;
                    assert!(!file.exists());
                }
            }
            assert!(!cli.dir.join("runs").exists());
        }

        let mut cli = Cli::new().await;
        cli.config["poll_interval_seconds"] = json!(1);
        let pulls = "/repos/owner/r/pulls";
        cli.gh
            .mount("GET", REPOS, json!([{"full_name":"owner/r"}]))
            .await;
        cli.gh.mount("GET", pulls, json!([])).await;
        cli.once(0).await;
        cli.gets(&[REPOS, pulls]).await;
        let first = cli.meta(TickOutcome::IdleEmpty);
        cli.repeat_after_cadence(&first, TickOutcome::IdleEmpty)
            .await;
        cli.gets(&[REPOS, pulls, REPOS, pulls]).await;
    }

    #[tokio::test]
    async fn corrupt_active_metadata_stops_before_discovery() {
        let cli = Cli::healthy().await;
        let file = cli.dir.join("state_meta.json");
        let bad = b"not json {".as_slice();
        fs::write(&file, bad).unwrap();
        cli.once(1).await;
        cli.gets(&[]).await;
        // Loading through MetaStore here could create the quarantine evidence itself.
        assert!(
            cli.dir.join("state_meta.corrupt").is_file(),
            "missing corruption marker"
        );
        assert_eq!(fs::read(file).unwrap(), bad);
        let backup = fs::read_dir(&cli.dir)
            .unwrap()
            .map(|e| e.unwrap())
            .find(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("state_meta.json.corrupt-")
            })
            .expect("missing corrupt metadata backup");
        assert_eq!(fs::read(backup.path()).unwrap(), bad);
        assert!(!cli.dir.join("runs").exists());

        let dir = tempdir("corrupt-meta-open");
        let input = dir.join("state_meta.json");
        fs::write(&input, bad).unwrap();
        let err = MetaStore::open(&dir).unwrap_err();
        assert!(
            matches!(&err, CaduceusError::StateCorrupt { path, .. } if path == &input),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn discovery_exhaustion_blocks_the_next_tick() {
        for status in [429, 403] {
            let mut cli = Cli::new().await;
            cli.config["poll_interval_seconds"] = json!(1);
            let page = Mock::given(method("GET")).and(path(REPOS));
            let exhausted = if status == 403 {
                let link = format!("<{}{REPOS}?page=2>; rel=\"next\"", cli.gh.uri());
                page.and(query_param_is_missing("page"))
                    .respond_with(
                        ResponseTemplate::new(200)
                            .insert_header("Link", link)
                            .insert_header("x-ratelimit-limit", "5000")
                            .insert_header("x-ratelimit-remaining", "4999")
                            .insert_header("x-ratelimit-reset", "0")
                            .set_body_json(json!([{"full_name": "owner/r"}])),
                    )
                    .mount(cli.gh.server())
                    .await;
                Mock::given(method("GET"))
                    .and(path(REPOS))
                    .and(query_param("page", "2"))
            } else {
                page.and(query_param_is_missing("page"))
            };
            let reset = Utc::now().timestamp() + 900;
            exhausted
                .respond_with(
                    ResponseTemplate::new(status)
                        .insert_header("x-ratelimit-limit", "4321")
                        .insert_header("x-ratelimit-remaining", "0")
                        .insert_header("x-ratelimit-reset", reset.to_string()),
                )
                .mount(cli.gh.server())
                .await;
            let expected: &[&str] = if status == 403 {
                &[REPOS, REPOS]
            } else {
                &[REPOS]
            };
            cli.once(0).await;
            cli.gets(expected).await;
            let first = cli.meta(TickOutcome::RateLimited);
            let quota = first.rate_limit.as_ref().unwrap();
            assert_eq!((quota.limit, quota.remaining), (Some(4321), 0));
            // The client translates the epoch to whole seconds remaining at response time.
            let elapsed = Utc::now().timestamp() - first.last_tick_started.unwrap().timestamp();
            assert!((reset - elapsed..=reset).contains(&quota.reset_at.timestamp()));
            assert_eq!(first.next_allowed_poll_at, Some(quota.reset_at));

            let second = cli
                .repeat_after_cadence(&first, TickOutcome::RateLimited)
                .await;
            assert_eq!(second.rate_limit, first.rate_limit);
            assert_eq!(second.next_allowed_poll_at, Some(quota.reset_at));
            cli.gets(expected).await;
        }
    }

    #[tokio::test]
    async fn scheduler_lock_blocks_until_released() {
        let cli = Cli::healthy().await;
        // A scheduler from another version must still exclude this process.
        let lock = fs::File::create_new(cli.dir.join("scheduler.lock")).unwrap();
        fs2::FileExt::lock_exclusive(&lock).unwrap();
        cli.once(0).await;
        cli.gets(&[]).await;
        for name in [
            "state_meta.json",
            "installation_uuid",
            "state.db",
            "review_queue.json",
            "review_state.json",
            "review_history.json",
            "review-claims",
            "runs",
        ] {
            assert!(
                !cli.dir.join(name).exists(),
                "contended tick created {name}"
            );
        }
        fs2::FileExt::unlock(&lock).unwrap();
        cli.once(0).await;
        cli.gets(&[REPOS]).await;
        cli.meta(TickOutcome::IdleEmpty);
    }

    #[tokio::test]
    async fn dry_run_preserves_an_eligible_review() {
        let pulls = "/repos/owner/r/pulls";
        let pr = "/repos/owner/r/pulls/7";
        for dry_run in [false, true] {
            let mut cli = Cli::new().await;
            cli.config["watched_repos"] = json!(["owner/r"]);
            cli.config["max_reviews_per_tick"] = json!(1);
            cli.config["dry_run"] = json!(dry_run);
            cli.gh.mount("GET", pulls, json!([])).await;
            cli.gh
                .mount_status("GET", pr, 404, json!({"message": "Not Found"}))
                .await;
            let store = ReviewStore::open(&cli.dir).unwrap();
            store
                .enqueue_review(&ReviewTarget {
                    repository: RepositoryId {
                        owner: "owner".into(),
                        repo: "r".into(),
                    },
                    pull_request: 7,
                    head_sha: "a".repeat(40),
                    base_sha: "b".repeat(40),
                    base_ref: "main".into(),
                    merge_base: "b".repeat(40),
                })
                .unwrap();
            let before = store.review_queue_snapshot().unwrap();
            let (key, entry) = before.entries.first_key_value().unwrap();
            assert_eq!(entry.phase, ReviewPhase::Queued);

            cli.once(0).await;
            let after = store.review_queue_snapshot().unwrap();
            if dry_run {
                cli.gets(&[]).await;
                cli.meta(TickOutcome::IdleEmpty);
                assert_eq!(after, before);
                assert!(!cli.dir.join("runs").exists());
                assert!(!cli.dir.join("review_history.json").exists());
                assert!(fs::read_dir(cli.dir.join("repos/worktrees"))
                    .unwrap()
                    .next()
                    .is_none());
            } else {
                cli.gets(&[pulls, pr]).await;
                cli.meta(TickOutcome::Processed);
                let skipped = &after.entries[key];
                assert_eq!(skipped.phase, ReviewPhase::Skipped);
                assert!(skipped
                    .last_error
                    .as_deref()
                    .unwrap()
                    .contains("pr_not_found"));
            }
            assert!(fs::read_dir(store.claims_dir()).unwrap().next().is_none());
            let db = rusqlite::Connection::open_with_flags(
                cli.dir.join("state.db"),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            let lease: Option<String> = db
                .query_row(
                    "SELECT state FROM leases WHERE issue_key = ?1",
                    [format!("repo:{key}")],
                    |row| row.get(0),
                )
                .optional()
                .unwrap();
            assert_eq!(lease.as_deref(), (!dry_run).then_some("released"));
        }
    }

    #[tokio::test]
    async fn discovery_500_records_failure_without_mutations() {
        let cli = Cli::new().await;
        cli.gh
            .mount_status("GET", REPOS, 500, json!({"message": "discovery failed"}))
            .await;
        cli.once(1).await;
        cli.gets(&[REPOS]).await;
        let meta = cli.meta(TickOutcome::Failed);
        assert!(meta.last_error.unwrap().contains("500"));
        assert_eq!(meta.last_http_status, None);
        assert!(!cli.dir.join("runs").exists());
    }

    #[tokio::test]
    async fn loop_sigterm_preserves_a_completed_tick_on_restart() {
        let cli = Cli::healthy().await;
        let mut child = cli.command().arg("--loop").spawn().unwrap();
        let ready = timeout(DEADLINE, async {
            loop {
                assert!(
                    child.try_wait().unwrap().is_none(),
                    "loop exited before readiness"
                );
                if let Ok(bytes) = fs::read(cli.dir.join("state_meta.json")) {
                    let meta: StateMeta = serde_json::from_slice(&bytes).unwrap();
                    if meta.last_tick_finished.is_some() {
                        assert_eq!(meta.last_outcome, Some(TickOutcome::IdleEmpty));
                        break meta;
                    }
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        let Ok(first) = ready else {
            child.kill().await.unwrap();
            panic!("loop did not complete a tick");
        };
        let identity = cli.dir.join("installation_uuid");
        let before = fs::read(&identity).unwrap();
        cli.gets(&[REPOS]).await;
        assert!(
            child.try_wait().unwrap().is_none(),
            "loop exited before SIGTERM"
        );
        assert!(LoopLock::try_acquire(&cli.dir).unwrap().is_none());
        kill(Pid::from_raw(child.id().unwrap() as i32), Signal::SIGTERM).unwrap();
        cli.wait(child, 0).await;
        assert!(LoopLock::try_acquire(&cli.dir).unwrap().is_some());
        cli.restart_within_cadence(&first).await;
        assert_eq!(fs::read(identity).unwrap(), before);
    }

    #[test]
    fn reject_unknown_and_removed_config_keys() {
        let dir = tempdir("run-config");
        let path = dir.join("config.yaml");
        let clean = json!({"state_dir": dir, "review": {}});
        fs::write(&path, clean.to_string()).unwrap();
        Config::load_from(&path).unwrap();
        for key in ["some_other_key", "executor_mode"] {
            let mut bad = clean.clone();
            bad[key] = json!("trusted_host");
            fs::write(&path, bad.to_string()).unwrap();
            let CaduceusError::Yaml(error) = Config::load_from(&path).unwrap_err() else {
                panic!("expected a YAML error for {key}");
            };
            assert!(
                error
                    .to_string()
                    .contains(&format!("unknown field `{key}`")),
                "{error}"
            );
        }
    }
}
