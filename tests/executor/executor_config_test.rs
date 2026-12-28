//! Removed 2.x executor keys (`executor_mode`,
//! `reduced_containment_acknowledged`, `worker_command`, and
//! `worker_env_allowlist`) fail closed at parse time as unknown
//! serde fields, while a sandbox-only config loads cleanly.

use caduceus::infra::config::{Config, LoadContext, RawConfig, RawSandboxConfig};

fn ctx() -> LoadContext {
    LoadContext {
        ..Default::default()
    }
}

fn valid_sandbox() -> RawSandboxConfig {
    RawSandboxConfig {
        image: Some(
            "caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                .to_string(),
        ),
        ..Default::default()
    }
}

fn base_raw(tmp: &tempfile::TempDir) -> RawConfig {
    RawConfig {
        state_dir: Some(tmp.path().to_path_buf()),
        sandbox: Some(valid_sandbox()),
        ..Default::default()
    }
}

#[test]
fn sandbox_only_config_loads() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let cfg = Config::from_raw(base_raw(&tmp), &ctx()).expect("sandbox-only config must load");
    assert!(cfg.sandbox.is_some(), "sandbox section must resolve");
}

#[test]
fn removed_executor_keys_fail_as_unknown_fields() {
    for (yaml, key) in [
        ("executor_mode: trusted_host\n", "executor_mode"),
        ("executor_mode: oci\n", "executor_mode"),
        (
            "worker_command: [\"python3\", \"bridge.py\"]\n",
            "worker_command",
        ),
        ("worker_env_allowlist: [\"FOO\"]\n", "worker_env_allowlist"),
        (
            "reduced_containment_acknowledged: true\n",
            "reduced_containment_acknowledged",
        ),
    ] {
        let err = serde_yaml::from_str::<RawConfig>(yaml)
            .expect_err("removed key must fail serde deserialization");
        let msg = err.to_string();
        assert!(msg.contains("unknown field"), "got: {msg}");
        assert!(msg.contains(key), "got: {msg}");
    }
}

/// Without a sandbox section and without a `review:` block resolving
/// the in-process engine the config no longer loads; the in-process
/// engine is the only exemption.
#[test]
fn missing_sandbox_rejected() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let raw = RawConfig {
        state_dir: Some(tmp.path().to_path_buf()),
        ..Default::default()
    };
    let err = Config::from_raw(raw, &ctx()).expect_err("missing sandbox must be rejected");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("sandbox:` section with a valid `sandbox.image`"),
        "sandbox requirement must surface; got: {msg}"
    );
    assert!(
        msg.contains("the in-process review engine is the only exemption"),
        "exemption rationale must surface; got: {msg}"
    );
}

/// `Config::test_defaults` carries a sandbox section, so OCI-shaped
/// tests need no extra setup beyond it.
#[test]
fn test_defaults_has_sandbox() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let cfg = Config::test_defaults(tmp.path());
    assert!(cfg.sandbox.is_some());
}
