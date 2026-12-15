//! Phase 0.4 LLM env scaffolding (R04/R05): env capture into
//! `Config.llm`, permissive Phase 0 load, never-YAML /
//! never-serialised guarantees, scrub + logging redaction, deny
//! fixtures, and the no-effort-env pin.

use caduceus::config::{Config, LlmConfig, RawEnv};
use caduceus::error::scrub;
use caduceus::fixtures::{
    CANONICAL_CONFIG_KEYS, CANONICAL_LLM_ENV_VARS, CANONICAL_WORKER_ENV_VARS,
    CANONICAL_WORKER_ENV_VARS_ISSUE_PATH, CANONICAL_WORKER_ENV_VARS_PR_PATH, DENIED_ENV_NAMES,
};
use caduceus::logging::redact;

const VALID_IMAGE: &str =
    "caduceus-worker@sha256:0000000000000000000000000000000000000000000000000000000000000000";

fn minimal_config(dir: &std::path::Path) -> std::path::PathBuf {
    let path = dir.join("config.yaml");
    let body = format!(
        "worker_command: [\"python3\", \"/tmp/bridge.py\"]\n\
         state_dir: \"{}/state\"\n\
         github_token: \"test-token\"\n\
         reduced_containment_acknowledged: true\n\
         watched_repos: [\"owner/repo\"]\n\
         executor_mode: oci\n\
         sandbox:\n\
         \x20 image: \"{VALID_IMAGE}\"\n",
        dir.display()
    );
    std::fs::write(&path, body).expect("write config");
    path
}

#[test]
fn capture_from_process_env_trims_and_unset_is_none() {
    temp_env::with_vars(
        [
            (
                "CADUCEUS_LLM_BASE_URL",
                Some(" https://example.invalid/v1 "),
            ),
            ("CADUCEUS_LLM_MODEL", Some(" test-model ")),
            ("CADUCEUS_LLM_API_KEY", Some("sk-test")),
            ("CADUCEUS_LLM_MODEL_VERIFIER", Some(" verifier-model ")),
        ],
        || {
            let env = RawEnv::from_process_env();
            let llm = LlmConfig::from_raw_env(&env);
            assert_eq!(llm.base_url.as_deref(), Some("https://example.invalid/v1"));
            assert_eq!(llm.model.as_deref(), Some("test-model"));
            assert_eq!(llm.api_key.as_deref(), Some("sk-test"));
            assert_eq!(llm.verifier_model.as_deref(), Some("verifier-model"));
        },
    );

    temp_env::with_vars(
        [
            ("CADUCEUS_LLM_BASE_URL", None::<&str>),
            ("CADUCEUS_LLM_MODEL", None::<&str>),
            ("CADUCEUS_LLM_API_KEY", None::<&str>),
            ("CADUCEUS_LLM_MODEL_VERIFIER", None::<&str>),
        ],
        || {
            let llm = LlmConfig::from_raw_env(&RawEnv::from_process_env());
            assert_eq!(llm, LlmConfig::default());
        },
    );
}

#[test]
fn empty_and_whitespace_values_are_unset() {
    let env = RawEnv {
        caduceus_llm_base_url: Some("".to_string()),
        caduceus_llm_model: Some("  ".to_string()),
        caduceus_llm_api_key: Some("\t".to_string()),
        caduceus_llm_model_verifier: Some(" ".to_string()),
        ..RawEnv::default()
    };
    assert_eq!(LlmConfig::from_raw_env(&env), LlmConfig::default());
}

#[test]
fn verifier_model_falls_back_to_base_model() {
    let base_only = LlmConfig {
        model: Some("base".to_string()),
        ..LlmConfig::default()
    };
    assert_eq!(base_only.model_for_verifier(), Some("base"));

    let with_verifier = LlmConfig {
        model: Some("base".to_string()),
        verifier_model: Some("verifier".to_string()),
        ..LlmConfig::default()
    };
    assert_eq!(with_verifier.model_for_verifier(), Some("verifier"));
    assert_eq!(LlmConfig::default().model_for_verifier(), None);
}

#[test]
fn require_model_is_phase1_enforcement_not_load() {
    let err = LlmConfig::default()
        .require_model()
        .expect_err("unset model must fail require_model");
    assert!(
        format!("{err}").contains("CADUCEUS_LLM_MODEL"),
        "got: {err}"
    );
    let configured = LlmConfig {
        model: Some("m".to_string()),
        ..LlmConfig::default()
    };
    assert_eq!(configured.require_model().expect("model present"), "m");

    // Phase 0 load stays permissive with no LLM env at all.
    let dir = tempfile::tempdir().expect("tempdir");
    let path = minimal_config(dir.path());
    let cfg = Config::load_from(&path).expect("minimal config loads without LLM env");
    assert_eq!(cfg.llm.model, None);
}

#[test]
fn load_with_context_populates_llm_load_from_does_not() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = minimal_config(dir.path());

    let env = RawEnv {
        caduceus_config: Some(path.to_string_lossy().to_string()),
        caduceus_llm_model: Some("ctx-model".to_string()),
        caduceus_llm_api_key: Some("sk-ctx".to_string()),
        ..RawEnv::default()
    };
    let cfg = Config::load_with_context(&env).expect("load_with_context");
    assert_eq!(cfg.llm.model.as_deref(), Some("ctx-model"));
    assert_eq!(cfg.llm.api_key.as_deref(), Some("sk-ctx"));

    let cfg = Config::load_from(&path).expect("load_from");
    assert_eq!(cfg.llm, LlmConfig::default());
}

#[test]
fn llm_surface_is_never_yaml() {
    let dir = tempfile::tempdir().expect("tempdir");
    for (name, extra) in [
        ("block", "llm:\n  model: x\n"),
        ("key", "CADUCEUS_LLM_MODEL: x\n"),
    ] {
        let path = minimal_config(dir.path());
        // minimal_config rewrote the same path; append the offending
        // block (appending a top-level key keeps YAML valid shape).
        let mut body = std::fs::read_to_string(&path).expect("read");
        body.push_str(extra);
        let bad = dir.path().join(format!("bad-{name}.yaml"));
        std::fs::write(&bad, body).expect("write");
        let err = Config::load_from(&bad).expect_err("LLM YAML surface must be rejected");
        assert!(
            format!("{err:?}").contains("unknown field"),
            "{name}: got {err:?}"
        );
    }
}

#[test]
fn llm_is_never_serialised_and_key_never_debug_printed() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = minimal_config(dir.path());
    let env = RawEnv {
        caduceus_config: Some(path.to_string_lossy().to_string()),
        caduceus_llm_model: Some("ctx-model".to_string()),
        caduceus_llm_api_key: Some("sk-super-secret-value".to_string()),
        ..RawEnv::default()
    };
    let cfg = Config::load_with_context(&env).expect("load_with_context");

    let serialized = serde_json::to_string(&cfg).expect("serialize");
    assert!(!serialized.contains("\"llm\""), "{serialized}");
    assert!(
        !serialized.contains("sk-super-secret-value"),
        "{serialized}"
    );

    let debug_cfg = format!("{:?}", cfg);
    let debug_llm = format!("{:?}", cfg.llm);
    assert!(!debug_cfg.contains("sk-super-secret-value"));
    assert!(!debug_llm.contains("sk-super-secret-value"));
    assert!(debug_llm.contains("<redacted>"), "{debug_llm}");
}

#[test]
fn scrub_and_logging_redact_llm_api_key() {
    assert!(!scrub("CADUCEUS_LLM_API_KEY=sk-test").contains("sk-test"));
    assert!(!redact("CADUCEUS_LLM_API_KEY=sk-test").contains("sk-test"));
    // Left-boundary rule: a longer identifier is not this needle.
    assert!(scrub("MY_CADUCEUS_LLM_API_KEY=sk-test").contains("sk-test"));
    assert!(redact("MY_CADUCEUS_LLM_API_KEY=sk-test").contains("sk-test"));
}

#[test]
fn canonical_llm_env_vars_are_daemon_only() {
    assert_eq!(
        CANONICAL_LLM_ENV_VARS,
        &[
            "CADUCEUS_LLM_API_KEY",
            "CADUCEUS_LLM_BASE_URL",
            "CADUCEUS_LLM_MODEL",
            "CADUCEUS_LLM_MODEL_VERIFIER",
        ]
    );
    for name in CANONICAL_LLM_ENV_VARS {
        assert!(
            !CANONICAL_CONFIG_KEYS.contains(name),
            "{name} leaked into YAML keys"
        );
        assert!(
            !CANONICAL_WORKER_ENV_VARS.contains(name),
            "{name} leaked into worker env"
        );
        assert!(
            !CANONICAL_WORKER_ENV_VARS_ISSUE_PATH.contains(name),
            "{name} leaked into issue worker env"
        );
        assert!(
            !CANONICAL_WORKER_ENV_VARS_PR_PATH.contains(name),
            "{name} leaked into PR worker env"
        );
    }
    assert!(DENIED_ENV_NAMES.contains(&"CADUCEUS_LLM_API_KEY"));
}

#[test]
fn effort_env_is_ignored_r05() {
    temp_env::with_vars(
        [
            ("CADUCEUS_LLM_EFFORT", Some("high")),
            ("CADUCEUS_LLM_MODEL", None::<&str>),
            ("CADUCEUS_LLM_API_KEY", None::<&str>),
            ("CADUCEUS_LLM_BASE_URL", None::<&str>),
            ("CADUCEUS_LLM_MODEL_VERIFIER", None::<&str>),
        ],
        || {
            let llm = LlmConfig::from_raw_env(&RawEnv::from_process_env());
            assert_eq!(llm, LlmConfig::default());
        },
    );
}
