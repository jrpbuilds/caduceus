//! Matrix for `auto_review.engine` (Phase 1 wiring, §2.5
//! flip): absent => `in_process` (the flipped default);
//! explicit `oci` stays selectable (permanent rollback) and
//! still requires the OCI executor; `in_process` accepted and
//! lifts the OCI-executor requirement (the in-process engine
//! needs no sandbox); unknown value => hard error; `oci`
//! engine under TrustedHost still rejected.

use caduceus::config::{Config, ReviewEngine};
use caduceus::infra::error::CaduceusError;

const VALID_IMAGE: &str =
    "caduceus-worker@sha256:0000000000000000000000000000000000000000000000000000000000000000";

fn load(body: &str) -> Result<Config, CaduceusError> {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("config.yaml");
    let body = body.replace("__TMP__", &dir.path().to_string_lossy());
    std::fs::write(&path, body).expect("write config");
    Config::load_from(&path)
}

fn oci_body(engine_line: &str) -> String {
    format!(
        "worker_command: [\"python3\", \"/tmp/bridge.py\"]\n\
         state_dir: \"__TMP__/state\"\n\
         reduced_containment_acknowledged: true\n\
         watched_repos: [\"owner/repo\"]\n\
         executor_mode: oci\n\
         sandbox:\n\
         \x20 image: \"{VALID_IMAGE}\"\n\
         auto_review:\n\
         \x20 enabled: true\n{engine_line}"
    )
}

fn oci_no_sandbox_body(engine_line: &str) -> String {
    format!(
        "worker_command: [\"python3\", \"/tmp/bridge.py\"]\n\
         state_dir: \"__TMP__/state\"\n\
         reduced_containment_acknowledged: true\n\
         watched_repos: [\"owner/repo\"]\n\
         executor_mode: oci\n\
         auto_review:\n\
         \x20 enabled: true\n{engine_line}"
    )
}

fn trusted_host_body(engine_line: &str) -> String {
    format!(
        "worker_command: [\"python3\", \"/tmp/bridge.py\"]\n\
         state_dir: \"__TMP__/state\"\n\
         reduced_containment_acknowledged: true\n\
         watched_repos: [\"owner/repo\"]\n\
         executor_mode: trusted_host\n\
         auto_review:\n\
         \x20 enabled: true\n{engine_line}"
    )
}

#[test]
fn absent_engine_defaults_to_in_process() {
    let cfg = load(&oci_body("")).expect("config loads");
    let ar = cfg.auto_review().expect("auto_review block present");
    assert_eq!(ar.engine, ReviewEngine::InProcess);
}

#[test]
fn explicit_oci_resolves() {
    let cfg = load(&oci_body("  engine: oci\n")).expect("config loads");
    let ar = cfg.auto_review().expect("auto_review block present");
    assert_eq!(ar.engine, ReviewEngine::Oci);
}

#[test]
fn in_process_resolves_and_needs_no_sandbox() {
    let cfg = load(&trusted_host_body("  engine: in_process\n"))
        .expect("in_process under TrustedHost loads without sandbox");
    let ar = cfg.auto_review().expect("auto_review block present");
    assert_eq!(ar.engine, ReviewEngine::InProcess);
}

#[test]
fn in_process_under_oci_executor_needs_no_sandbox() {
    // Spec M2: the default executor_mode is oci; an operator
    // following the docs ("needs no sandbox section") must
    // load. The TrustedHost case above alone missed this.
    let cfg = load(&oci_no_sandbox_body("  engine: in_process\n"))
        .expect("in_process under oci executor loads without sandbox");
    let ar = cfg.auto_review().expect("auto_review block present");
    assert_eq!(ar.engine, ReviewEngine::InProcess);
}

#[test]
fn oci_engine_under_trusted_host_still_rejected() {
    let err = load(&trusted_host_body("  engine: oci\n"))
        .expect_err("oci engine + TrustedHost must be rejected");
    match &err {
        CaduceusError::Config(msg) => {
            assert!(msg.contains("auto_review.enabled"), "error: {msg:?}")
        }
        other => panic!("expected CaduceusError::Config; got: {other:?}"),
    }
}

#[test]
fn unknown_engine_value_is_hard_error() {
    let err = load(&oci_body("  engine: banana\n")).expect_err("unknown engine must fail");
    match &err {
        CaduceusError::Config(msg) => {
            assert!(msg.contains("auto_review.engine"), "error: {msg:?}");
            assert!(msg.contains("banana"), "error: {msg:?}");
        }
        other => panic!("expected CaduceusError::Config; got: {other:?}"),
    }
}

#[test]
fn min_display_confidence_resolution_and_range() {
    // Absent = the low default 40 (Medium and above;
    // gate-decided findings are all ≥40, so only rare
    // gate-exempt sub-40 rows collapse).
    let cfg = load(&oci_body("")).expect("config loads");
    let ar = cfg.auto_review().expect("auto_review block present");
    assert_eq!(ar.min_display_confidence, Some(40));

    for (line, want) in [
        ("  min_display_confidence: 0\n", Some(0)),
        ("  min_display_confidence: 40\n", Some(40)),
        ("  min_display_confidence: 70\n", Some(70)),
        ("  min_display_confidence: 100\n", Some(100)),
    ] {
        let cfg = load(&oci_body(line)).expect("config loads");
        let ar = cfg.auto_review().expect("auto_review block present");
        assert_eq!(ar.min_display_confidence, want, "line: {line:?}");
    }

    let err = load(&oci_body("  min_display_confidence: 101\n")).expect_err("101 is out of range");
    match &err {
        CaduceusError::Config(msg) => {
            assert!(msg.contains("min_display_confidence"), "error: {msg:?}")
        }
        other => panic!("expected CaduceusError::Config; got: {other:?}"),
    }
}
