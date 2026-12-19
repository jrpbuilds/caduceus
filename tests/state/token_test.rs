//! These tests exercise the documented hierarchy:
//!
//! 1. Explicit `Config::github_token` (already-resolved store)
//! 2. `$CADUCEUS_GITHUB_TOKEN`
//! 3. `$GITHUB_TOKEN`
//! 4. `gh auth token` subprocess output
//!
//! All env-mutating tests are wrapped in [`serial_test::serial`] so
//! parallel test threads never observe each other's env vars. The
//! tests use a stub [`TokenEnv`] and a stub [`GhRunner`] so the real
//! process environment is never touched except by the env-scoping
//! helper (which restores every variable it touched).

use caduceus::config::{
    resolve_auth_plan, AuthResolution, Config, GhRunner, GhRunnerOutput, GitHubAppConfig, OsEnv,
    ResolvedToken, TokenEnv, TokenSource,
};
use caduceus::error::CaduceusError;
use serial_test::serial;
#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::tempdir;
use std::collections::HashMap;
use std::sync::Mutex;

// Global env-scoping guard. Only one scoped-env test runs at a time,
// and each scoped block records every variable it touched so they can
// be restored exactly.
static ENV_LOCK: Mutex<()> = Mutex::new(());

// Test fixtures

#[derive(Default)]
struct MapEnv {
    map: HashMap<String, String>,
}

impl MapEnv {
    fn with(pairs: &[(&str, &str)]) -> Self {
        let mut env = Self::default();
        for (k, v) in pairs {
            env.map.insert((*k).to_string(), (*v).to_string());
        }
        env
    }
}

impl TokenEnv for MapEnv {
    fn get(&self, name: &str) -> Option<String> {
        self.map
            .get(name)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    }
}

struct StubGh {
    output: Result<GhRunnerOutput, ()>,
}

impl GhRunner for StubGh {
    fn run(&self) -> Result<GhRunnerOutput, CaduceusError> {
        match &self.output {
            Ok(out) => Ok(out.clone()),
            Err(()) => Err(CaduceusError::TokenResolution(
                "`gh` executable not found in PATH".to_string(),
            )),
        }
    }
}

/// Scope an environment-mutating test. Records every variable it
/// touches so they can be restored to their previous values (or
/// removed if they were absent before).
fn scoped_env<F, R>(f: F) -> R
where
    F: FnOnce() -> R,
{
    let _guard = ENV_LOCK.lock().expect("env lock poisoned");
    let previous: Vec<(String, Option<std::ffi::OsString>)> = [
        "CADUCEUS_GITHUB_TOKEN",
        "GITHUB_TOKEN",
        "PATH",
        "HOME",
        "USER",
        "XDG_CONFIG_HOME",
    ]
    .into_iter()
    .map(|name| {
        let prior = std::env::var_os(name);
        std::env::remove_var(name);
        (name.to_string(), prior)
    })
    .collect();
    let result = f();
    for (name, prior) in previous.into_iter().rev() {
        match prior {
            Some(value) => std::env::set_var(&name, value),
            None => std::env::remove_var(&name),
        }
    }
    result
}

// Hierarchy precedence

#[test]
#[serial]
fn explicit_config_field_wins_over_env_vars_and_gh() {
    let cfg = Config {
        github_token: Some("explicit-token".to_string()),
        ..Config::test_defaults(&tempdir("token"))
    };
    let env = MapEnv::with(&[
        ("CADUCEUS_GITHUB_TOKEN", "env-cad"),
        ("GITHUB_TOKEN", "env-gh"),
    ]);
    let runner = StubGh {
        output: Ok(GhRunnerOutput {
            exit_status: 0,
            stdout: "gh-token".to_string(),
            stderr: String::new(),
        }),
    };
    let resolved = resolve(cfg, &env, &runner);
    assert_eq!(resolved.token, "explicit-token");
    assert_eq!(resolved.source, TokenSource::ExplicitConfig);
}

#[test]
#[serial]
fn caduceus_env_wins_over_github_env_and_gh() {
    let cfg = Config {
        github_token: None,
        ..Config::test_defaults(&tempdir("token"))
    };
    let env = MapEnv::with(&[
        ("CADUCEUS_GITHUB_TOKEN", "env-cad"),
        ("GITHUB_TOKEN", "env-gh"),
    ]);
    let runner = StubGh {
        output: Ok(GhRunnerOutput {
            exit_status: 0,
            stdout: "gh-token".to_string(),
            stderr: String::new(),
        }),
    };
    let resolved = resolve(cfg, &env, &runner);
    assert_eq!(resolved.token, "env-cad");
    assert_eq!(resolved.source, TokenSource::CaduceusEnv);
}

#[test]
#[serial]
fn github_env_wins_over_gh_when_caduceus_env_unset() {
    let cfg = Config {
        github_token: None,
        ..Config::test_defaults(&tempdir("token"))
    };
    let env = MapEnv::with(&[("GITHUB_TOKEN", "env-gh")]);
    let runner = StubGh {
        output: Ok(GhRunnerOutput {
            exit_status: 0,
            stdout: "gh-token".to_string(),
            stderr: String::new(),
        }),
    };
    let resolved = resolve(cfg, &env, &runner);
    assert_eq!(resolved.token, "env-gh");
    assert_eq!(resolved.source, TokenSource::GithubEnv);
}

#[test]
#[serial]
fn gh_cli_used_when_no_config_or_env_set() {
    let cfg = Config {
        github_token: None,
        ..Config::test_defaults(&tempdir("token"))
    };
    let env = MapEnv::default();
    let runner = StubGh {
        output: Ok(GhRunnerOutput {
            exit_status: 0,
            stdout: "gh-token".to_string(),
            stderr: String::new(),
        }),
    };
    let resolved = resolve(cfg, &env, &runner);
    assert_eq!(resolved.token, "gh-token");
    assert_eq!(resolved.source, TokenSource::GhCli);
}

#[test]
#[serial]
fn fallback_chain_skips_blank_levels() {
    // Empty preset field, blank env vars, then a working gh. We
    // confirm that empty env vars do not block the chain.
    let cfg = Config {
        github_token: Some(String::new()),
        ..Config::test_defaults(&tempdir("token"))
    };
    let env = MapEnv::with(&[("CADUCEUS_GITHUB_TOKEN", "   "), ("GITHUB_TOKEN", "")]);
    let runner = StubGh {
        output: Ok(GhRunnerOutput {
            exit_status: 0,
            stdout: "real-token".to_string(),
            stderr: String::new(),
        }),
    };
    let resolved = resolve(cfg, &env, &runner);
    assert_eq!(resolved.token, "real-token");
    assert_eq!(resolved.source, TokenSource::GhCli);
}

#[test]
#[serial]
fn whitespace_only_preset_field_is_treated_as_unset() {
    let cfg = Config {
        github_token: Some("   ".to_string()),
        ..Config::test_defaults(&tempdir("token"))
    };
    let env = MapEnv::default();
    let runner = StubGh { output: Err(()) };
    let err = resolve_or_err(cfg, &env, &runner);
    let msg = format!("{err:?}");
    assert!(
        msg.contains("`gh` executable not found") || msg.contains("`gh auth token`"),
        "got: {msg}"
    );
}

// gh CLI failure modes

#[test]
#[serial]
fn missing_gh_is_a_token_resolution_error() {
    let cfg = Config {
        github_token: None,
        ..Config::test_defaults(&tempdir("token"))
    };
    let env = MapEnv::default();
    let runner = StubGh { output: Err(()) };
    let err = resolve_or_err(cfg, &env, &runner);
    let msg = format!("{err:?}");
    assert!(msg.contains("`gh` executable not found"), "got: {msg}");
}

#[test]
#[serial]
fn gh_exit_nonzero_surfaces_exit_code_but_not_stderr() {
    let cfg = Config {
        github_token: None,
        ..Config::test_defaults(&tempdir("token"))
    };
    let env = MapEnv::default();
    let runner = StubGh {
        output: Ok(GhRunnerOutput {
            exit_status: 42,
            stdout: String::new(),
            stderr: "secret-leak-ghp_xyz".to_string(),
        }),
    };
    let err = resolve_or_err(cfg, &env, &runner);
    let msg = format!("{err:?}");
    assert!(msg.contains("exited 42"), "got: {msg}");
    // stderr is intentionally NOT in the error message.
    assert!(!msg.contains("secret-leak"), "stderr leaked: {msg}");
    assert!(!msg.contains("ghp_xyz"), "token leaked: {msg}");
}

#[test]
#[serial]
fn gh_empty_output_is_failure() {
    let cfg = Config {
        github_token: None,
        ..Config::test_defaults(&tempdir("token"))
    };
    let env = MapEnv::default();
    let runner = StubGh {
        output: Ok(GhRunnerOutput {
            exit_status: 0,
            stdout: "   \n  ".to_string(),
            stderr: String::new(),
        }),
    };
    let err = resolve_or_err(cfg, &env, &runner);
    let msg = format!("{err:?}");
    assert!(msg.contains("returned no usable token"), "got: {msg}");
}

#[test]
#[serial]
fn error_text_never_includes_token_value() {
    // Force every level that the resolver inspects to be blank so
    // the chain falls through to a failing ``gh`` invocation. The
    // runner's stdout and stderr carry token-shaped strings; the
    // error message must surface only the exit code, not the value.
    let cfg = Config {
        github_token: None,
        ..Config::test_defaults(&tempdir("token"))
    };
    let env = MapEnv::with(&[("CADUCEUS_GITHUB_TOKEN", ""), ("GITHUB_TOKEN", "")]);
    let runner = StubGh {
        output: Ok(GhRunnerOutput {
            exit_status: 1,
            stdout: "ghp_SHOULDNOTLEAK_STDOUT".to_string(),
            stderr: "ghp_SHOULDNOTLEAK_STDERR".to_string(),
        }),
    };
    let err = resolve_or_err(cfg, &env, &runner);
    let msg = format!("{err:?}");
    for needle in ["SHOULDNOTLEAK_STDOUT", "SHOULDNOTLEAK_STDERR"] {
        assert!(
            !msg.contains(needle),
            "token leaked into error ({needle}): {msg}"
        );
    }
}

// OsEnv reads from the process environment

#[test]
#[serial]
fn os_env_reads_caduceus_env_var_when_present() {
    scoped_env(|| {
        std::env::set_var("CADUCEUS_GITHUB_TOKEN", "from-process-env");
        let env = OsEnv;
        let value = env.get("CADUCEUS_GITHUB_TOKEN");
        assert_eq!(value.as_deref(), Some("from-process-env"));
    });
}

#[test]
#[serial]
fn os_env_returns_none_for_unset_var() {
    scoped_env(|| {
        let env = OsEnv;
        assert!(env.get("CADUCEUS_GITHUB_TOKEN").is_none());
        assert!(env.get("GITHUB_TOKEN").is_none());
    });
}

#[test]
#[serial]
fn os_env_treats_whitespace_only_as_unset() {
    scoped_env(|| {
        std::env::set_var("CADUCEUS_GITHUB_TOKEN", "   ");
        let env = OsEnv;
        assert!(env.get("CADUCEUS_GITHUB_TOKEN").is_none());
    });
}

#[test]
#[serial]
fn os_env_treats_empty_string_as_unset() {
    scoped_env(|| {
        std::env::set_var("GITHUB_TOKEN", "");
        let env = OsEnv;
        assert!(env.get("GITHUB_TOKEN").is_none());
    });
}

#[test]
#[serial]
fn os_env_trims_surrounding_whitespace() {
    scoped_env(|| {
        std::env::set_var("CADUCEUS_GITHUB_TOKEN", "  ghp_abc  ");
        let env = OsEnv;
        assert_eq!(env.get("CADUCEUS_GITHUB_TOKEN").as_deref(), Some("ghp_abc"));
    });
}

// Real runner shell-out (smoke test)

#[test]
#[serial]
fn real_runner_surfaces_spawn_errors_without_leaking_command_args() {
    // Point PATH at an empty directory so ``which::which("gh")`` fails.
    scoped_env(|| {
        let empty = tempdir("token").join("empty-bin");
        std::fs::create_dir_all(&empty).unwrap();
        std::env::set_var("PATH", &empty);
        let runner = caduceus::config::RealGhRunner;
        let err = runner.run().expect_err("gh should not be on PATH");
        let msg = format!("{err:?}");
        assert!(msg.contains("`gh` executable not found"), "got: {msg}");
    });
}

// Helpers

fn resolve(cfg: Config, env: &dyn TokenEnv, runner: &dyn GhRunner) -> ResolvedToken {
    caduceus::config::resolve_token_chain(&cfg, env, runner).expect("token resolves")
}

fn resolve_or_err(cfg: Config, env: &dyn TokenEnv, runner: &dyn GhRunner) -> CaduceusError {
    match caduceus::config::resolve_token_chain(&cfg, env, runner) {
        Ok(token) => panic!("expected error, got token {token:?}"),
        Err(err) => err,
    }
}

#[test]
fn token_source_names_are_stable_snake_case() {
    // #547: the log-facing source names are a stable contract
    // (github_token_resolved events carry exactly these).
    assert_eq!(TokenSource::ExplicitConfig.as_str(), "explicit_config");
    assert_eq!(TokenSource::CaduceusEnv.as_str(), "caduceus_env");
    assert_eq!(TokenSource::GithubEnv.as_str(), "github_env");
    assert_eq!(TokenSource::GhCli.as_str(), "gh_cli");
}

#[test]
#[serial]
fn resolve_github_token_logs_source_without_value() {
    // #547: the resolve_github_token choke point logs the
    // resolution event naming only the source rung — never
    // the token value.
    let root = tempdir("token-log-source");
    let capture = root.join("events.log");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&capture)
        .expect("open capture file");
    let subscriber = caduceus::logging::build_test_subscriber(std::sync::Mutex::new(file));
    let mut cfg = Config::test_defaults(&root);
    cfg.github_token = None;
    let env = MapEnv::with(&[("CADUCEUS_GITHUB_TOKEN", "sk-p5-secret-value")]);
    let resolved = {
        let _guard = tracing::subscriber::set_default(subscriber);
        tracing::callsite::rebuild_interest_cache();
        cfg.resolve_github_token(&env).expect("env token resolves")
    };
    tracing::callsite::rebuild_interest_cache();
    assert_eq!(resolved.source, TokenSource::CaduceusEnv);
    let body = std::fs::read_to_string(&capture).expect("read capture");
    assert!(
        body.contains("github_token_resolved"),
        "resolution event must be logged"
    );
    assert!(
        body.contains("caduceus_env"),
        "log must name the source rung"
    );
    assert!(
        !body.contains("sk-p5-secret-value"),
        "log must never contain the token value"
    );
}

#[test]
fn auth_plan_prefers_github_app_over_static_chain() {
    let root = tempdir("auth-plan-app");
    let mut cfg = Config::test_defaults(&root);
    // Static credentials are also present; the App block must win.
    cfg.github_app = Some(GitHubAppConfig {
        app_id: 1234567,
        private_key_path: None,
        private_key_env: Some("CADUCEUS_GITHUB_APP_PRIVATE_KEY".to_string()),
        installation_id: Some(194573525),
    });
    // PEM loading does not parse the key (that is the provider's
    // job in slice 2), so a sentinel body suffices — and keeps
    // PEM-shaped strings out of the tree.
    let env = MapEnv::with(&[
        ("CADUCEUS_GITHUB_TOKEN", "static-token-value"),
        (
            "CADUCEUS_GITHUB_APP_PRIVATE_KEY",
            "fake-pem-body-not-a-real-key",
        ),
    ]);
    let gh = StubGh { output: Err(()) };
    let plan = resolve_auth_plan(&cfg, &env, &gh).expect("app plan resolves");
    let rendered = format!("{plan:?}");
    assert!(
        !rendered.contains("fake-pem-body"),
        "AuthResolution Debug must redact the PEM: {rendered}"
    );
    match plan {
        AuthResolution::App {
            config,
            private_key_pem,
        } => {
            assert_eq!(config.app_id, 1234567);
            assert_eq!(config.installation_id, Some(194573525));
            assert_eq!(private_key_pem, "fake-pem-body-not-a-real-key");
        }
        AuthResolution::Static(_) => panic!("expected App plan"),
    }
}

#[test]
fn auth_plan_without_block_uses_static_chain() {
    let root = tempdir("auth-plan-static");
    let cfg = Config::test_defaults(&root);
    let env = MapEnv::with(&[("CADUCEUS_GITHUB_TOKEN", "static-token-value")]);
    let gh = StubGh { output: Err(()) };
    let plan = resolve_auth_plan(&cfg, &env, &gh).expect("static plan resolves");
    let rendered = format!("{plan:?}");
    assert!(
        !rendered.contains("static-token-value"),
        "AuthResolution Debug must redact the static token: {rendered}"
    );
    match plan {
        AuthResolution::Static(resolved) => {
            assert_eq!(resolved.source, TokenSource::CaduceusEnv);
            assert_eq!(resolved.token, "static-token-value");
        }
        AuthResolution::App { .. } => panic!("expected Static plan"),
    }
}

#[test]
fn github_app_pem_loads_from_path() {
    let root = tempdir("app-pem-path");
    let key_path = root.join("key.pem");
    std::fs::write(&key_path, "from-path-key-text\n").expect("write key fixture");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600))
            .expect("chmod key fixture to 0600");
    }
    let cfg = GitHubAppConfig {
        app_id: 7,
        private_key_path: Some(key_path),
        private_key_env: None,
        installation_id: None,
    };
    let pem = cfg
        .load_private_key_pem(&MapEnv::with(&[]))
        .expect("pem loads from path");
    assert!(pem.contains("from-path"));
}

#[test]
fn github_app_pem_missing_env_names_var_not_value() {
    let cfg = GitHubAppConfig {
        app_id: 7,
        private_key_path: None,
        private_key_env: Some("CADUCEUS_GITHUB_APP_PRIVATE_KEY".to_string()),
        installation_id: None,
    };
    let err = cfg
        .load_private_key_pem(&MapEnv::with(&[]))
        .expect_err("unset env var must fail");
    assert!(
        err.to_string().contains("CADUCEUS_GITHUB_APP_PRIVATE_KEY"),
        "got: {err}"
    );
}

#[test]
fn auth_plan_app_pem_failure_never_falls_back_to_static() {
    // The advertised guarantee: with a github_app block present, a
    // PEM load failure is a hard error even when static credentials
    // are available at every rung of the chain.
    let root = tempdir("auth-plan-no-fallback");
    let mut cfg = Config::test_defaults(&root);
    cfg.github_token = Some("static-token-value".to_string());
    cfg.github_app = Some(GitHubAppConfig {
        app_id: 1234567,
        private_key_path: None,
        private_key_env: Some("CADUCEUS_GITHUB_APP_PRIVATE_KEY".to_string()),
        installation_id: None,
    });
    let env = MapEnv::with(&[("CADUCEUS_GITHUB_TOKEN", "env-token-value")]);
    let gh = StubGh {
        output: Ok(GhRunnerOutput {
            exit_status: 0,
            stdout: "gh-token-value".to_string(),
            stderr: String::new(),
        }),
    };
    let err = resolve_auth_plan(&cfg, &env, &gh)
        .expect_err("PEM failure must not fall back to the static chain");
    assert!(
        err.to_string().contains("CADUCEUS_GITHUB_APP_PRIVATE_KEY"),
        "got: {err}"
    );
}

#[test]
fn github_app_pem_unreadable_and_empty_path_error() {
    let root = tempdir("app-pem-path-errors");
    let missing = GitHubAppConfig {
        app_id: 7,
        private_key_path: Some(root.join("does-not-exist.pem")),
        private_key_env: None,
        installation_id: None,
    };
    let err = missing
        .load_private_key_pem(&MapEnv::with(&[]))
        .expect_err("unreadable path must fail");
    assert!(err.to_string().contains("read failed"), "got: {err}");

    let empty_path = root.join("empty.pem");
    std::fs::write(&empty_path, "  \n").expect("write empty fixture");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&empty_path, std::fs::Permissions::from_mode(0o600))
            .expect("chmod key fixture to 0600");
    }
    let empty = GitHubAppConfig {
        app_id: 7,
        private_key_path: Some(empty_path),
        private_key_env: None,
        installation_id: None,
    };
    let err = empty
        .load_private_key_pem(&MapEnv::with(&[]))
        .expect_err("empty key file must fail");
    assert!(err.to_string().contains("empty"), "got: {err}");
}

#[cfg(unix)]
fn app_config_for_key_path(path: &std::path::Path) -> GitHubAppConfig {
    GitHubAppConfig {
        app_id: 7,
        private_key_path: Some(path.to_path_buf()),
        private_key_env: None,
        installation_id: None,
    }
}

#[cfg(unix)]
fn write_key_with_mode(path: &std::path::Path, contents: &str, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, contents).expect("write key fixture");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .expect("chmod key fixture");
}

#[test]
#[cfg(unix)]
fn tight_key_file_modes_load() {
    let root = tempdir("app-pem-tight-modes");
    for mode in [0o600, 0o400] {
        let key_path = root.join(format!("key-{mode:o}.pem"));
        write_key_with_mode(&key_path, "from-path-key-text\n", mode);
        let cfg = app_config_for_key_path(&key_path);
        let pem = cfg
            .load_private_key_pem(&MapEnv::with(&[]))
            .unwrap_or_else(|err| panic!("mode {mode:04o} must load: {err}"));
        assert!(pem.contains("from-path"), "mode {mode:04o}");
    }
}

#[test]
#[cfg(unix)]
fn wide_key_file_modes_refused_at_load() {
    let root = tempdir("app-pem-wide-modes");
    for mode in [0o644, 0o660] {
        let key_path = root.join(format!("key-{mode:o}.pem"));
        write_key_with_mode(&key_path, "SECRET-KEY-MATERIAL-SENTINEL\n", mode);
        let cfg = app_config_for_key_path(&key_path);
        let err = cfg
            .load_private_key_pem(&MapEnv::with(&[]))
            .expect_err("wide key file must be refused at load");
        let text = err.to_string();
        assert!(
            text.contains("wider than 0600"),
            "refusal names the mode rule for {mode:04o}: {text}"
        );
        assert!(
            text.contains(&format!("has mode {mode:04o}")),
            "refusal renders the permission bits for {mode:04o}: {text}"
        );
        assert!(
            !text.contains("SECRET-KEY-MATERIAL-SENTINEL"),
            "refusal never carries key material: {text}"
        );
    }
}

#[test]
fn env_sourced_key_load_ignores_file_modes() {
    // Env-sourced keys are unaffected by the S3.3 file-mode
    // refusal: no file is consulted on that path at all.
    let cfg = GitHubAppConfig {
        app_id: 7,
        private_key_path: None,
        private_key_env: Some("CADUCEUS_GITHUB_APP_PRIVATE_KEY".to_string()),
        installation_id: None,
    };
    let env = MapEnv::with(&[("CADUCEUS_GITHUB_APP_PRIVATE_KEY", "from-env-key-text")]);
    let pem = cfg.load_private_key_pem(&env).expect("env key loads");
    assert!(pem.contains("from-env"));
}
