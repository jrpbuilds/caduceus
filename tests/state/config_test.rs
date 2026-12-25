//! These tests exercise the [`Config`] parsing pipeline described in
//! the contract: `RawConfig` deserialisation, the public validator
//! (`Config::from_raw`), and the deterministic test defaults. The
//! env-aware resolution chain is the responsibility of Task 1.3 —
//! end of the loader.

use caduceus::config::{
    expand_leading_tilde, is_valid_repo_slug, Config, LoadContext, RawConfig, RawEnv, ReviewEngine,
    DEFAULT_API_BASE, DEFAULT_LOG_KEEP_FILES, DEFAULT_LOG_MAX_BYTES,
    DEFAULT_MAX_REVIEWS_PER_TICK_MULTIPLIER, DEFAULT_WORKER_PARALLELISM, MAX_LOG_KEEP_FILES,
    MIN_LOG_MAX_BYTES,
};
#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::tempdir;

fn ctx_standalone() -> LoadContext {
    LoadContext {
        env: RawEnv::default(),
    }
}

// Defaults & test_defaults

#[test]
fn test_defaults_match_contract() {
    let root = tempdir("defaults");
    let cfg = Config::test_defaults(&root);
    assert_eq!(cfg.poll_interval_seconds, 120);
    assert_eq!(cfg.run_timeout_seconds, 3600);
    assert_eq!(cfg.http_timeout_seconds, 60);
    assert_eq!(cfg.git_timeout_seconds, 300);
    assert_eq!(cfg.transcript_max_bytes, 10 * 1024 * 1024);
    assert_eq!(cfg.run_retention_days, 30);
    assert_eq!(cfg.stale_run_hours, 1);
    assert_eq!(cfg.max_attempts_per_review, 3);
    assert_eq!(cfg.retry_backoff_seconds, 300);
    assert_eq!(cfg.api_base, DEFAULT_API_BASE);
    assert_eq!(cfg.state_dir, root.join("state"));
    assert_eq!(cfg.log_path, root.join("state").join("processor.log"));
    assert_eq!(cfg.log_max_bytes, DEFAULT_LOG_MAX_BYTES);
    assert_eq!(cfg.log_keep_files, DEFAULT_LOG_KEEP_FILES);
    assert_eq!(cfg.workdir_base, root.join("workdirs"));
    assert!(!cfg.dry_run);
    assert!(cfg.github_token.is_none());
    assert_eq!(cfg.state_backend, "json");
    assert_eq!(
        cfg.max_reviews_per_tick,
        DEFAULT_WORKER_PARALLELISM.saturating_mul(DEFAULT_MAX_REVIEWS_PER_TICK_MULTIPLIER)
    );
    assert!(cfg.review.is_none());
}

#[test]
fn raw_default_parses_minimal_plugin_derived_config() {
    // Minimal config: only the required keys.
    let yaml = r#"
        sandbox:
          image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
        "#;
    let raw: RawConfig = serde_yaml::from_str(yaml).expect("minimal yaml parses");
    let cfg = Config::from_raw(raw, &ctx_standalone()).expect("minimal config validates");
    // Every default is filled in by ``Config::from_raw``.
    assert_eq!(cfg.poll_interval_seconds, 120);
}

#[test]
fn every_default_is_independently_overridable() {
    let yaml = r#"
        poll_interval_seconds: 30
        run_timeout_seconds: 10
        http_timeout_seconds: 5
        git_timeout_seconds: 15
        transcript_max_bytes: 1024
        log_max_bytes: 4096
        log_keep_files: 2
        run_retention_days: 7
        stale_run_hours: 2
        max_attempts_per_review: 1
        retry_backoff_seconds: 60
        api_base: "https://ghes.example.com/api/v3"
        sandbox:
          image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
        dry_run: true
        watched_repos: ["acme/widgets"]
        "#;
    let raw: RawConfig = serde_yaml::from_str(yaml).expect("yaml parses");
    let cfg = Config::from_raw(raw, &ctx_standalone()).expect("config validates");
    assert_eq!(cfg.poll_interval_seconds, 30);
    assert_eq!(cfg.run_timeout_seconds, 10);
    assert_eq!(cfg.http_timeout_seconds, 5);
    assert_eq!(cfg.git_timeout_seconds, 15);
    assert_eq!(cfg.transcript_max_bytes, 1024);
    assert_eq!(cfg.log_max_bytes, 4096);
    assert_eq!(cfg.log_keep_files, 2);
    assert_eq!(cfg.run_retention_days, 7);
    assert_eq!(cfg.stale_run_hours, 2);
    assert_eq!(cfg.max_attempts_per_review, 1);
    assert_eq!(cfg.retry_backoff_seconds, 60);
    assert_eq!(cfg.api_base, "https://ghes.example.com/api/v3");
    assert!(cfg.dry_run);
    assert_eq!(cfg.watched_repos, vec!["acme/widgets".to_string()]);
}

#[test]
fn log_rotation_zero_bounds_are_unbounded_not_rejected() {
    let yaml = r#"
        log_max_bytes: 0
        log_keep_files: 0
        sandbox:
          image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
        "#;
    let raw: RawConfig = serde_yaml::from_str(yaml).expect("yaml parses");
    let cfg = Config::from_raw(raw, &ctx_standalone()).expect("0 disables rotation");
    assert_eq!(cfg.log_max_bytes, 0);
    assert_eq!(cfg.log_keep_files, 0);
}

#[test]
fn log_keep_files_at_cap_is_accepted() {
    let yaml = format!(
        "log_keep_files: {MAX_LOG_KEEP_FILES}\n\
         sandbox:
  image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n"
    );
    let raw: RawConfig = serde_yaml::from_str(&yaml).expect("yaml parses");
    let cfg = Config::from_raw(raw, &ctx_standalone()).expect("cap is valid");
    assert_eq!(cfg.log_keep_files, MAX_LOG_KEEP_FILES);
}

#[test]
fn log_keep_files_above_cap_is_rejected() {
    let yaml = format!(
        "log_keep_files: {}\n\
         sandbox:
  image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n",
        MAX_LOG_KEEP_FILES + 1
    );
    let raw: RawConfig = serde_yaml::from_str(&yaml).expect("yaml parses");
    let err = Config::from_raw(raw, &ctx_standalone()).expect_err("over-cap keep count");
    let msg = format!("{err:?}");
    assert!(msg.contains("log_keep_files"), "got: {msg}");
}

#[test]
fn log_max_bytes_below_floor_is_rejected() {
    // #472: a tiny positive log_max_bytes (e.g. 1) would make
    // nearly every record pay a rotation attempt on the writer
    // thread. 0 < value < MIN_LOG_MAX_BYTES is rejected at load;
    // 0 remains the documented disable.
    let yaml = format!(
        "log_max_bytes: {}\n\
         sandbox:
  image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n",
        MIN_LOG_MAX_BYTES - 1
    );
    let raw: RawConfig = serde_yaml::from_str(&yaml).expect("yaml parses");
    let err = Config::from_raw(raw, &ctx_standalone()).expect_err("below-floor log_max_bytes");
    let msg = format!("{err:?}");
    assert!(msg.contains("log_max_bytes"), "got: {msg}");
}

#[test]
fn log_max_bytes_at_floor_is_accepted() {
    let yaml = format!(
        "log_max_bytes: {MIN_LOG_MAX_BYTES}\n\
         sandbox:
  image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n"
    );
    let raw: RawConfig = serde_yaml::from_str(&yaml).expect("yaml parses");
    let cfg = Config::from_raw(raw, &ctx_standalone()).expect("floor value is valid");
    assert_eq!(cfg.log_max_bytes, MIN_LOG_MAX_BYTES);
}

#[test]
fn log_max_bytes_zero_still_disables_rotation() {
    let yaml = "log_max_bytes: 0\n\
        sandbox:
  image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n";
    let raw: RawConfig = serde_yaml::from_str(yaml).expect("yaml parses");
    let cfg = Config::from_raw(raw, &ctx_standalone()).expect("0 disables rotation");
    assert_eq!(cfg.log_max_bytes, 0);
}

// List replacement semantics

#[test]
fn explicit_lists_replace_defaults_not_append() {
    // Explicit lists replace defaults wholesale; none of these
    // lists has non-empty defaults to append to.
    let yaml = r#"
        comment_forbidden_strings: ["forbidden-A"]
        feedback_author_allowlist: ["alice"]
        watched_repos: ["acme/widgets"]
        sandbox:
          image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
        "#;
    let raw: RawConfig = serde_yaml::from_str(yaml).expect("yaml parses");
    let cfg = Config::from_raw(raw, &ctx_standalone()).expect("config validates");
    assert_eq!(
        cfg.comment_forbidden_strings,
        vec!["forbidden-A".to_string()]
    );
    assert_eq!(cfg.feedback_author_allowlist, vec!["alice".to_string()]);
    assert_eq!(cfg.watched_repos, vec!["acme/widgets".to_string()]);
}

// Leading-tilde expansion

#[test]
fn leading_tilde_expands_to_home_directory() {
    let home = tempdir("tilde-home").join("realhome");
    std::fs::create_dir_all(&home).unwrap();
    let prev = std::env::var_os("HOME");
    std::env::set_var("HOME", &home);
    let expanded = expand_leading_tilde(std::path::PathBuf::from("~/caduceus-state"));
    match prev {
        Some(v) => std::env::set_var("HOME", v),
        None => std::env::remove_var("HOME"),
    }
    assert!(expanded.starts_with(&home));
    assert!(expanded.ends_with("caduceus-state"));
}

#[test]
fn non_tilde_path_is_unchanged() {
    let path = std::path::PathBuf::from("/etc/caduceus");
    let expanded = expand_leading_tilde(path.clone());
    assert_eq!(expanded, path);
}

#[test]
fn embedded_tilde_is_not_expanded() {
    // Paths that contain a tilde not at the start must not be
    // shell-expanded — only a leading ``~`` triggers expansion
    // (CONTRACTS.md "Configuration").
    let path = std::path::PathBuf::from("/var/log/~caduceus");
    let expanded = expand_leading_tilde(path.clone());
    assert_eq!(expanded, path);
}

// Interpolation rejection in worker_command

// Empty / zero rejection

#[test]
fn empty_worker_command_in_standalone_install_is_rejected() {
    let yaml = r#"
        worker_command: []
        "#;
    let raw: RawConfig = serde_yaml::from_str(yaml).expect("yaml parses");
    let err = Config::from_raw(raw, &ctx_standalone()).expect_err("worker_command key must fail");
    let msg = format!("{err:?}");
    assert!(msg.contains("worker_command: removed —"), "got: {msg}");
}

#[test]
fn zero_durations_and_budgets_are_rejected() {
    let yaml = r#"
        poll_interval_seconds: 0
        run_timeout_seconds: 0
        http_timeout_seconds: 0
        git_timeout_seconds: 0
        transcript_max_bytes: 0
        run_retention_days: 0
        stale_run_hours: 0
        max_attempts_per_review: 0
        retry_backoff_seconds: 0
        sandbox:
          image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
        "#;
    let raw: RawConfig = serde_yaml::from_str(yaml).expect("yaml parses");
    let err = Config::from_raw(raw, &ctx_standalone()).expect_err("zero values must fail");
    let msg = format!("{err:?}");
    // Spot-check that every relevant field is mentioned.
    assert!(msg.contains("poll_interval_seconds"), "got: {msg}");
    assert!(msg.contains("run_timeout_seconds"), "got: {msg}");
    assert!(msg.contains("http_timeout_seconds"), "got: {msg}");
    assert!(msg.contains("git_timeout_seconds"), "got: {msg}");
    assert!(msg.contains("transcript_max_bytes"), "got: {msg}");
    assert!(msg.contains("run_retention_days"), "got: {msg}");
    assert!(msg.contains("stale_run_hours"), "got: {msg}");
    assert!(msg.contains("max_attempts_per_review"), "got: {msg}");
    assert!(msg.contains("retry_backoff_seconds"), "got: {msg}");
}

#[test]
fn empty_label_is_rejected() {
    let yaml = r#"
        ticket_label_code: ""
        sandbox:
          image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
        "#;
    let raw: RawConfig = serde_yaml::from_str(yaml).expect("yaml parses");
    let err = Config::from_raw(raw, &ctx_standalone()).expect_err("empty label must fail");
    let msg = format!("{err:?}");
    assert!(msg.contains("ticket_label_code: removed"), "got: {msg}");
}

// Regex compilation

#[test]
fn removed_comment_ignore_patterns_key_is_rejected_at_config_time() {
    let yaml = r#"
        comment_ignore_patterns: ["("]
        sandbox:
          image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
        "#;
    let raw: RawConfig = serde_yaml::from_str(yaml).expect("yaml parses");
    let err = Config::from_raw(raw, &ctx_standalone()).expect_err("removed key must fail");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("comment_ignore_patterns: removed"),
        "got: {msg}"
    );
}

// Repository slug validation

#[test]
fn valid_repo_slugs_pass() {
    for slug in [
        "acme/widgets",
        "owner-with-hyphens/repo.with-dots",
        "a/b",
        "Owner/Repo",
    ] {
        assert!(is_valid_repo_slug(slug), "expected valid: {slug}");
    }
}

#[test]
fn invalid_repo_slugs_fail() {
    for slug in [
        "",
        "no-slash",
        "owner/",
        "/repo",
        "owner/..",
        "-leading-hyphen/repo",
        "trailing-hyphen-/repo",
        "owner/this-has-a/slash",
    ] {
        assert!(!is_valid_repo_slug(slug), "expected invalid: {slug:?}");
    }
}

#[test]
fn duplicate_watched_repos_are_rejected_case_insensitively() {
    let yaml = r#"
        watched_repos: ["Acme/widgets", "acme/Widgets"]
        sandbox:
          image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
        "#;
    let raw: RawConfig = serde_yaml::from_str(yaml).expect("yaml parses");
    let err = Config::from_raw(raw, &ctx_standalone()).expect_err("duplicate repos must fail");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("duplicate") || msg.contains("Duplicate"),
        "got: {msg}"
    );
}

#[test]
fn invalid_watched_repo_slug_is_rejected() {
    let yaml = r#"
        watched_repos: ["owner with space/repo"]
        sandbox:
          image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
        "#;
    let raw: RawConfig = serde_yaml::from_str(yaml).expect("yaml parses");
    let err = Config::from_raw(raw, &ctx_standalone()).expect_err("invalid repo must fail");
    let msg = format!("{err:?}");
    assert!(msg.contains("not owner/repo"), "got: {msg}");
}

// Duplicate / equal labels

#[test]
fn state_backend_defaults_to_json() {
    let yaml = r#"
        sandbox:
          image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
        "#;
    let raw: RawConfig = serde_yaml::from_str(yaml).expect("yaml parses");
    let cfg = Config::from_raw(raw, &ctx_standalone()).expect("config validates");
    assert_eq!(cfg.state_backend, "json");
}

#[test]
fn state_backend_json_is_accepted() {
    let yaml = r#"
        state_backend: "json"
        sandbox:
          image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
        "#;
    let raw: RawConfig = serde_yaml::from_str(yaml).expect("yaml parses");
    let cfg = Config::from_raw(raw, &ctx_standalone()).expect("config validates");
    assert_eq!(cfg.state_backend, "json");
}

#[test]
fn state_backend_sqlite_is_accepted() {
    let yaml = r#"
        state_backend: "sqlite"
        sandbox:
          image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
        "#;
    let raw: RawConfig = serde_yaml::from_str(yaml).expect("yaml parses");
    let cfg = Config::from_raw(raw, &ctx_standalone()).expect("config validates");
    assert_eq!(cfg.state_backend, "sqlite");
}

#[test]
fn state_backend_invalid_value_is_rejected() {
    let yaml = r#"
        state_backend: "unsupported"
        sandbox:
          image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
        "#;
    let raw: RawConfig = serde_yaml::from_str(yaml).expect("yaml parses");
    let err = Config::from_raw(raw, &ctx_standalone()).expect_err("invalid backend must fail");
    let msg = format!("{err:?}");
    assert!(msg.contains("state_backend"), "got: {msg}");
    assert!(msg.contains("json") && msg.contains("sqlite"), "got: {msg}");
}

// Legacy key removal

// Legacy `ticket_label_investigation` key removed.
// A config carrying it now fails at PARSE time with serde's generic
// unknown-field error — no special-casing, no guided message.

#[test]
fn removed_investigation_key_fails_at_parse_as_unknown_field() {
    let yaml = r#"
        ticket_label_code: "autofix"
        ticket_label_investigation: "auto-fix"
        sandbox:
          image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
        "#;
    let err = serde_yaml::from_str::<RawConfig>(yaml)
        .expect_err("the removed key must fail at parse time");
    let msg = format!("{err}");
    assert!(
        msg.contains("unknown field"),
        "expected serde unknown-field error, got: {msg}"
    );
    assert!(
        msg.contains("ticket_label_investigation"),
        "error must name the unknown field: {msg}"
    );
}

// Deny unknown fields

#[test]
fn unknown_yaml_field_is_rejected() {
    let yaml = r#"
        poll_interval_seconds: 60
        sandbox:
          image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
        not_a_real_field: 123
        "#;
    let result: Result<RawConfig, _> = serde_yaml::from_str(yaml);
    assert!(
        result.is_err(),
        "deny_unknown_fields must reject unknown keys"
    );
}

// Worker env allowlist validation

// Secure-path semantics

#[test]
fn state_dir_must_not_be_a_symlink() {
    let root = tempdir("symlinked-state");
    let target = root.join("real-state");
    std::fs::create_dir_all(&target).unwrap();
    let symlink = root.join("linked-state");
    std::os::unix::fs::symlink(&target, &symlink).unwrap();
    let yaml = format!(
        r#"
        state_dir: "{}"
        sandbox:
          image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
        "#,
        symlink.display()
    );
    let raw: RawConfig = serde_yaml::from_str(&yaml).expect("yaml parses");
    let err = Config::from_raw(raw, &ctx_standalone()).expect_err("symlinked state dir must fail");
    let msg = format!("{err:?}");
    assert!(msg.contains("must not be a symlink"), "got: {msg}");
}

#[test]
fn state_dir_must_not_be_a_file() {
    let root = tempdir("state-is-file");
    let file = root.join("not-a-dir");
    std::fs::write(&file, "x").unwrap();
    let yaml = format!(
        r#"
        state_dir: "{}"
        sandbox:
          image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
        "#,
        file.display()
    );
    let raw: RawConfig = serde_yaml::from_str(&yaml).expect("yaml parses");
    let err = Config::from_raw(raw, &ctx_standalone()).expect_err("file-as-state-dir must fail");
    let msg = format!("{err:?}");
    assert!(msg.contains("not a directory"), "got: {msg}");
}

#[test]
fn state_dir_must_not_be_empty() {
    let yaml = r#"
        state_dir: ""
        sandbox:
          image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
        "#;
    let raw: RawConfig = serde_yaml::from_str(yaml).expect("yaml parses");
    let err = Config::from_raw(raw, &ctx_standalone()).expect_err("empty state dir must fail");
    let msg = format!("{err:?}");
    assert!(msg.contains("must not be empty"), "got: {msg}");
}

#[test]
fn existing_state_dir_is_accepted_when_directory() {
    let root = tempdir("ok-state");
    let state = root.join("state");
    std::fs::create_dir_all(&state).unwrap();
    let yaml = format!(
        r#"
        state_dir: "{}"
        sandbox:
          image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
        "#,
        state.display()
    );
    let raw: RawConfig = serde_yaml::from_str(&yaml).expect("yaml parses");
    Config::from_raw(raw, &ctx_standalone()).expect("real directory must be accepted");
}

#[test]
fn missing_state_dir_path_is_accepted() {
    let root = tempdir("missing-state");
    let yaml = format!(
        r#"
        state_dir: "{}/state-not-yet"
        sandbox:
          image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
        "#,
        root.display()
    );
    let raw: RawConfig = serde_yaml::from_str(&yaml).expect("yaml parses");
    Config::from_raw(raw, &ctx_standalone())
        .expect("missing state dir is fine — daemon creates it later");
}

// Standalone missing-worker error

// Test helpers
// api_base allowlist integration tests

#[test]
fn api_base_accepts_github_com_saas() {
    let yaml = r#"
        api_base: "https://api.github.com"
        sandbox:
          image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
        "#;
    let raw: RawConfig = serde_yaml::from_str(yaml).expect("yaml parses");
    Config::from_raw(raw, &ctx_standalone()).expect("https://api.github.com must be accepted");
}

#[test]
fn api_base_accepts_ghes_path() {
    let yaml = r#"
        api_base: "https://ghes.example.com/api/v3"
        sandbox:
          image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
        "#;
    let raw: RawConfig = serde_yaml::from_str(yaml).expect("yaml parses");
    Config::from_raw(raw, &ctx_standalone()).expect("GHES api_base must be accepted");
}

#[test]
fn api_base_rejects_http_scheme() {
    let yaml = r#"
        api_base: "http://api.github.com"
        sandbox:
          image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
        "#;
    let raw: RawConfig = serde_yaml::from_str(yaml).expect("yaml parses");
    let err = Config::from_raw(raw, &ctx_standalone()).expect_err("http scheme must be rejected");
    let msg = format!("{err:?}");
    assert!(msg.contains("scheme must be https"), "got: {msg}");
}

#[test]
fn api_base_rejects_bitbucket_host() {
    let yaml = r#"
        api_base: "https://bitbucket.example.com"
        sandbox:
          image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
        "#;
    let raw: RawConfig = serde_yaml::from_str(yaml).expect("yaml parses");
    let err = Config::from_raw(raw, &ctx_standalone()).expect_err("bitbucket must be rejected");
    let msg = format!("{err:?}");
    assert!(msg.contains("path must be /api/v3"), "got: {msg}");
}

// discovery_max_pages integration tests

#[test]
fn discovery_max_pages_is_set_from_raw() {
    let yaml = r#"
        discovery_max_pages: 7
        sandbox:
          image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
        "#;
    let raw: RawConfig = serde_yaml::from_str(yaml).expect("yaml parses");
    let cfg = Config::from_raw(raw, &ctx_standalone()).expect("config validates");
    assert_eq!(cfg.discovery_max_pages, 7);
}

#[test]
fn discovery_max_pages_defaults_to_20() {
    let yaml = r#"
        sandbox:
          image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
        "#;
    let raw: RawConfig = serde_yaml::from_str(yaml).expect("yaml parses");
    let cfg = Config::from_raw(raw, &ctx_standalone()).expect("config validates");
    assert_eq!(cfg.discovery_max_pages, 20);
}

#[test]
fn discovery_max_pages_zero_rejected() {
    let yaml = r#"
        discovery_max_pages: 0
        sandbox:
          image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
        "#;
    let raw: RawConfig = serde_yaml::from_str(yaml).expect("yaml parses");
    let err = Config::from_raw(raw, &ctx_standalone()).expect_err("0 must be rejected");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("discovery_max_pages must be > 0"),
        "got: {msg}"
    );
}

#[test]
fn github_app_block_resolves() {
    let yaml = r#"github_app:
  app_id: 1234567
  private_key_env: CADUCEUS_GITHUB_APP_PRIVATE_KEY
  installation_id: 194573525
sandbox:
  image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
"#;
    let raw: RawConfig = serde_yaml::from_str(yaml).expect("yaml parses");
    let cfg = Config::from_raw(raw, &ctx_standalone()).expect("github_app block validates");
    let app = cfg.github_app.expect("resolved github_app config");
    assert_eq!(app.app_id, 1234567);
    assert_eq!(app.private_key_path, None);
    assert_eq!(
        app.private_key_env.as_deref(),
        Some("CADUCEUS_GITHUB_APP_PRIVATE_KEY")
    );
    assert_eq!(app.installation_id, Some(194573525));
}

#[test]
fn github_app_missing_app_id_is_rejected() {
    let yaml = r#"github_app:
  private_key_env: CADUCEUS_GITHUB_APP_PRIVATE_KEY
sandbox:
  image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
"#;
    let raw: RawConfig = serde_yaml::from_str(yaml).expect("yaml parses");
    let err = Config::from_raw(raw, &ctx_standalone()).expect_err("missing app_id must fail");
    assert!(err.to_string().contains("github_app.app_id"), "got: {err}");
}

#[test]
fn github_app_zero_app_id_is_rejected() {
    let yaml = r#"github_app:
  app_id: 0
  private_key_path: /tmp/key.pem
sandbox:
  image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
"#;
    let raw: RawConfig = serde_yaml::from_str(yaml).expect("yaml parses");
    let err = Config::from_raw(raw, &ctx_standalone()).expect_err("zero app_id must fail");
    assert!(err.to_string().contains("github_app.app_id"), "got: {err}");
}

#[test]
fn github_app_both_key_sources_are_rejected() {
    let yaml = r#"github_app:
  app_id: 1234567
  private_key_path: /tmp/key.pem
  private_key_env: CADUCEUS_GITHUB_APP_PRIVATE_KEY
sandbox:
  image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
"#;
    let raw: RawConfig = serde_yaml::from_str(yaml).expect("yaml parses");
    let err = Config::from_raw(raw, &ctx_standalone()).expect_err("both key sources must fail");
    assert!(err.to_string().contains("exactly one of"), "got: {err}");
}

#[test]
fn github_app_no_key_source_is_rejected() {
    let yaml = r#"github_app:
  app_id: 1234567
sandbox:
  image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
"#;
    let raw: RawConfig = serde_yaml::from_str(yaml).expect("yaml parses");
    let err = Config::from_raw(raw, &ctx_standalone()).expect_err("missing key source must fail");
    assert!(err.to_string().contains("exactly one of"), "got: {err}");
}

#[test]
fn github_app_invalid_env_name_is_rejected() {
    let yaml = r#"github_app:
  app_id: 1234567
  private_key_env: 1BAD-NAME
sandbox:
  image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
"#;
    let raw: RawConfig = serde_yaml::from_str(yaml).expect("yaml parses");
    let err = Config::from_raw(raw, &ctx_standalone()).expect_err("invalid env name must fail");
    assert!(err.to_string().contains("private_key_env"), "got: {err}");
}

#[test]
fn github_app_zero_installation_is_rejected() {
    let yaml = r#"github_app:
  app_id: 1234567
  private_key_path: /tmp/key.pem
  installation_id: 0
sandbox:
  image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
"#;
    let raw: RawConfig = serde_yaml::from_str(yaml).expect("yaml parses");
    let err = Config::from_raw(raw, &ctx_standalone()).expect_err("zero installation_id must fail");
    assert!(err.to_string().contains("installation_id"), "got: {err}");
}

#[test]
fn github_app_unknown_field_is_rejected() {
    let yaml = r#"github_app:
  app_id: 1234567
  private_key_env: CADUCEUS_GITHUB_APP_PRIVATE_KEY
  bogus_field: 1
sandbox:
  image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
"#;
    let err = serde_yaml::from_str::<RawConfig>(yaml)
        .expect_err("unknown github_app field must fail to parse");
    assert!(err.to_string().contains("bogus_field"), "got: {err}");
}

#[test]
fn github_app_key_env_in_sandbox_pass_env_is_rejected() {
    // A non-conventional key env name is not in the static deny
    // lists; passing it through sandbox.pass_env must still be
    // rejected because the configured name is the App private key.
    let yaml = r#"github_app:
  app_id: 1234567
  private_key_env: MY_APP_PEM
sandbox:
  image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
  pass_env: ["MY_APP_PEM"]
"#;
    let raw: RawConfig = serde_yaml::from_str(yaml).expect("yaml parses");
    let err = Config::from_raw(raw, &ctx_standalone())
        .expect_err("worker-visible private_key_env must fail");
    assert!(
        err.to_string().contains("denied from worker environments"),
        "got: {err}"
    );
}

#[test]
fn shipped_packaging_skeleton_loads_through_strict_pipeline() {
    // packaging/config.yaml is installed verbatim to
    // /etc/caduceus/config.yaml; it must survive the strict loader
    // (RawConfig deny_unknown_fields + Config::from_raw validation)
    // exactly as shipped, or a packaged install fails at first start.
    let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("packaging/config.yaml");
    let text =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    let raw: RawConfig =
        serde_yaml::from_str(&text).expect("packaging skeleton parses as RawConfig");
    let cfg = Config::from_raw(raw, &ctx_standalone())
        .expect("packaging skeleton validates through from_raw");
    assert_eq!(cfg.poll_interval_seconds, 120);
    assert_eq!(cfg.state_dir, std::path::PathBuf::from("/var/lib/caduceus"));
    assert!(
        cfg.sandbox.is_none(),
        "packaged skeleton defaults to the in-process engine, which needs no sandbox block"
    );
    let review = cfg
        .review
        .expect("packaged skeleton carries a review block");
    assert_eq!(review.engine, ReviewEngine::InProcess);
}

// Test helpers
