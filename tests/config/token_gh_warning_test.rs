//! S3.2a (#697): the `gh auth token` rung warns on resolution.
//!
//! Load-time deprecation warning per spec R27 as amended
//! (Phase 3 Steps S3.2a): the warning names the deprecation,
//! never carries credential material, fires only when
//! resolution actually lands on the `gh` rung, and adds NO
//! doctor surface. App-configured, YAML, and env paths are
//! unaffected.
//!
//! Capture discipline mirrors tests/tick/merge_watch_test.rs:
//! every test is #[serial] (callsite interest is process-wide
//! and cached), installs a file-backed subscriber via
//! `set_default`, and rebuilds the interest cache so a
//! sibling that ran with no subscriber cannot mask the warn.

use std::collections::HashMap;

use caduceus::config::{
    resolve_auth_plan, resolve_token_chain, AuthResolution, Config, GhRunner, GhRunnerOutput,
    GitHubAppConfig, TokenEnv, TokenSource, GH_RUNG_DEPRECATION_WARNING,
};
use caduceus::error::CaduceusError;
use caduceus::infra::logging::build_test_subscriber;
use serial_test::serial;

#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::tempdir;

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

fn succeeding_gh(stdout: &str) -> StubGh {
    StubGh {
        output: Ok(GhRunnerOutput {
            exit_status: 0,
            stdout: stdout.to_string(),
            stderr: String::new(),
        }),
    }
}

/// Install a file-backed subscriber, run `f`, and return the
/// captured log text. The subscriber guard restores the
/// previous default on drop.
fn with_warn_capture(label: &str, f: impl FnOnce()) -> String {
    let dir = tempdir(label);
    let capture = dir.join("events.log");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&capture)
        .expect("open capture file");
    let subscriber = build_test_subscriber(std::sync::Mutex::new(file));
    let _guard = tracing::subscriber::set_default(subscriber);
    tracing::callsite::rebuild_interest_cache();
    f();
    std::fs::read_to_string(&capture).expect("read capture")
}

#[test]
#[serial]
fn gh_rung_resolution_warns_naming_deprecation_without_credential() {
    let cfg = Config::test_defaults(&tempdir("gh-warn"));
    let env = MapEnv::with(&[]);
    let runner = succeeding_gh("gh-token-SECRETVALUE\n");
    let body = with_warn_capture("gh-warn-capture", || {
        let resolved = resolve_token_chain(&cfg, &env, &runner).expect("gh resolves");
        assert_eq!(resolved.source, TokenSource::GhCli);
        assert_eq!(resolved.token, "gh-token-SECRETVALUE");
    });
    assert!(
        body.contains(GH_RUNG_DEPRECATION_WARNING),
        "capture must carry the deprecation warning verbatim:\n{body}"
    );
    assert!(
        !body.contains("gh-token-SECRETVALUE"),
        "capture leaked the resolved token:\n{body}"
    );
}

#[test]
#[serial]
fn env_rungs_do_not_warn() {
    for (var, source) in [
        ("CADUCEUS_GITHUB_TOKEN", TokenSource::CaduceusEnv),
        ("GITHUB_TOKEN", TokenSource::GithubEnv),
    ] {
        let cfg = Config::test_defaults(&tempdir("gh-warn-env"));
        let env = MapEnv::with(&[(var, "env-token-value")]);
        let runner = succeeding_gh("gh-token");
        let body = with_warn_capture("gh-warn-env-capture", || {
            let resolved = resolve_token_chain(&cfg, &env, &runner).expect("env resolves");
            assert_eq!(resolved.source, source);
            assert_eq!(resolved.token, "env-token-value");
        });
        assert!(
            !body.contains("deprecat"),
            "{var} path must not warn:\n{body}"
        );
    }
}

#[test]
#[serial]
fn explicit_config_rung_does_not_warn() {
    let mut cfg = Config::test_defaults(&tempdir("gh-warn-yaml"));
    cfg.github_token = Some("yaml-token".to_string());
    let env = MapEnv::with(&[]);
    let runner = succeeding_gh("gh-token");
    let body = with_warn_capture("gh-warn-yaml-capture", || {
        let resolved = resolve_token_chain(&cfg, &env, &runner).expect("yaml resolves");
        assert_eq!(resolved.source, TokenSource::ExplicitConfig);
        assert_eq!(resolved.token, "yaml-token");
    });
    assert!(
        !body.contains("deprecat"),
        "explicit-config path must not warn:\n{body}"
    );
}

#[test]
#[serial]
fn app_configured_plan_does_not_warn() {
    let mut cfg = Config::test_defaults(&tempdir("gh-warn-app"));
    cfg.github_app = Some(GitHubAppConfig {
        app_id: 1234567,
        private_key_path: None,
        private_key_env: Some("CADUCEUS_GITHUB_APP_PRIVATE_KEY".to_string()),
        installation_id: Some(194573525),
    });
    let env = MapEnv::with(&[("CADUCEUS_GITHUB_APP_PRIVATE_KEY", "PEM-SENTINEL")]);
    let runner = succeeding_gh("gh-token");
    let body = with_warn_capture("gh-warn-app-capture", || {
        let plan = resolve_auth_plan(&cfg, &env, &runner).expect("app plan resolves");
        assert!(
            matches!(plan, AuthResolution::App { .. }),
            "expected App plan, got {plan:?}"
        );
    });
    assert!(
        !body.contains("deprecat"),
        "app-configured path must not warn:\n{body}"
    );
    assert!(
        !body.contains("PEM-SENTINEL"),
        "capture leaked PEM sentinel:\n{body}"
    );
}
