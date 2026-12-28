//! `doctor --config-check` warns when the resolved
//! verifier model equals the resolved finder model — either set
//! explicitly equal, or reached via the unset-verifier fallback
//! (`CADUCEUS_LLM_MODEL_VERIFIER` unset) — on the in_process
//! engine path where these env vars resolve the verifier.
//! Advisory only: exit code and resolution are unchanged.

use std::process::{Command, Output};

fn run_config_check(finder: Option<&str>, verifier: Option<&str>) -> Output {
    run_config_check_engine(finder, verifier, Some("in_process"))
}

fn run_config_check_engine(
    finder: Option<&str>,
    verifier: Option<&str>,
    engine: Option<&str>,
) -> Output {
    let dir = tempfile::tempdir().expect("tempdir");
    let config_path = dir.path().join("clean.yaml");
    let config = match engine {
        Some("oci") => format!(
            "watched_repos: []\nreview:\n  engine: oci\nsandbox:\n  image: caduceus-worker@sha256:{}\n",
            "a".repeat(64)
        ),
        Some(engine) => format!("watched_repos: []\nreview:\n  engine: {engine}\n"),
        None => format!(
            "watched_repos: []\nsandbox:\n  image: caduceus-worker@sha256:{}\n",
            "a".repeat(64)
        ),
    };
    std::fs::write(&config_path, config).expect("write clean config");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_caduceus"));
    cmd.args(["doctor", "--config-check", "--config"])
        .arg(&config_path)
        .arg("--json")
        .env_remove("CADUCEUS_CONFIG")
        .env_remove("CADUCEUS_LLM_BASE_URL")
        .env_remove("CADUCEUS_LLM_API_KEY");
    match finder {
        Some(value) => {
            cmd.env("CADUCEUS_LLM_MODEL", value);
        }
        None => {
            cmd.env_remove("CADUCEUS_LLM_MODEL");
        }
    }
    match verifier {
        Some(value) => {
            cmd.env("CADUCEUS_LLM_MODEL_VERIFIER", value);
        }
        None => {
            cmd.env_remove("CADUCEUS_LLM_MODEL_VERIFIER");
        }
    }
    cmd.output().expect("doctor --config-check runs")
}

fn warnings(out: &Output) -> Vec<String> {
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let value: serde_json::Value = serde_json::from_str(&stdout).expect("config-check JSON parses");
    value["warnings"]
        .as_array()
        .expect("warnings array")
        .iter()
        .map(|w| w.as_str().unwrap_or_default().to_string())
        .collect()
}

#[test]
fn explicit_equal_verifier_model_warns() {
    let out = run_config_check(Some("gpt-x"), Some("gpt-x"));
    let warnings = warnings(&out);
    assert!(
        warnings.iter().any(|w| w
            .contains("CADUCEUS_LLM_MODEL_VERIFIER equals CADUCEUS_LLM_MODEL")
            && w.contains("gpt-x")),
        "equal-model advisory present: {warnings:?}"
    );
}

#[test]
fn distinct_verifier_model_does_not_warn() {
    let out = run_config_check(Some("gpt-x"), Some("gpt-y"));
    let warnings = warnings(&out);
    assert!(
        !warnings.iter().any(|w| w.contains("verifier")),
        "distinct verifier carries no verifier advisory: {warnings:?}"
    );
}

#[test]
fn unset_verifier_model_warns_on_r04_fallback() {
    let out = run_config_check(Some("gpt-x"), None);
    let warnings = warnings(&out);
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("falls back to CADUCEUS_LLM_MODEL (gpt-x)")),
        "fallback advisory present: {warnings:?}"
    );
}

#[test]
fn verifier_set_without_finder_model_does_not_warn() {
    let out = run_config_check(None, Some("gpt-y"));
    let warnings = warnings(&out);
    assert!(
        !warnings
            .iter()
            .any(|w| w.contains("falls back") || w.contains("equals CADUCEUS_LLM_MODEL")),
        "no resolved finder model, no verifier advisory: {warnings:?}"
    );
}

#[test]
fn equal_models_under_oci_engine_do_not_warn() {
    // Gated to the verifier-running (in_process) path: under the
    // OCI engine these env vars resolve no verifier (the sandbox
    // stanza does), so the advisory stays silent.
    let out = run_config_check_engine(Some("gpt-x"), Some("gpt-x"), Some("oci"));
    let warnings = warnings(&out);
    assert!(
        !warnings.iter().any(|w| w.contains("verifier")),
        "no verifier advisory under the OCI engine: {warnings:?}"
    );
}

fn run_config_check_raw(
    config_yaml: &str,
    finder: Option<&str>,
    verifier: Option<&str>,
    base_url: Option<&str>,
) -> Output {
    let dir = tempfile::tempdir().expect("tempdir");
    let config_path = dir.path().join("clean.yaml");
    std::fs::write(&config_path, config_yaml).expect("write clean config");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_caduceus"));
    cmd.args(["doctor", "--config-check", "--config"])
        .arg(&config_path)
        .arg("--json")
        .env_remove("CADUCEUS_CONFIG")
        .env_remove("CADUCEUS_LLM_API_KEY");
    match finder {
        Some(value) => {
            cmd.env("CADUCEUS_LLM_MODEL", value);
        }
        None => {
            cmd.env_remove("CADUCEUS_LLM_MODEL");
        }
    }
    match verifier {
        Some(value) => {
            cmd.env("CADUCEUS_LLM_MODEL_VERIFIER", value);
        }
        None => {
            cmd.env_remove("CADUCEUS_LLM_MODEL_VERIFIER");
        }
    }
    match base_url {
        Some(value) => {
            cmd.env("CADUCEUS_LLM_BASE_URL", value);
        }
        None => {
            cmd.env_remove("CADUCEUS_LLM_BASE_URL");
        }
    }
    cmd.output().expect("doctor --config-check runs")
}

#[test]
fn absent_engine_key_warns_as_in_process_after_flip() {
    // Default flip: a review section WITHOUT an engine key
    // resolves to the in_process default, so the verifier
    // advisory fires exactly as under explicit in_process.
    let out = run_config_check_raw(
        "watched_repos: []\nreview: {}\n",
        Some("gpt-x"),
        Some("gpt-x"),
        None,
    );
    let warnings = warnings(&out);
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("CADUCEUS_LLM_MODEL_VERIFIER equals CADUCEUS_LLM_MODEL")),
        "absent engine key warns post-flip: {warnings:?}"
    );
}

#[test]
fn https_base_url_names_egress_under_in_process_only() {
    // Default-flip egress naming: a set https base URL is named
    // as the in-process egress destination; explicit oci
    // stays silent.
    let out = run_config_check_raw(
        "watched_repos: []\nreview: {}\n",
        Some("gpt-x"),
        Some("gpt-y"),
        Some("https://gw.example.com"),
    );
    let warnings_default = warnings(&out);
    assert!(
        warnings_default.iter().any(|w| {
            w.contains("in-process reviews send content to this gateway directly")
                && w.contains("https://gw.example.com")
        }),
        "egress named under the flipped default: {warnings_default:?}"
    );

    let oci_yaml = format!(
        "watched_repos: []\nreview:\n  engine: oci\nsandbox:\n  image: caduceus-worker@sha256:{}\n",
        "a".repeat(64)
    );
    let out = run_config_check_raw(
        &oci_yaml,
        Some("gpt-x"),
        Some("gpt-y"),
        Some("https://gw.example.com"),
    );
    let warnings_oci = warnings(&out);
    assert!(
        !warnings_oci
            .iter()
            .any(|w| w.contains("send content to this gateway")),
        "no egress naming under explicit oci: {warnings_oci:?}"
    );
}

#[test]
fn keyless_http_base_url_names_egress_under_in_process() {
    // Gen-1 W1: the cleartext-http advisory is gated on an
    // API key, so a keyless http gateway under the flipped
    // in-process default must still be named by the egress
    // advisory (run_config_check_raw removes the API key env).
    let out = run_config_check_raw(
        "watched_repos: []\nreview: {}\n",
        Some("gpt-x"),
        Some("gpt-y"),
        Some("http://192.168.1.10:8000"),
    );
    let warnings = warnings(&out);
    assert!(
        warnings.iter().any(|w| {
            w.contains("in-process reviews send content to this gateway directly")
                && w.contains("http://192.168.1.10:8000")
        }),
        "keyless http egress named under the flipped default: {warnings:?}"
    );
}

#[test]
fn whitespace_padded_equal_verifier_model_warns() {
    // The loader trims both values (`LlmConfig::from_raw_env` clean);
    // the advisory compares the same trimmed values.
    let out = run_config_check(Some("gpt-x"), Some("  gpt-x  "));
    let warnings = warnings(&out);
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("CADUCEUS_LLM_MODEL_VERIFIER equals CADUCEUS_LLM_MODEL")),
        "trimmed equal-model advisory present: {warnings:?}"
    );
}

#[test]
fn config_check_exits_zero_on_clean_flat_config() {
    let out = run_config_check_raw(
        "watched_repos: []\nreview:\n  engine: in_process\n",
        Some("gpt-x"),
        Some("gpt-y"),
        None,
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "clean flat 3.0 config must exit 0; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let doc: serde_json::Value = serde_json::from_str(&stdout).expect("config-check JSON parses");
    assert_eq!(doc["findings"], serde_json::json!([]));
    assert!(doc["config"].is_string());
    assert!(doc["warnings"].is_array());
}

#[test]
fn config_check_rejects_wrapped_caduceus_config() {
    let out = run_config_check_raw(
        "caduceus:\n  watched_repos: []\n",
        Some("gpt-x"),
        Some("gpt-y"),
        None,
    );
    assert_eq!(
        out.status.code(),
        Some(1),
        "wrapped caduceus: config must exit 1; stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("unknown field") && stderr.contains("caduceus"),
        "expected serde unknown field error naming caduceus; got: {stderr}"
    );
}

#[test]
fn config_check_rejects_unknown_and_legacy_keys() {
    for (yaml, expected_key) in [
        ("unknown_key: 123\n", "unknown_key"),
        ("worker_command: [\"/bin/true\"]\n", "worker_command"),
        ("auto_review:\n  engine: oci\n", "auto_review"),
        ("review:\n  enabled: true\n", "enabled"),
    ] {
        let out = run_config_check_raw(yaml, Some("gpt-x"), Some("gpt-y"), None);
        assert_eq!(
            out.status.code(),
            Some(1),
            "config with `{expected_key}` must exit 1; stdout: {}",
            String::from_utf8_lossy(&out.stdout)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("unknown field") && stderr.contains(expected_key),
            "expected serde unknown field error naming `{expected_key}`; got: {stderr}"
        );
    }
}

#[test]
fn config_check_rejects_daemon_invalid_configs() {
    for (yaml, expected_substr) in [
        (
            "watched_repos: []\nreview:\n  engine: bogus_engine\n",
            "review.engine",
        ),
        (
            "poll_interval_seconds: 0\nreview:\n  engine: in_process\n",
            "poll_interval_seconds",
        ),
        ("watched_repos: []\nreview:\n  engine: oci\n", "sandbox"),
    ] {
        let out = run_config_check_raw(yaml, Some("gpt-x"), Some("gpt-y"), None);
        assert_eq!(
            out.status.code(),
            Some(1),
            "daemon-invalid config must exit 1; stdout: {}\nstderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(expected_substr),
            "expected error mentioning `{expected_substr}`, got: {stderr}"
        );
    }
}

#[test]
fn app_auth_and_unset_caduceus_config_local_cli_need_no_pat() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg_dir = dir.path().join(".config").join("caduceus");
    let state_dir = dir.path().join("state");
    std::fs::create_dir_all(&cfg_dir).expect("mkdir config dir");
    std::fs::create_dir_all(&state_dir).expect("mkdir state dir");
    let config_path = cfg_dir.join("config.yaml");
    let yaml = format!(
        "state_dir: \"{}\"\nwatched_repos: []\ngithub_app:\n  app_id: 42\n  private_key_env: CADUCEUS_GITHUB_APP_PRIVATE_KEY\nreview:\n  engine: in_process\n",
        state_dir.display()
    );
    std::fs::write(&config_path, &yaml).expect("write standalone config");

    // 1. doctor --config-check with CADUCEUS_CONFIG unset and no PAT/gh on PATH.
    let out = Command::new(env!("CARGO_BIN_EXE_caduceus"))
        .args(["doctor", "--config-check", "--json"])
        .env("HOME", dir.path())
        .env("PATH", "")
        .env_remove("CADUCEUS_CONFIG")
        .env_remove("CADUCEUS_GITHUB_TOKEN")
        .env_remove("GITHUB_TOKEN")
        .env_remove("CADUCEUS_GITHUB_APP_PRIVATE_KEY")
        .output()
        .expect("run doctor --config-check");
    assert_eq!(
        out.status.code(),
        Some(0),
        "app-auth config-check must pass without PAT; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 2. Local CLI (`review list`) must work identically with CADUCEUS_CONFIG unset
    //    and with CADUCEUS_CONFIG set, with no PAT and no `gh` binary.
    for set_env in [false, true] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_caduceus"));
        cmd.args(["review", "list"])
            .env("HOME", dir.path())
            .env("PATH", "")
            .env_remove("CADUCEUS_GITHUB_TOKEN")
            .env_remove("GITHUB_TOKEN")
            .env_remove("CADUCEUS_GITHUB_APP_PRIVATE_KEY");
        if set_env {
            cmd.env("CADUCEUS_CONFIG", &config_path);
        } else {
            cmd.env_remove("CADUCEUS_CONFIG");
        }
        let out = cmd.output().expect("run review list");
        assert_eq!(
            out.status.code(),
            Some(0),
            "review list (CADUCEUS_CONFIG set={set_env}) must not require a PAT; stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
