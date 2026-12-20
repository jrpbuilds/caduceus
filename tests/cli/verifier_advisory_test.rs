//! P12 (#779): `doctor --config-check` warns when the resolved
//! verifier model equals the resolved finder model — either set
//! explicitly equal, or reached via the R04 fallback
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
        Some(engine) => format!("watched_repos: []\nauto_review:\n  engine: {engine}\n"),
        None => "watched_repos: []\n".to_string(),
    };
    std::fs::write(&config_path, config).expect("write clean config");
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_caduceus"));
    cmd.args(["doctor", "--config-check", "--config"])
        .arg(&config_path)
        .arg("--json")
        .env_remove("CADUCEUS_CONFIG")
        .env_remove("HERMES_HOME")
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
    // No exit assert: the engine fixture necessarily carries the
    // auto_review->review migration finding (exit 1); pins assert
    // on the warnings vec.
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
    // No exit assert: the engine fixture necessarily carries the
    // auto_review->review migration finding (exit 1); pins assert
    // on the warnings vec.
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
