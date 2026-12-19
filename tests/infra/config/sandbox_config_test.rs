//! Unit and regression tests for the authoritative `sandbox:` config
//! section (sandbox-config spec scenarios).
//!
//! Two error channels are exercised:
//!
//! * **serde** (YAML-parse time) — unknown enum values (`engine`,
//!   `network`, `pull_policy`), unknown fields (top-level removed
//!   prototype keys, unknown keys inside `sandbox:`), and negative u64
//!   resources. These surface as `CaduceusError::Yaml` carrying the
//!   serde message.
//! * **`Config::from_raw`** — range validations (image regex, resource
//!   floors, zero timeouts, `cpus` non-finite). These surface as
//!   `CaduceusError::Config` with the aggregated messages.
//!
//! Tests assert on message *content*, never on the `CaduceusError`
//! variant, for the serde-side cases (serde_yaml 0.9 does not embed
//! the field path in nested errors).

use caduceus::executor::SandboxEngine;
use caduceus::infra::config::{
    Config, OciPullPolicy, SandboxConfig, SandboxNetwork, SandboxResources,
};
use caduceus::infra::error::CaduceusError;

const VALID_IMAGE: &str =
    "caduceus-worker@sha256:0000000000000000000000000000000000000000000000000000000000000000";

/// Write a standalone config body (with `__TMP__` expanded to the
/// tempdir path) and load it through the canonical `Config::load_from`
/// chain: YAML → `RawConfig` → `Config::from_raw`.
fn load(body: &str) -> Result<Config, CaduceusError> {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("config.yaml");
    let body = body.replace("__TMP__", &dir.path().to_string_lossy());
    std::fs::write(&path, body).expect("write config");
    Config::load_from(&path)
}

/// Body prefix shared by every test: a valid TrustedHost base plus a
/// `sandbox:` section with the given body.
fn with_sandbox(sandbox_body: &str) -> String {
    format!(
        "worker_command: [\"python3\", \"/tmp/bridge.py\"]\n\
         state_dir: \"__TMP__/state\"\n\
         reduced_containment_acknowledged: true\n\
         {sandbox_body}"
    )
}

fn trusted_host_base() -> &'static str {
    "worker_command: [\"python3\", \"/tmp/bridge.py\"]\n\
     state_dir: \"__TMP__/state\"\n\
     reduced_containment_acknowledged: true\n"
}

// ---------------------------------------------------------------------------
// 10.1 — from_raw success paths (spec: defaulted and explicit full parse)
// ---------------------------------------------------------------------------

#[test]
fn defaulted_sandbox_parses_with_table_defaults() {
    let cfg = load(&with_sandbox(&format!(
        "sandbox:\n  image: \"{VALID_IMAGE}\"\n"
    )))
    .expect("defaulted sandbox must load");
    let sb = cfg.sandbox();
    assert_eq!(sb.engine, SandboxEngine::Docker);
    assert_eq!(sb.pull_policy, OciPullPolicy::IfMissing);
    assert_eq!(sb.resources.cpus, 2.0);
    assert_eq!(sb.resources.memory_mb, 2048);
    assert_eq!(sb.resources.pids, 256);
    assert_eq!(sb.resources.tmpfs_mb, 256);
    assert_eq!(sb.resources.shm_mb, 64);
    assert_eq!(sb.network, SandboxNetwork::None);
    assert!(sb.pass_env.is_empty());
    assert_eq!(sb.stop_timeout_seconds, 10);
    assert_eq!(sb.kill_timeout_seconds, 5);
    assert_eq!(sb.reconcile_timeout_seconds, 60);
    assert_eq!(sb.reserved_host_disk_mb, 2048);
}

#[test]
fn explicit_full_sandbox_parses_to_given_values() {
    let cfg = load(&with_sandbox(
        "executor_mode: oci\n\
         sandbox:\n\
         \x20 engine: podman\n\
         \x20 image: \"caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"\n\
         \x20 pull_policy: always\n\
         \x20 resources: { cpus: 4.0, memory_mb: 4096, pids: 512, tmpfs_mb: 512, shm_mb: 128 }\n\
         \x20 network: none\n\
         \x20 pass_env: [\"HTTP_PROXY\", \"NO_PROXY\"]\n\
         \x20 stop_timeout_seconds: 30\n\
         \x20 kill_timeout_seconds: 15\n\
         \x20 reconcile_timeout_seconds: 120\n\
         \x20 reserved_host_disk_mb: 8192\n",
    ))
    .expect("explicit full sandbox must load");
    let sb = cfg.sandbox();
    assert_eq!(sb.engine, SandboxEngine::Podman);
    assert_eq!(
        sb.image,
        "caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
    );
    assert_eq!(sb.pull_policy, OciPullPolicy::Always);
    assert_eq!(sb.resources.cpus, 4.0);
    assert_eq!(sb.resources.memory_mb, 4096);
    assert_eq!(sb.resources.pids, 512);
    assert_eq!(sb.resources.tmpfs_mb, 512);
    assert_eq!(sb.resources.shm_mb, 128);
    // Closed two-variant network model: `none` (loopback-only
    // default) or `unrestricted` (engine default isolated bridge).
    assert_eq!(sb.network, SandboxNetwork::None);
    assert_eq!(
        sb.pass_env,
        vec!["HTTP_PROXY".to_string(), "NO_PROXY".to_string()]
    );
    assert_eq!(sb.stop_timeout_seconds, 30);
    assert_eq!(sb.kill_timeout_seconds, 15);
    assert_eq!(sb.reconcile_timeout_seconds, 120);
    assert_eq!(sb.reserved_host_disk_mb, 8192);
}

// ---------------------------------------------------------------------------
// 10.2 — sandbox.image rejections (spec scenarios)
// ---------------------------------------------------------------------------

fn assert_image_rejected(image: &str, expected_fragment: &str) {
    let err = load(&with_sandbox(&format!("sandbox:\n  image: {image}\n")))
        .expect_err("invalid sandbox.image must be rejected");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("sandbox.image"),
        "error must name sandbox.image; got: {msg}"
    );
    assert!(
        msg.contains(expected_fragment),
        "error must contain {expected_fragment:?}; got: {msg}"
    );
}

#[test]
fn tag_only_image_reference_rejected() {
    assert_image_rejected("\"caduceus-worker:latest\"", "name@sha256:<64 hex>");
}

#[test]
fn empty_image_reference_rejected() {
    assert_image_rejected("\"\"", "must not be empty");
}

#[test]
fn non_sha256_digest_rejected() {
    assert_image_rejected(
        "\"caduceus-worker@sha512:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"",
        "must use the sha256 algorithm",
    );
}

#[test]
fn short_digest_rejected() {
    assert_image_rejected(
        "\"caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"",
        "must be exactly 64 hex chars",
    );
}

#[test]
fn overlong_digest_rejected() {
    let long = "a".repeat(128);
    assert_image_rejected(
        &format!("\"caduceus-worker@sha256:{long}\""),
        "must be exactly 64 hex chars",
    );
}

#[test]
fn registry_paths_and_ports_are_valid_immutable_references() {
    for image in [
        "worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "registry.example/worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "registry.example:5000/ns/worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    ] {
        load(&with_sandbox(&format!("sandbox:\n  image: \"{image}\"\n")))
            .expect("digest-pinned registry reference should load");
    }
}

#[test]
fn tagged_image_reference_is_rejected_even_with_a_digest_suffix() {
    assert_image_rejected(
        "\"registry.example/worker:latest@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"",
        "name@sha256:<64 hex>",
    );
}

// ---------------------------------------------------------------------------
// 10.3 — serde enum rejections (surface from serde, not from_raw)
// ---------------------------------------------------------------------------

fn load_sandbox_line(key_value: &str) -> Result<Config, CaduceusError> {
    load(&with_sandbox(&format!("sandbox:\n  {key_value}\n")))
}

#[test]
fn unknown_engine_value_rejected() {
    let err = load_sandbox_line(&format!(
        "image: \"{VALID_IMAGE}\"\n  engine: \"containerd\""
    ))
    .expect_err("unknown engine must be rejected");
    let msg = err.to_string();
    assert!(msg.contains("unknown variant"), "got: {msg}");
    assert!(msg.contains("containerd"), "got: {msg}");
    assert!(
        msg.contains("docker") && msg.contains("podman"),
        "allowed values must be listed; got: {msg}"
    );
}

#[test]
fn unknown_network_value_rejected() {
    let err = load_sandbox_line(&format!(
        "image: \"{VALID_IMAGE}\"\n  network: \"filtered\""
    ))
    .expect_err("unknown network must be rejected");
    let msg = err.to_string();
    assert!(msg.contains("unknown variant"), "got: {msg}");
    assert!(msg.contains("filtered"), "got: {msg}");
    // The closed two-variant set: only `none` and `unrestricted` are
    // allowed values.
    assert!(
        msg.contains("none") && msg.contains("unrestricted"),
        "allowed values must list `none` and `unrestricted`; got: {msg}"
    );
}

/// `network: host` (and every other non-`none`/`unrestricted` token)
/// fails at serde parse time as an unknown variant — host networking
/// is structurally unrepresentable (SAN-NET-5).
#[test]
fn host_network_rejected() {
    let err = load_sandbox_line(&format!("image: \"{VALID_IMAGE}\"\n  network: host"))
        .expect_err("network: host must be rejected");
    let msg = err.to_string();
    assert!(msg.contains("unknown variant"), "got: {msg}");
    assert!(msg.contains("host"), "got: {msg}");
}

/// `network: unrestricted` parses to `SandboxNetwork::Unrestricted`
/// and round-trips through `resolve()` into `NetworkMode::Unrestricted`
/// (SAN-NET-5). It maps to the engine's default isolated bridge
/// (NAT'd outbound egress) — never host networking.
#[test]
fn unrestricted_network_accepted() {
    use caduceus::executor::sandbox_spec::{resolve, NetworkMode};

    #[path = "../../executor/support/mod.rs"]
    mod support;

    let dir = tempfile::tempdir().expect("tempdir");
    let body = format!(
        "worker_command: [\"python3\", \"/tmp/bridge.py\"]\n\
         state_dir: \"{}/state\"\n\
         workdir_base: \"{}/projects\"\n\
         reduced_containment_acknowledged: true\n\
         sandbox:\n\
         \x20 image: \"{VALID_IMAGE}\"\n\
         \x20 network: unrestricted\n",
        dir.path().display(),
        dir.path().display()
    );
    let path = dir.path().join("config.yaml");
    std::fs::write(&path, body).expect("write config");
    let cfg = Config::load_from(&path).expect("network: unrestricted must parse");
    assert_eq!(cfg.sandbox().network, SandboxNetwork::Unrestricted);

    // Round-trip: the resolved spec carries NetworkMode::Unrestricted.
    let worktree = cfg.workdir_base.join("owner").join("repo").join("run-001");
    let runtime = support::runtime_facts(&cfg, "run-001", &worktree);
    let spec =
        resolve(cfg.sandbox(), &runtime, &support::executor_spec(&runtime)).expect("must resolve");
    assert_eq!(spec.network(), NetworkMode::Unrestricted);
}

#[test]
fn unknown_pull_policy_value_rejected() {
    let err = load_sandbox_line(&format!(
        "image: \"{VALID_IMAGE}\"\n  pull_policy: \"missing\""
    ))
    .expect_err("unknown pull_policy must be rejected");
    let msg = err.to_string();
    assert!(msg.contains("unknown variant"), "got: {msg}");
    assert!(
        msg.contains("never") && msg.contains("if_missing") && msg.contains("always"),
        "allowed values must be listed; got: {msg}"
    );
}

// ---------------------------------------------------------------------------
// 10.4 — from_raw range rejections + zero-floor successes
// ---------------------------------------------------------------------------

#[test]
fn zero_stop_timeout_rejected() {
    let err = load(&with_sandbox(&format!(
        "sandbox:\n  image: \"{VALID_IMAGE}\"\n  stop_timeout_seconds: 0\n"
    )))
    .expect_err("zero stop timeout must be rejected");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("sandbox.stop_timeout_seconds") && msg.contains("> 0"),
        "got: {msg}"
    );
}

#[test]
fn zero_kill_timeout_rejected() {
    let err = load(&with_sandbox(&format!(
        "sandbox:\n  image: \"{VALID_IMAGE}\"\n  kill_timeout_seconds: 0\n"
    )))
    .expect_err("zero kill timeout must be rejected");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("sandbox.kill_timeout_seconds") && msg.contains("> 0"),
        "got: {msg}"
    );
}

#[test]
fn zero_reconcile_timeout_rejected() {
    let err = load(&with_sandbox(&format!(
        "sandbox:\n  image: \"{VALID_IMAGE}\"\n  reconcile_timeout_seconds: 0\n"
    )))
    .expect_err("zero reconcile timeout must be rejected");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("sandbox.reconcile_timeout_seconds") && msg.contains("> 0"),
        "got: {msg}"
    );
}

#[test]
fn cpus_below_floor_rejected() {
    let err = load(&with_sandbox(&format!(
        "sandbox:\n  image: \"{VALID_IMAGE}\"\n  resources: {{ cpus: 0.1 }}\n"
    )))
    .expect_err("cpus below 0.25 floor must be rejected");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("sandbox.resources.cpus") && msg.contains(">= 0.25"),
        "got: {msg}"
    );
}

#[test]
fn cpus_non_finite_rejected() {
    // YAML `.nan` parses to f64 NaN, which would slip a `<` comparison
    // — the non-finite check must reject it before the floor check.
    let err = load(&with_sandbox(&format!(
        "sandbox:\n  image: \"{VALID_IMAGE}\"\n  resources: {{ cpus: .nan }}\n"
    )))
    .expect_err("non-finite cpus must be rejected");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("sandbox.resources.cpus") && msg.contains(">= 0.25"),
        "got: {msg}"
    );
}

#[test]
fn memory_mb_below_floor_rejected() {
    let err = load(&with_sandbox(&format!(
        "sandbox:\n  image: \"{VALID_IMAGE}\"\n  resources: {{ memory_mb: 32 }}\n"
    )))
    .expect_err("memory_mb below 64 floor must be rejected");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("sandbox.resources.memory_mb") && msg.contains(">= 64"),
        "got: {msg}"
    );
}

#[test]
fn pids_below_floor_rejected() {
    let err = load(&with_sandbox(&format!(
        "sandbox:\n  image: \"{VALID_IMAGE}\"\n  resources: {{ pids: 8 }}\n"
    )))
    .expect_err("pids below 16 floor must be rejected");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("sandbox.resources.pids") && msg.contains(">= 16"),
        "got: {msg}"
    );
}

/// `tmpfs_mb: 0` is rejected: `--tmpfs /tmp:size=0m` lets the engine
/// apply its DEFAULT size (Docker: effectively unbounded), which
/// would silently weaken the bounded-tmpfs baseline.
#[test]
fn tmpfs_mb_below_floor_rejected() {
    let err = load(&with_sandbox(&format!(
        "sandbox:\n  image: \"{VALID_IMAGE}\"\n  resources: {{ tmpfs_mb: 0 }}\n"
    )))
    .expect_err("tmpfs_mb 0 must be rejected");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("sandbox.resources.tmpfs_mb") && msg.contains(">= 1"),
        "got: {msg}"
    );
}

/// `shm_mb: 0` is rejected for the same reason.
#[test]
fn shm_mb_below_floor_rejected() {
    let err = load(&with_sandbox(&format!(
        "sandbox:\n  image: \"{VALID_IMAGE}\"\n  resources: {{ shm_mb: 0 }}\n"
    )))
    .expect_err("shm_mb 0 must be rejected");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("sandbox.resources.shm_mb") && msg.contains(">= 1"),
        "got: {msg}"
    );
}

/// `reserved_host_disk_mb: 0` parses and DISABLES the disk-pressure
/// watchdog (no sampling, no enforcement) —.
#[test]
fn reserved_host_disk_mb_zero_parses_watchdog_disabled() {
    let cfg = load(&with_sandbox(&format!(
        "sandbox:\n  image: \"{VALID_IMAGE}\"\n  reserved_host_disk_mb: 0\n"
    )))
    .expect("reserved_host_disk_mb 0 must parse (watchdog disabled)");
    assert_eq!(cfg.sandbox().reserved_host_disk_mb, 0);
    // The guard built from this config is disabled: it never refuses.
    use caduceus::infra::disk::DiskPressureGuard;
    let guard = DiskPressureGuard::from_config(&cfg);
    assert!(!guard.enabled());
    guard.refresh(&[caduceus::infra::disk::DiskSample {
        device_id: 1,
        free_bytes: 0,
        representative_path: cfg.state_dir.clone(),
    }]);
    guard
        .try_acquire_oci()
        .expect("disabled guard never refuses");
}

// ---------------------------------------------------------------------------
// 10.5 — nested deny_unknown_fields
// ---------------------------------------------------------------------------

#[test]
fn unknown_key_inside_sandbox_rejected() {
    let err = load(&with_sandbox(&format!(
        "sandbox:\n  image: \"{VALID_IMAGE}\"\n  bogus: 1\n"
    )))
    .expect_err("unknown key inside sandbox must be rejected");
    let msg = err.to_string();
    assert!(msg.contains("unknown field"), "got: {msg}");
    assert!(msg.contains("bogus"), "got: {msg}");
}

// ---------------------------------------------------------------------------
// 10.6 — obsolete prototype fields rejected (serde unknown-field errors)
// ---------------------------------------------------------------------------

#[test]
fn legacy_oci_image_digest_rejected() {
    let err = load(&format!(
        "{}oci_image_digest: \"sha256:0000000000000000000000000000000000000000000000000000000000000000\"\n",
        trusted_host_base()
    ))
    .expect_err("legacy oci_image_digest must be rejected");
    let msg = err.to_string();
    assert!(msg.contains("unknown field"), "got: {msg}");
    assert!(msg.contains("oci_image_digest"), "got: {msg}");
}

#[test]
fn legacy_network_profiles_rejected() {
    let err = load(&format!(
        "{}network_profiles:\n  isolated:\n    egress_allow: [\"10.0.0.0/8\"]\n",
        trusted_host_base()
    ))
    .expect_err("legacy network_profiles must be rejected");
    let msg = err.to_string();
    assert!(msg.contains("unknown field"), "got: {msg}");
    assert!(msg.contains("network_profiles"), "got: {msg}");
}

#[test]
fn legacy_upgrade_choice_rejected() {
    let err = load(&format!("{}upgrade_choice: chosen\n", trusted_host_base()))
        .expect_err("legacy upgrade_choice must be rejected");
    let msg = err.to_string();
    assert!(msg.contains("unknown field"), "got: {msg}");
    assert!(msg.contains("upgrade_choice"), "got: {msg}");
}

// ---------------------------------------------------------------------------
// 10.7 — TrustedHost seam unchanged
// ---------------------------------------------------------------------------

#[test]
fn trusted_host_config_loads_byte_identically_without_sandbox() {
    let state_dir = "__TMP__/var/lib/caduceus";
    let cfg = load(&format!(
        "executor_mode: trusted_host\n\
         worker_command: [\"/usr/local/bin/worker\"]\n\
         reduced_containment_acknowledged: true\n\
         state_dir: \"{state_dir}\"\n"
    ))
    .expect("TrustedHost config without sandbox must load");
    assert_eq!(
        cfg.executor_mode,
        caduceus::executor::ExecutorKind::TrustedHost
    );
    assert_eq!(
        cfg.worker_command,
        vec!["/usr/local/bin/worker".to_string()]
    );
    assert!(cfg.reduced_containment_acknowledged);
    assert!(
        cfg.state_dir
            .to_string_lossy()
            .ends_with("var/lib/caduceus"),
        "state_dir must equal the supplied value, got: {}",
        cfg.state_dir.display()
    );
    assert!(
        cfg.sandbox.is_none(),
        "sandbox must be None for TrustedHost"
    );
}

// ---------------------------------------------------------------------------
// 10.8 — OCI mode without sandbox section
// ---------------------------------------------------------------------------

#[test]
fn oci_mode_missing_sandbox_rejected() {
    let err = load(&format!("{}executor_mode: oci\n", trusted_host_base()))
        .expect_err("OCI mode without sandbox: must be rejected");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("sandbox") && msg.contains("sandbox.image"),
        "error must name the missing sandbox section and image; got: {msg}"
    );
}

// ---------------------------------------------------------------------------
// Support: prove the typed success path values for hand-built configs
// ---------------------------------------------------------------------------

#[test]
fn test_defaults_sandbox_is_some() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let cfg = Config::test_defaults(tmp.path());
    let sb: &SandboxConfig = cfg.sandbox();
    assert_eq!(sb.engine, SandboxEngine::Docker);
    assert_eq!(sb.pull_policy, OciPullPolicy::IfMissing);
    assert_eq!(
        sb.image,
        format!("placeholder/worker@sha256:{}", "0".repeat(64))
    );
    let res: &SandboxResources = &sb.resources;
    assert_eq!(res.cpus, 2.0);
    assert_eq!(res.memory_mb, 2048);
    assert_eq!(res.pids, 256);
    assert_eq!(res.tmpfs_mb, 256);
    assert_eq!(res.shm_mb, 64);
    assert_eq!(sb.network, SandboxNetwork::None);
    assert_eq!(sb.stop_timeout_seconds, 10);
    assert_eq!(sb.kill_timeout_seconds, 5);
    assert_eq!(sb.reconcile_timeout_seconds, 60);
    assert_eq!(sb.reserved_host_disk_mb, 2048);
}

// ---------------------------------------------------------------------------
// Declarative model fields (slice 1, #710)
// ---------------------------------------------------------------------------

fn with_model_fields(extra: &str) -> String {
    with_sandbox(&format!("sandbox:\n  image: \"{VALID_IMAGE}\"\n{extra}"))
}

fn assert_config_error_contains(body: &str, fragment: &str) {
    let err = load(body).expect_err("config must be rejected");
    match &err {
        CaduceusError::Config(msg) => assert!(
            msg.contains(fragment),
            "error {msg:?} must mention {fragment:?}"
        ),
        other => panic!("expected CaduceusError::Config; got: {other:?}"),
    }
}

/// All three fields absent ⇒ unset (serde Optionals), resolved
/// verifier unset.
#[test]
fn model_fields_absent_by_default() {
    let cfg = load(&with_model_fields("")).expect("fields absent must load");
    let sb = cfg.sandbox();
    assert_eq!(sb.model, None);
    assert_eq!(sb.base_url, None);
    assert_eq!(sb.verifier_model, None);
    assert_eq!(sb.resolved_verifier_model(), None);
}

/// Declared values store trimmed; `base_url` otherwise verbatim
/// (trailing slash kept — validation parses, storage/emission do
/// not normalize).
#[test]
fn declared_model_fields_store_trimmed_verbatim() {
    let cfg = load(&with_model_fields(
        "  model: \"  deepseek-chat  \"\n\
         \x20 verifier_model: \"verifier-x\"\n\
         \x20 base_url: \"https://api.example.ai/v1/\"\n",
    ))
    .expect("declared model fields must load");
    let sb = cfg.sandbox();
    assert_eq!(sb.model.as_deref(), Some("deepseek-chat"));
    assert_eq!(sb.verifier_model.as_deref(), Some("verifier-x"));
    assert_eq!(sb.resolved_verifier_model(), Some("verifier-x"));
    assert_eq!(sb.base_url.as_deref(), Some("https://api.example.ai/v1/"));
}

/// Verifier fallback: declared verifier wins, else `model`
/// (mirrors the host verifier→model fallback).
#[test]
fn verifier_model_falls_back_to_model() {
    let cfg = load(&with_model_fields("  model: \"m1\"\n")).expect("model must load");
    assert_eq!(cfg.sandbox().resolved_verifier_model(), Some("m1"));
}

/// Explicit-but-empty `model` is a load error naming the field
/// (never silently undeclared).
#[test]
fn empty_model_rejected() {
    for value in ["\"\"", "\"   \""] {
        assert_config_error_contains(
            &with_model_fields(&format!("  model: {value}\n")),
            "sandbox.model",
        );
    }
}

/// `verifier_model` without `model` errors, naming the
/// dependency.
#[test]
fn verifier_without_model_rejected() {
    let body = with_model_fields("  verifier_model: \"v1\"\n");
    let err = load(&body).expect_err("verifier-only must be rejected");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("verifier_model") && msg.contains("sandbox.model"),
        "error must name verifier_model and its sandbox.model dependency; got: {msg}"
    );
}

/// Explicit-but-empty `verifier_model` is a load error.
#[test]
fn empty_verifier_model_rejected() {
    assert_config_error_contains(
        &with_model_fields("  model: \"m1\"\n  verifier_model: \"\"\n"),
        "sandbox.verifier_model",
    );
}

/// Base-URL acceptance matrix (slice 1): https anywhere, http
/// only loopback/private hosts; stored verbatim.
#[test]
fn base_url_acceptance_matrix() {
    for value in [
        "https://api.experientiallabs.ai/v1",
        "https://api.example.ai",
        "https://api.example.ai/v1/",
        "http://127.0.0.1:8080/v1",
        "http://[::1]:8080",
        "http://localhost:11434/v1",
        "http://192.168.1.20/v1",
        "http://169.254.1.20/v1",
        "http://printer.local/v1",
        "http://gw.lan:8080/v1",
        "http://svc.internal/v1",
        "http://nas.home/v1",
    ] {
        let cfg = load(&with_model_fields(&format!("  base_url: {value:?}\n")))
            .unwrap_or_else(|e| panic!("base_url {value:?} must load; got: {e:?}"));
        assert_eq!(cfg.sandbox().base_url.as_deref(), Some(value));
    }
}

/// Base-URL refusal matrix (slice 1): public http, non-http(s),
/// userinfo, query, fragment, endpoint-path suffix (incl.
/// trailing-slash variant), empty, whitespace, unparseable —
/// every refusal names `sandbox.base_url`.
#[test]
fn base_url_refusal_matrix() {
    for value in [
        "http://api.example.com/v1",
        "ftp://api.example.ai/v1",
        "https://user:pass@api.example.ai/v1",
        "https://api.example.ai/v1?x=1",
        "https://api.example.ai/v1#frag",
        "https://api.example.ai/v1/chat/completions",
        "https://api.example.ai/v1/chat/completions/",
        "",
        "   ",
        "not a url",
    ] {
        assert_config_error_contains(
            &with_model_fields(&format!("  base_url: {value:?}\n")),
            "sandbox.base_url",
        );
    }
}

/// Round-trip: absent Optionals serialize absent (never null);
/// declared values survive a JSON round-trip.
#[test]
fn model_fields_roundtrip_absent_not_null() {
    let cfg = load(&with_model_fields("")).expect("must load");
    let json = serde_json::to_string(cfg.sandbox()).expect("serialize sandbox");
    assert!(
        !json.contains("\"model\""),
        "absent model must not serialize: {json}"
    );
    assert!(
        !json.contains("\"base_url\""),
        "absent base_url must not serialize: {json}"
    );
    assert!(
        !json.contains("\"verifier_model\""),
        "absent verifier_model must not serialize: {json}"
    );
    assert!(!json.contains("null"), "no nulls in sandbox JSON: {json}");

    let cfg = load(&with_model_fields(
        "  model: \"m1\"\n  base_url: \"https://api.example.ai/v1\"\n",
    ))
    .expect("must load");
    let json = serde_json::to_string(cfg.sandbox()).expect("serialize sandbox");
    let parsed: SandboxConfig = serde_json::from_str(&json).expect("sandbox JSON must parse");
    assert_eq!(parsed.model.as_deref(), Some("m1"));
    assert_eq!(
        parsed.base_url.as_deref(),
        Some("https://api.example.ai/v1")
    );
    assert_eq!(parsed.verifier_model, None);
    assert_eq!(parsed.resolved_verifier_model(), Some("m1"));
}

/// Image-pin form is digest-only, pinned deliberately (slice 1):
/// `name@sha256:<64hex>` loads; tag forms are load errors.
#[test]
fn image_pin_is_digest_only() {
    let hex64 = "a".repeat(64);
    let ok_image = format!("worker@sha256:{hex64}");
    load(&with_sandbox(&format!(
        "sandbox:\n  image: \"{ok_image}\"\n"
    )))
    .expect("digest-only pin must load");
    for image in [
        format!("worker:v1@sha256:{hex64}"),
        "worker:v1".to_string(),
        "worker:latest".to_string(),
    ] {
        assert_config_error_contains(
            &with_sandbox(&format!("sandbox:\n  image: \"{image}\"\n")),
            "sandbox.image",
        );
    }
}

/// Model shape reuses the host `validate_model_shape` gate
/// (auto-review disposition): embedded whitespace/control and
/// over-length ids refuse at load, naming the field — never a
/// mid-run env-file failure.
#[test]
fn model_fields_shape_validated() {
    let bad_values = [
        "deep seek".to_string(),
        "m1\nX=1".to_string(),
        "m1\tX".to_string(),
        "a".repeat(257),
    ];
    for value in &bad_values {
        assert_config_error_contains(
            &with_model_fields(&format!("  model: {value:?}\n")),
            "sandbox.model",
        );
        assert_config_error_contains(
            &with_model_fields(&format!("  model: \"m1\"\n  verifier_model: {value:?}\n")),
            "sandbox.verifier_model",
        );
    }
    // `base_url`: the URL parser strips tabs/newlines, so the
    // stored-verbatim shape is guarded at load instead.
    assert_config_error_contains(
        &with_model_fields(&format!(
            "  base_url: {:?}\n",
            "https://api.example.ai/v1\nX=1"
        )),
        "sandbox.base_url",
    );
}

/// Credential/query material in a refused `base_url` never echoes
/// into the load error (userinfo-check, query-check, and
/// parse-failure branches alike).
#[test]
fn base_url_errors_never_echo_credentials() {
    for (value, forbidden) in [
        ("https://user:pass@api.example.ai/v1", "user:pass"),
        ("https://user:pass@api.example.ai:99999/v1", "user:pass"),
        ("https://api.example.ai/v1?token=supersecret", "supersecret"),
        ("mysecret:pass@api.example.ai/v1", "mysecret"),
    ] {
        let err = load(&with_model_fields(&format!("  base_url: {value:?}\n")))
            .expect_err("credential/query-bearing base_url must be refused");
        let msg = format!("{err:?}");
        assert!(
            msg.contains("sandbox.base_url"),
            "error must name the field: {msg}"
        );
        assert!(
            !msg.contains(forbidden),
            "error must never echo {forbidden:?}: {msg}"
        );
        assert!(
            !msg.contains(value),
            "error must never echo the raw URL: {msg}"
        );
    }
}

/// Declared-but-invalid `model` reports only its own field error;
/// the verifier dependency error fires solely when `model` is
/// absent (auto-review gen=5 disposition).
#[test]
fn invalid_model_does_not_trigger_dependency_error() {
    let err = load(&with_model_fields(
        "  model: \"\"\n  verifier_model: \"v1\"\n",
    ))
    .expect_err("empty model must be refused");
    let msg = format!("{err:?}");
    assert!(
        msg.contains("sandbox.model must not be empty"),
        "error must name the empty-model field fault: {msg}"
    );
    assert!(
        !msg.contains("requires sandbox.model"),
        "dependency error must not fire for a declared model: {msg}"
    );
}
