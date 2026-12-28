//! Config-time `sandbox.pass_env` deny validation (spec
//! "Config-time pass_env deny validation", design D2).
//!
//! Every rejection is PRESENCE-INDEPENDENT: a denied credential name,
//! a reserved canonical/compat key, or a malformed name fails config
//! load whether or not the variable exists in the daemon process
//! environment. Allowed names load fine (resolution behavior is a
//! separate concern, spec R3).
//!
//! Error channel: `Config::from_raw` aggregation →
//! `CaduceusError::Config` carrying the per-entry error lines.

use caduceus::infra::config::{Config, LoadContext, RawEnv};
use caduceus::infra::error::CaduceusError;

const VALID_IMAGE: &str =
    "caduceus-worker@sha256:0000000000000000000000000000000000000000000000000000000000000000";

/// Write a standalone config body (with `__TMP__` expanded to the
/// tempdir path) and load it with the current process env snapshot.
fn load(body: &str) -> Result<Config, CaduceusError> {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("config.yaml");
    let body = body.replace("__TMP__", &dir.path().to_string_lossy());
    std::fs::write(&path, body).expect("write config");
    let env = RawEnv::from_process_env();
    Config::load_from_captured(&path, &env)
}

fn with_pass_env(entries: &str) -> String {
    format!(
        "state_dir: \"__TMP__/state\"\n\
         sandbox:\n\
         \x20 image: \"{VALID_IMAGE}\"\n\
         \x20 pass_env: [{entries}]\n"
    )
}

fn assert_rejected_with(body: &str, expected_fragment: &str) {
    let err = load(body).expect_err("config must be rejected");
    match &err {
        CaduceusError::Config(msg) => assert!(
            msg.contains(expected_fragment),
            "error {msg:?} must mention {expected_fragment:?}"
        ),
        other => panic!("expected CaduceusError::Config; got: {other:?}"),
    }
}

/// Restore helper for the presence test.
struct VarGuard(&'static str);
impl Drop for VarGuard {
    fn drop(&mut self) {
        std::env::remove_var(self.0);
    }
}

// ---------------------------------------------------------------------------
// Presence-independent rejection of denied credential names (spec R4)
// ---------------------------------------------------------------------------

/// Denied name with the variable PRESENT in the daemon env — refused.
#[test]
fn denied_name_rejected_with_env_present() {
    // Set the variable so the "present" half of the presence matrix
    // is genuinely exercised.
    let var = "CADUCEUS_PASS_ENV_TEST_PRESENT_TOKEN";
    std::env::set_var(var, "some-credential-value");
    let _guard = VarGuard(var);

    for name in ["GITHUB_TOKEN", "GH_TOKEN", "CADUCEUS_GITHUB_TOKEN"] {
        assert_rejected_with(&with_pass_env(&format!("\"{name}\"")), name);
    }
}

/// Denied name with the variable ABSENT from the daemon env —
/// still refused.
#[test]
fn denied_name_rejected_with_env_absent() {
    // Ensure the variable really is absent (presence-independent).
    std::env::remove_var("CADUCEUS_PASS_ENV_TEST_ABSENT_TOKEN");
    assert_rejected_with(&with_pass_env("\"GITHUB_TOKEN\""), "GITHUB_TOKEN");
    assert_rejected_with(&with_pass_env("\"GH_TOKEN\""), "GH_TOKEN");
    assert_rejected_with(
        &with_pass_env("\"AUTO_ISSUE_GITHUB_TOKEN\""),
        "AUTO_ISSUE_GITHUB_TOKEN",
    );
}

/// Substring rule: any `GITHUB`∧`TOKEN` name is refused.
#[test]
fn github_token_substring_names_rejected() {
    assert_rejected_with(&with_pass_env("\"MY_GITHUB_TOKEN\""), "MY_GITHUB_TOKEN");
}

/// Daemon-internal rule: `CADUCEUS_*`∧(`SECRET`|`TOKEN`) refused.
#[test]
fn caduceus_internal_marker_names_rejected() {
    assert_rejected_with(
        &with_pass_env("\"CADUCEUS_MY_SECRET\""),
        "CADUCEUS_MY_SECRET",
    );
    assert_rejected_with(&with_pass_env("\"CADUCEUS_MY_TOKEN\""), "CADUCEUS_MY_TOKEN");
}

/// Case-insensitive deny (#829 G4): lowercase/mixed-case variants
/// of denied names are refused exactly like the canonical forms —
/// the deny still wins because validation runs on the pass_env
/// entry itself, before any allowlist matching.
#[test]
fn denied_names_rejected_case_insensitively() {
    for name in [
        "github_token",
        "gh_token",
        "Gh_Token",
        "caduceus_github_token",
        "my_github_token",
        "caduceus_llm_api_key",
        "caduceus_my_secret",
        "my_private_key",
    ] {
        assert_rejected_with(&with_pass_env(&format!("\"{name}\"")), name);
    }
}

// ---------------------------------------------------------------------------
// Reserved-key collisions (design D2 item 3)
// ---------------------------------------------------------------------------

#[test]
fn canonical_reserved_keys_rejected() {
    for name in [
        "CADUCEUS_RUN_ID",
        "CADUCEUS_RESULT_PATH",
        "CADUCEUS_WORKTREE_PATH",
    ] {
        assert_rejected_with(&with_pass_env(&format!("\"{name}\"")), name);
    }
}

#[test]
fn compat_reserved_keys_rejected() {
    assert_rejected_with(&with_pass_env("\"HOME\""), "HOME");
    assert_rejected_with(&with_pass_env("\"TMPDIR\""), "TMPDIR");
}

// ---------------------------------------------------------------------------
// Name charset (design D2 item 4)
// ---------------------------------------------------------------------------

#[test]
fn malformed_charset_rejected() {
    // Leading digit.
    assert_rejected_with(&with_pass_env("\"1VAR\""), "1VAR");
    // Injection shapes: `=` and a comment marker. (A raw newline in a
    // double-quoted YAML scalar is folded to a space by the YAML
    // parser before validation, so it still fails the charset check
    // — covered by the "VAR X" rejection below.)
    assert_rejected_with(&with_pass_env("\"VAR=X\""), "VAR=X");
    assert_rejected_with(&with_pass_env("\"#comment\""), "#comment");
    assert_rejected_with(&with_pass_env("\"VAR\nX\""), "must match");
}

// ---------------------------------------------------------------------------
// Allowed names load (spec scenario)
// ---------------------------------------------------------------------------

#[test]
fn allowed_names_load() {
    let cfg = load(&with_pass_env("\"MY_TOOL_TOKEN\", \"CI_NODE_INDEX\""))
        .expect("allowed names must load");
    let sb = cfg.sandbox();
    assert_eq!(
        sb.pass_env,
        vec!["MY_TOOL_TOKEN".to_string(), "CI_NODE_INDEX".to_string()]
    );
}

#[test]
fn empty_pass_env_loads() {
    let cfg = load(&with_pass_env("")).expect("empty pass_env must load");
    assert!(cfg.sandbox().pass_env.is_empty());
}

// ---------------------------------------------------------------------------
// Conditional reserved keys + worker-key route (slice 1, #710)
// ---------------------------------------------------------------------------

/// The three conditional canonical names are reserved in
/// `pass_env` (collision guard, name-based).
#[test]
fn conditional_reserved_keys_rejected() {
    for name in [
        "CADUCEUS_SANDBOX_MODEL",
        "CADUCEUS_SANDBOX_BASE_URL",
        "CADUCEUS_SANDBOX_VERIFIER_MODEL",
    ] {
        assert_rejected_with(&with_pass_env(&format!("\"{name}\"")), name);
    }
}

/// Reserved by name regardless of stanza declaration state: even
/// with `sandbox.model` declared, the conditional name in
/// `pass_env` is refused.
#[test]
fn conditional_keys_rejected_even_when_declared() {
    let body = format!(
        "state_dir: \"__TMP__/state\"\n\
         sandbox:\n\
         \x20 image: \"{VALID_IMAGE}\"\n\
         \x20 model: \"declared-model\"\n\
         \x20 pass_env: [\"CADUCEUS_SANDBOX_MODEL\"]\n"
    );
    assert_rejected_with(&body, "CADUCEUS_SANDBOX_MODEL");
}

/// Host LLM names stay denied — no carve-out for the worker leg.
#[test]
fn host_llm_keys_still_denied_in_pass_env() {
    for name in [
        "CADUCEUS_LLM_MODEL",
        "CADUCEUS_LLM_API_KEY",
        "CADUCEUS_LLM_BASE_URL",
    ] {
        assert_rejected_with(&with_pass_env(&format!("\"{name}\"")), name);
    }
}

/// The worker key name passes the deny union and loads when its
/// value differs from the host key (dedicated-key leg).
#[test]
fn worker_llm_key_name_allowed_when_distinct() {
    temp_env::with_var("CADUCEUS_LLM_API_KEY", Some("host-key-value"), || {
        temp_env::with_var(
            "CADUCEUS_WORKER_LLM_API_KEY",
            Some("worker-key-value"),
            || {
                let cfg = load(&with_pass_env("\"CADUCEUS_WORKER_LLM_API_KEY\""))
                    .expect("distinct worker key must load");
                assert_eq!(
                    cfg.sandbox().pass_env,
                    vec!["CADUCEUS_WORKER_LLM_API_KEY".to_string()]
                );
            },
        )
    });
}

/// Host-key reuse (operator direction; removes the former C3
/// distinct-key hard refusal): worker key equal to the host key
/// loads normally — one shared key is the supported setup.
#[test]
fn worker_key_equal_to_host_key_loads() {
    temp_env::with_var("CADUCEUS_LLM_API_KEY", Some("shared-secret-value"), || {
        temp_env::with_var(
            "CADUCEUS_WORKER_LLM_API_KEY",
            Some("shared-secret-value"),
            || {
                let cfg = load(&with_pass_env("\"CADUCEUS_WORKER_LLM_API_KEY\""))
                    .expect("equal worker/host keys must load (host-key reuse)");
                assert_eq!(
                    cfg.sandbox().pass_env,
                    vec!["CADUCEUS_WORKER_LLM_API_KEY".to_string()]
                );
            },
        )
    });
}

/// Host-key reuse copy source: worker key unset with the host
/// key set loads (the resolver copies the host value into the
/// worker slot at resolve time; pinning that copy lives in
/// `sandbox_spec_env_test.rs`).
#[test]
fn worker_key_unset_with_host_key_set_loads() {
    temp_env::with_var("CADUCEUS_LLM_API_KEY", Some("host-key-value"), || {
        temp_env::with_var("CADUCEUS_WORKER_LLM_API_KEY", None::<&str>, || {
            load(&with_pass_env("\"CADUCEUS_WORKER_LLM_API_KEY\""))
                .expect("worker unset + host set must load (copy source present)");
        })
    });
}

/// Both sources absent: load fails loud, naming both variables
/// and carrying-side set requirement — never either value (there
/// is none to leak). Empty counts as unset, matching the
/// resolver. Without the worker key in `pass_env` the same
/// daemon environment loads normally.
#[test]
fn worker_key_refused_when_both_keys_unset() {
    for (host, worker) in [
        (None::<&str>, None::<&str>),
        (Some(""), None::<&str>),
        (None::<&str>, Some("")),
        (Some(""), Some("")),
    ] {
        temp_env::with_var("CADUCEUS_LLM_API_KEY", host, || {
            temp_env::with_var("CADUCEUS_WORKER_LLM_API_KEY", worker, || {
                let err = load(&with_pass_env("\"CADUCEUS_WORKER_LLM_API_KEY\""))
                    .expect_err("both keys unset must be refused at load");
                match &err {
                    CaduceusError::Config(msg) => {
                        assert!(
                            msg.contains("CADUCEUS_WORKER_LLM_API_KEY"),
                            "error must name the worker key: {msg}"
                        );
                        assert!(
                            msg.contains("CADUCEUS_LLM_API_KEY"),
                            "error must name the host key: {msg}"
                        );
                        assert!(
                            msg.contains("requires"),
                            "error must state what load requires: {msg}"
                        );
                    }
                    other => panic!("expected CaduceusError::Config; got: {other:?}"),
                }
                load(&with_pass_env("")).expect("no worker-key entry: both-unset must not fire");
            })
        });
    }
}

/// Host key unset ⇒ loads (the dedicated worker value stands alone).
#[test]
fn worker_key_loads_when_host_key_unset() {
    temp_env::with_var("CADUCEUS_LLM_API_KEY", None::<&str>, || {
        temp_env::with_var(
            "CADUCEUS_WORKER_LLM_API_KEY",
            Some("worker-only-value"),
            || {
                load(&with_pass_env("\"CADUCEUS_WORKER_LLM_API_KEY\""))
                    .expect("host key unset must load");
            },
        )
    });
}

/// The presence guard fires only when the worker key is in play:
/// equal env values with an empty `pass_env` load normally.
#[test]
fn equal_values_load_when_worker_key_not_passed_env() {
    temp_env::with_var("CADUCEUS_LLM_API_KEY", Some("shared-secret-value"), || {
        temp_env::with_var(
            "CADUCEUS_WORKER_LLM_API_KEY",
            Some("shared-secret-value"),
            || {
                load(&with_pass_env(""))
                    .expect("presence guard must not fire without pass_env entry");
            },
        )
    });
}

#[test]
fn worker_key_presence_uses_captured_raw_env_snapshot() {
    let dir = tempfile::tempdir().expect("tempdir");
    let yaml = with_pass_env("\"CADUCEUS_WORKER_LLM_API_KEY\"")
        .replace("__TMP__", &dir.path().to_string_lossy());
    let path = dir.path().join("config.yaml");
    std::fs::write(&path, &yaml).expect("write config");
    let raw = caduceus::infra::config::load::load_raw_from(&path).expect("parse raw");

    // Even when live process env has the key, an empty RawEnv snapshot must fail.
    temp_env::with_var(
        "CADUCEUS_WORKER_LLM_API_KEY",
        Some("live-process-key"),
        || {
            let err = Config::from_raw(raw.clone(), &LoadContext::default())
                .expect_err("empty RawEnv snapshot must fail regardless of live process env");
            assert!(err.to_string().contains("CADUCEUS_WORKER_LLM_API_KEY"));
        },
    );

    // Conversely, when live process env lacks both keys, a populated RawEnv snapshot loads.
    temp_env::with_var("CADUCEUS_WORKER_LLM_API_KEY", None::<&str>, || {
        temp_env::with_var("CADUCEUS_LLM_API_KEY", None::<&str>, || {
            let env = RawEnv {
                caduceus_worker_llm_api_key: Some("snapshot-key".to_string()),
                ..RawEnv::default()
            };
            Config::from_raw(raw.clone(), &LoadContext { env })
                .expect("populated RawEnv snapshot must succeed even when live env is unset");
        })
    });
}
