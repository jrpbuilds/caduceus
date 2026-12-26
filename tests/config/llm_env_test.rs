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
        "state_dir: \"{}/state\"\n\
         watched_repos: [\"owner/repo\"]\n\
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
    let cfg = temp_env::with_vars([("CADUCEUS_GITHUB_TOKEN", Some("test-token"))], || {
        Config::load_with_context(&env).expect("load_with_context")
    });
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
    let cfg = temp_env::with_vars([("CADUCEUS_GITHUB_TOKEN", Some("test-token"))], || {
        Config::load_with_context(&env).expect("load_with_context")
    });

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
fn distinct_worker_llm_api_key_is_registered_and_scrubbed() {
    let worker = "worker-distinct-canary-1083";
    let env = RawEnv {
        caduceus_worker_llm_api_key: Some(worker.to_string()),
        caduceus_llm_api_key: Some("host-distinct-canary-1083".to_string()),
        ..RawEnv::default()
    };
    let _ = LlmConfig::from_raw_env(&env);
    let echoed = format!("gateway echoed {worker} and host-distinct-canary-1083");
    let scrubbed = scrub(&echoed);
    let logged = redact(&echoed);
    assert!(
        !scrubbed.contains(worker),
        "worker key survived scrub: {scrubbed}"
    );
    assert!(
        !logged.contains(worker),
        "worker key survived logging redact: {logged}"
    );
    assert!(!scrub("CADUCEUS_WORKER_LLM_API_KEY=worker-distinct-canary-1083").contains(worker));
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

fn load_with_llm_env(
    dir: &std::path::Path,
    model: Option<String>,
    verifier_model: Option<String>,
) -> Result<Config, String> {
    let path = minimal_config(dir);
    let env = RawEnv {
        caduceus_config: Some(path.to_string_lossy().to_string()),
        caduceus_llm_model: model,
        caduceus_llm_model_verifier: verifier_model,
        ..RawEnv::default()
    };
    temp_env::with_vars([("CADUCEUS_GITHUB_TOKEN", Some("test-token"))], || {
        Config::load_with_context(&env).map_err(|err| format!("{err}"))
    })
}

#[test]
fn admitted_model_shapes_load() {
    let dir = tempfile::tempdir().expect("tempdir");
    let admitted: Vec<String> = vec![
        "gpt-5".to_string(),
        "claude-sonnet-4-5-20250929".to_string(),
        "openai/gpt-4o".to_string(),
        "llama3.1:8b".to_string(),
        "qwen2.5-coder:32b".to_string(),
        "org/model_name-1".to_string(),
        // Permissive predicate admits unicode local-model names
        // (second-pair N1 pin; A-strict would reject).
        "café-model".to_string(),
        "a".repeat(256),
    ];
    for model in admitted {
        let cfg = load_with_llm_env(dir.path(), Some(model.clone()), None)
            .expect("admitted model shape must load");
        assert_eq!(
            cfg.llm.model.as_deref(),
            Some(model.as_str()),
            "loaded config must keep the admitted model verbatim"
        );
    }
}

#[test]
fn malformed_model_shapes_fail_load_naming_field() {
    let dir = tempfile::tempdir().expect("tempdir");
    let rejected: Vec<String> = vec![
        "gpt 4o".to_string(),
        "gpt\t4o".to_string(),
        "gpt\n4o".to_string(),
        "gpt\u{1}4o".to_string(),
        "a".repeat(257),
    ];
    for model in rejected {
        let err = load_with_llm_env(dir.path(), Some(model), None)
            .expect_err("malformed model shape must fail load");
        assert!(err.contains("llm.model"), "load error must name llm.model");
    }
}

#[test]
fn malformed_verifier_fails_load_valid_base_and_fallback_intact() {
    let dir = tempfile::tempdir().expect("tempdir");
    let err = load_with_llm_env(
        dir.path(),
        Some("gpt-5".to_string()),
        Some("bad model".to_string()),
    )
    .expect_err("malformed verifier model must fail load");
    assert!(
        err.contains("llm.verifier_model"),
        "load error must name llm.verifier_model"
    );

    let cfg = load_with_llm_env(dir.path(), Some("gpt-5".to_string()), None)
        .expect("valid base with unset verifier must load");
    assert_eq!(
        cfg.llm.model_for_verifier(),
        Some("gpt-5"),
        "unset verifier must fall back to the base model"
    );
}

#[test]
fn both_malformed_models_fail_load_naming_both_fields() {
    let dir = tempfile::tempdir().expect("tempdir");
    let err = load_with_llm_env(
        dir.path(),
        Some("bad model".to_string()),
        Some("also bad".to_string()),
    )
    .expect_err("both malformed models must fail load");
    assert!(err.contains("llm.model"), "load error must name llm.model");
    assert!(
        err.contains("llm.verifier_model"),
        "load error must name llm.verifier_model"
    );
}

#[test]
fn unset_and_blank_model_stay_legal_at_load() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cfg = load_with_llm_env(dir.path(), None, None).expect("unset model must load");
    assert_eq!(cfg.llm.model, None, "unset model must stay None at load");
    let cfg = load_with_llm_env(dir.path(), Some("   ".to_string()), Some("\t".to_string()))
        .expect("blank model values must load");
    assert_eq!(cfg.llm.model, None, "blank model must normalise to None");
    assert_eq!(
        cfg.llm.verifier_model, None,
        "blank verifier must normalise to None"
    );
}

#[test]
fn require_model_rider_rejects_malformed_handbuilt_model() {
    let hand_built = LlmConfig {
        model: Some("gpt 4o".to_string()),
        ..LlmConfig::default()
    };
    let err = hand_built
        .require_model()
        .expect_err("hand-built malformed model must fail require_model");
    assert!(
        format!("{err}").contains("llm.model"),
        "rider error must name llm.model"
    );

    let too_long = LlmConfig {
        model: Some("a".repeat(257)),
        ..LlmConfig::default()
    };
    assert!(
        too_long.require_model().is_err(),
        "over-long hand-built model must fail require_model"
    );
}

#[test]
fn require_verifier_model_rider_gates_the_resolved_value() {
    let malformed_override = LlmConfig {
        model: Some("gpt-5".to_string()),
        verifier_model: Some("bad model".to_string()),
        ..LlmConfig::default()
    };
    let err = malformed_override
        .require_verifier_model()
        .expect_err("malformed verifier override must fail");
    assert!(
        format!("{err}").contains("llm.verifier_model"),
        "rider error must name llm.verifier_model"
    );

    let malformed_base = LlmConfig {
        model: Some("bad model".to_string()),
        ..LlmConfig::default()
    };
    let err = malformed_base
        .require_verifier_model()
        .expect_err("malformed base fallback must fail");
    assert!(
        format!("{err}").contains("llm.model"),
        "fallback rider error must name llm.model"
    );

    let fallback = LlmConfig {
        model: Some("gpt-5".to_string()),
        ..LlmConfig::default()
    };
    assert_eq!(
        fallback
            .require_verifier_model()
            .expect("valid base fallback must resolve"),
        "gpt-5",
        "unset verifier must resolve to the base model"
    );

    let empty = LlmConfig::default()
        .require_verifier_model()
        .expect_err("no models at all must fail");
    assert!(
        format!("{empty}").contains("verifier model is required"),
        "unset-pair error must keep the required message"
    );
}

#[test]
fn captured_load_populates_llm_and_dry_run_from_env() {
    // #547: Config::load_from_captured resolves an explicit
    // config file together with a captured process env, so the
    // env-only LLM surface (and dry-run) survives the explicit
    // -config CLI paths instead of silently blanking.
    let dir = tempfile::tempdir().expect("tempdir");
    let path = minimal_config(dir.path());
    let path_str = path.to_string_lossy().into_owned();
    temp_env::with_vars(
        [
            ("CADUCEUS_CONFIG", Some(path_str.as_str())),
            ("CADUCEUS_LLM_MODEL", Some("test-model")),
            ("CADUCEUS_LLM_BASE_URL", Some("https://example.invalid/v1")),
            ("CADUCEUS_LLM_API_KEY", Some("sk-p1")),
            ("CADUCEUS_LLM_MODEL_VERIFIER", None::<&str>),
            ("CADUCEUS_DRY_RUN", Some("true")),
        ],
        || {
            let env = RawEnv::from_process_env();
            let cfg = Config::load_from_captured(&path, &env).expect("captured load must succeed");
            assert_eq!(cfg.llm.model.as_deref(), Some("test-model"));
            assert_eq!(
                cfg.llm.base_url.as_deref(),
                Some("https://example.invalid/v1")
            );
            assert_eq!(cfg.llm.api_key.as_deref(), Some("sk-p1"));
            assert!(cfg.dry_run, "dry-run must come from the captured env");
            assert_eq!(
                cfg.llm.require_model().expect("model must resolve"),
                "test-model"
            );
        },
    );
}

#[test]
fn load_from_still_ignores_llm_env_seam() {
    // #547 seam pin: the token-only Config::load_from stays
    // env-blind for the LLM surface (diagnostics callers that
    // load this way must not observe env-populated LLM config).
    let dir = tempfile::tempdir().expect("tempdir");
    let path = minimal_config(dir.path());
    let path_str = path.to_string_lossy().into_owned();
    temp_env::with_vars(
        [
            ("CADUCEUS_CONFIG", Some(path_str.as_str())),
            ("CADUCEUS_LLM_MODEL", Some("test-model")),
            ("CADUCEUS_LLM_BASE_URL", Some("https://example.invalid/v1")),
            ("CADUCEUS_LLM_API_KEY", Some("sk-p2")),
            ("CADUCEUS_DRY_RUN", Some("true")),
        ],
        || {
            let cfg = Config::load_from(&path).expect("token-only load must succeed");
            assert_eq!(cfg.llm.model, None, "load_from must not see LLM env");
            assert_eq!(cfg.llm.base_url, None, "load_from must not see LLM env");
            assert_eq!(cfg.llm.api_key, None, "load_from must not see LLM env");
        },
    );
}

#[test]
fn canonical_load_populates_llm_env() {
    // #547 parity pin: the canonical Config::load chain (the
    // CLI helper's no-explicit-path arm) populates the same
    // env LLM surface from the same process env.
    let dir = tempfile::tempdir().expect("tempdir");
    let path = minimal_config(dir.path());
    let path_str = path.to_string_lossy().into_owned();
    temp_env::with_vars(
        [
            ("CADUCEUS_CONFIG", Some(path_str.as_str())),
            ("CADUCEUS_GITHUB_TOKEN", Some("test-token")),
            ("CADUCEUS_LLM_MODEL", Some("test-model")),
            ("CADUCEUS_LLM_BASE_URL", Some("https://example.invalid/v1")),
            ("CADUCEUS_LLM_API_KEY", Some("sk-p3")),
            ("CADUCEUS_LLM_MODEL_VERIFIER", None::<&str>),
            ("CADUCEUS_DRY_RUN", Some("true")),
        ],
        || {
            let cfg = Config::load().expect("canonical load must succeed");
            assert_eq!(cfg.llm.model.as_deref(), Some("test-model"));
            assert_eq!(cfg.llm.api_key.as_deref(), Some("sk-p3"));
            assert!(cfg.dry_run, "dry-run must come from the process env");
        },
    );
}

#[test]
fn load_for_cli_populates_llm_from_explicit_env_path() {
    // #554 Barkley W1: the single CLI seam resolves the
    // explicit $CADUCEUS_CONFIG file together with the process
    // env — the wiring every CLI load site now goes through.
    let dir = tempfile::tempdir().expect("tempdir");
    let path = minimal_config(dir.path());
    let path_str = path.to_string_lossy().into_owned();
    temp_env::with_vars(
        [
            ("CADUCEUS_CONFIG", Some(path_str.as_str())),
            ("CADUCEUS_LLM_MODEL", Some("test-model")),
            ("CADUCEUS_LLM_API_KEY", Some("sk-p7")),
            ("CADUCEUS_DRY_RUN", Some("true")),
        ],
        || {
            let cfg = Config::load_for_cli().expect("CLI seam load must succeed");
            assert_eq!(cfg.llm.model.as_deref(), Some("test-model"));
            assert_eq!(cfg.llm.api_key.as_deref(), Some("sk-p7"));
            assert!(cfg.dry_run, "dry-run must come from the process env");
        },
    );
}

#[test]
fn captured_load_expands_tilde_and_rejects_missing_file() {
    // #554 Barkley W2: load_from_captured mirrors the canonical
    // explicit branch — leading-tilde expansion and a hard
    // is_file error naming the missing path.
    let home = tempfile::tempdir().expect("tempdir");
    let path = minimal_config(home.path());
    assert!(path.ends_with("config.yaml"));
    let home_str = home.path().to_string_lossy().into_owned();
    temp_env::with_var("HOME", Some(home_str.as_str()), || {
        let env = RawEnv {
            caduceus_llm_model: Some("tilde-model".to_string()),
            ..RawEnv::default()
        };
        let cfg = Config::load_from_captured(std::path::Path::new("~/config.yaml"), &env)
            .expect("tilde-expanded captured load must succeed");
        assert_eq!(cfg.llm.model.as_deref(), Some("tilde-model"));
    });

    let err = Config::load_from_captured(
        std::path::Path::new("/definitely/missing/x.yaml"),
        &RawEnv::default(),
    )
    .expect_err("missing explicit file must fail");
    let text = format!("{err}");
    assert!(
        text.contains("points at"),
        "missing error must name the path"
    );
    assert!(
        text.contains("missing"),
        "missing error must say the file is missing"
    );
}
