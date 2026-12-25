//! P6-4 (#959) executor-collapse pins: the `executor_mode`,
//! `reduced_containment_acknowledged`, `worker_command`, and
//! `worker_env_allowlist` config keys were deleted with the
//! TrustedHost executor. Each key now hard-fails `Config::from_raw`
//! with its named 3.0 migration message (the value
//! `executor_mode: trusted_host` keeps its special message), and a
//! sandbox-only config — the post-collapse default shape — loads
//! cleanly.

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

/// Default-flip pin (P6-4 acceptance): a sandbox-only config with
/// none of the deleted keys loads, and the resolved `Config`
/// carries the sandbox section.
#[test]
fn sandbox_only_config_loads() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let cfg = Config::from_raw(base_raw(&tmp), &ctx()).expect("sandbox-only config must load");
    assert!(cfg.sandbox.is_some(), "sandbox section must resolve");
}

/// `executor_mode: trusted_host` fails with the special-case
/// message naming the deletion.
#[test]
fn executor_mode_trusted_host_intercepted() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut raw = base_raw(&tmp);
    raw.executor_mode = Some(Some("trusted_host".to_string()));
    let err = Config::from_raw(raw, &ctx()).expect_err("trusted_host must be rejected");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("executor_mode: removed in 3.0 — trusted_host execution is deleted"),
        "special message must surface; got: {msg}"
    );
}

/// Any other `executor_mode` value fails with the generic removal
/// message for the key.
#[test]
fn executor_mode_any_value_intercepted() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut raw = base_raw(&tmp);
    raw.executor_mode = Some(Some("oci".to_string()));
    let err = Config::from_raw(raw, &ctx()).expect_err("executor_mode must be rejected");
    let msg = format!("{err:?}");
    assert!(
        msg.contains(
            "executor_mode: removed — the default in-process engine needs no `sandbox:` block"
        ),
        "generic removal message must surface; got: {msg}"
    );
}

/// `worker_command` is deleted with the host worker path.
#[test]
fn worker_command_intercepted() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut raw = base_raw(&tmp);
    raw.worker_command = Some(Some(vec!["python3".to_string(), "bridge.py".to_string()]));
    let err = Config::from_raw(raw, &ctx()).expect_err("worker_command must be rejected");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("worker_command: removed —"),
        "removal message must surface; got: {msg}"
    );
}

/// `worker_env_allowlist` is deleted; the daemon no longer copies a
/// parent-environment allowlist into any worker.
#[test]
fn worker_env_allowlist_intercepted() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut raw = base_raw(&tmp);
    raw.worker_env_allowlist = Some(Some(vec!["FOO".to_string()]));
    let err = Config::from_raw(raw, &ctx()).expect_err("worker_env_allowlist must be rejected");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("worker_env_allowlist: removed —"),
        "removal message must surface; got: {msg}"
    );
}

/// `reduced_containment_acknowledged` is deleted with the
/// reduced-containment mode.
#[test]
fn reduced_containment_intercepted() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let mut raw = base_raw(&tmp);
    raw.reduced_containment_acknowledged = Some(Some(true));
    let err = Config::from_raw(raw, &ctx()).expect_err("reduced_containment must be rejected");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("reduced_containment_acknowledged: removed —"),
        "removal message must surface; got: {msg}"
    );
}

/// Without a sandbox section (and without the in-process engine
/// exemption) the config no longer loads: 3.0 review is OCI-only.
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
        msg.contains("3.0 review is OCI-only"),
        "OCI-only rationale must surface; got: {msg}"
    );
}

/// `Config::test_defaults` carries a sandbox section, matching the
/// OCI-only world every loaded config now lives in.
#[test]
fn test_defaults_has_sandbox() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let cfg = Config::test_defaults(tmp.path());
    assert!(cfg.sandbox.is_some());
}
