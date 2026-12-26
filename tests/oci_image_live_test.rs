//! Opt-in live OCI image tests.
//!
//! Every test is `#[ignore]`d by default so plain CI reports honest skips
//! rather than vacuous passes. When invoked with `--ignored`, each test
//! fails closed unless `CADUCEUS_OCI_LIVE` selects its engine (`docker`,
//! `podman`, or `1`), `CADUCEUS_LIVE_TEST_IMAGE` is a digest-pinned
//! reference, the engine daemon is reachable, and image acquisition
//! succeeds.
//!
//! Docker/Podman image command differences remain confined to
//! `OciImageAdapter`; these live cases share the same acquisition path.

use std::path::PathBuf;
use std::process::Command;

use caduceus::executor::oci_engine::{NormalizedImage, OciImageAdapter};
use caduceus::executor::oci_image::{ensure_image_with_adapter, verify_digest};
use caduceus::executor::oci_platform::{host_platform, HostPlatform};
use caduceus::executor::SandboxEngine;
use caduceus::infra::config::OciPullPolicy;
use caduceus::infra::error::CaduceusError;
use serde_json::Value;
use tempfile::TempDir;

fn require_selected(engine: SandboxEngine) {
    let bin = engine.binary_name();
    match std::env::var("CADUCEUS_OCI_LIVE").ok().as_deref() {
        Some("1") => {}
        Some(value) if value == bin => {}
        other => panic!(
            "live {bin} image test requires CADUCEUS_OCI_LIVE={bin} (or 1), got {other:?}; \
             filter by `{bin}_tier_` when running a single engine"
        ),
    }
}

fn require_configured_image() -> String {
    let reference = std::env::var("CADUCEUS_LIVE_TEST_IMAGE").expect(
        "CADUCEUS_LIVE_TEST_IMAGE must be set to a digest-pinned image for live OCI image tests",
    );
    assert!(
        reference.contains("@sha256:"),
        "CADUCEUS_LIVE_TEST_IMAGE must be digest-pinned, got: {reference}"
    );
    reference
}

fn require_engine_available(engine: SandboxEngine) {
    let format = match engine {
        SandboxEngine::Docker => "{{.SecurityOptions}}",
        SandboxEngine::Podman => "{{.Host.Security.Rootless}}",
    };
    let bin = engine.binary_name();
    let output = Command::new(bin)
        .args(["info", "--format", format])
        .output()
        .unwrap_or_else(|e| panic!("{bin} daemon probe failed to spawn: {e}"));
    assert!(
        output.status.success(),
        "{bin} daemon is unavailable (status {:?}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

struct LiveRun {
    _temp: TempDir,
    run_dir: PathBuf,
    image: NormalizedImage,
    image_ref: String,
    engine: SandboxEngine,
}

async fn acquire(engine: SandboxEngine, label: &str) -> LiveRun {
    require_selected(engine);
    require_engine_available(engine);
    let image_ref = require_configured_image();
    let temp = tempfile::tempdir().expect("live test tempdir");
    let run_dir = temp.path().join(label);
    let image = ensure_image_with_adapter(
        OciImageAdapter::new(engine),
        engine,
        &image_ref,
        OciPullPolicy::IfMissing,
        &host_platform(),
        &run_dir,
        &format!("live-{label}"),
    )
    .await
    .unwrap_or_else(|error| panic!("live image acquisition failed: {error}"));
    LiveRun {
        _temp: temp,
        run_dir,
        image,
        image_ref,
        engine,
    }
}

fn assert_no_container(engine: SandboxEngine, run_id: &str) {
    let filter = format!("name={run_id}");
    let output = Command::new(engine.binary_name())
        .args(["ps", "-a", "--filter", &filter, "--format", "{{.ID}}"])
        .output()
        .expect("query live containers");
    assert!(output.status.success(), "container query failed");
    assert!(
        String::from_utf8_lossy(&output.stdout).trim().is_empty(),
        "verification failure must not create a container"
    );
}

async fn run_tier(engine: SandboxEngine, label: &str) {
    let run = acquire(engine, label).await;
    assert!(!run.image.id.is_empty());
    assert_no_container(run.engine, &format!("live-{label}"));
}

#[tokio::test]
#[ignore = "live Docker image test: set CADUCEUS_OCI_LIVE=docker|1 and CADUCEUS_LIVE_TEST_IMAGE=<digest-ref>"]
async fn docker_tier_pulls_a_real_digest_pinned_image() {
    run_tier(SandboxEngine::Docker, "docker-pull").await;
}

#[tokio::test]
#[ignore = "live Podman image test: set CADUCEUS_OCI_LIVE=podman|1 and CADUCEUS_LIVE_TEST_IMAGE=<digest-ref>"]
async fn podman_tier_pulls_a_real_digest_pinned_image() {
    run_tier(SandboxEngine::Podman, "podman-pull").await;
}

async fn wrong_digest_tier(engine: SandboxEngine, label: &str) {
    let run = acquire(engine, label).await;
    let base = run
        .image_ref
        .split_once('@')
        .map(|(base, _)| base)
        .expect("digest-pinned reference");
    let wrong_ref = format!("{base}@sha256:{}", "b".repeat(64));
    assert!(matches!(
        verify_digest(&run.image, &wrong_ref),
        Err(CaduceusError::OciImageDigestMismatch { .. })
    ));
    assert_no_container(run.engine, &format!("live-{label}"));
}

#[tokio::test]
#[ignore = "live Docker image test: set CADUCEUS_OCI_LIVE=docker|1 and CADUCEUS_LIVE_TEST_IMAGE=<digest-ref>"]
async fn docker_tier_rejects_a_wrong_digest_before_create() {
    wrong_digest_tier(SandboxEngine::Docker, "docker-digest").await;
}

#[tokio::test]
#[ignore = "live Podman image test: set CADUCEUS_OCI_LIVE=podman|1 and CADUCEUS_LIVE_TEST_IMAGE=<digest-ref>"]
async fn podman_tier_rejects_a_wrong_digest_before_create() {
    wrong_digest_tier(SandboxEngine::Podman, "podman-digest").await;
}

async fn arch_mismatch_tier(engine: SandboxEngine, label: &str) {
    let run = acquire(engine, label).await;
    let bad_host = HostPlatform {
        architecture: "unsupported-live-architecture".to_string(),
        variant: None,
    };
    let error = ensure_image_with_adapter(
        OciImageAdapter::new(engine),
        engine,
        &run.image_ref,
        OciPullPolicy::IfMissing,
        &bad_host,
        &run.run_dir,
        &format!("live-{label}-arch"),
    )
    .await
    .expect_err("wrong host architecture must abort");
    assert!(matches!(
        error,
        CaduceusError::OciImageArchitectureMismatch { .. }
    ));
    assert_no_container(run.engine, &format!("live-{label}"));
}

#[tokio::test]
#[ignore = "live Docker image test: set CADUCEUS_OCI_LIVE=docker|1 and CADUCEUS_LIVE_TEST_IMAGE=<digest-ref>"]
async fn docker_tier_rejects_an_architecture_mismatch_before_create() {
    arch_mismatch_tier(SandboxEngine::Docker, "docker-arch").await;
}

#[tokio::test]
#[ignore = "live Podman image test: set CADUCEUS_OCI_LIVE=podman|1 and CADUCEUS_LIVE_TEST_IMAGE=<digest-ref>"]
async fn podman_tier_rejects_an_architecture_mismatch_before_create() {
    arch_mismatch_tier(SandboxEngine::Podman, "podman-arch").await;
}

async fn provenance_tier(engine: SandboxEngine, label: &str) {
    let run = acquire(engine, label).await;
    let line =
        std::fs::read_to_string(run.run_dir.join("provenance.log")).expect("live provenance log");
    let record: Value = serde_json::from_str(line.lines().next().expect("provenance line"))
        .expect("provenance JSON");
    for field in [
        "reference",
        "resolved_id",
        "repo_digests",
        "policy",
        "engine",
        "mode",
        "timings",
    ] {
        assert!(
            !record[field].is_null(),
            "required provenance field {field}"
        );
    }
}

#[tokio::test]
#[ignore = "live Docker image test: set CADUCEUS_OCI_LIVE=docker|1 and CADUCEUS_LIVE_TEST_IMAGE=<digest-ref>"]
async fn docker_tier_records_provenance() {
    provenance_tier(SandboxEngine::Docker, "docker-provenance").await;
}

#[tokio::test]
#[ignore = "live Podman image test: set CADUCEUS_OCI_LIVE=podman|1 and CADUCEUS_LIVE_TEST_IMAGE=<digest-ref>"]
async fn podman_tier_records_provenance() {
    provenance_tier(SandboxEngine::Podman, "podman-provenance").await;
}
