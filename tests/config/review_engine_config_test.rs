//! Matrix for `review.engine`: absent => `in_process`
//! (the default, needs no sandbox); explicit `oci` requires
//! a `sandbox:` section (P6-4: OCI is the only executor);
//! unknown value => hard error; the legacy `executor_mode`
//! key is intercepted at load.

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
    let block = if engine_line.is_empty() {
        "review: {}\n".to_string()
    } else {
        format!("review:\n{engine_line}")
    };
    format!(
        "state_dir: \"__TMP__/state\"\n\
         watched_repos: [\"owner/repo\"]\n\
         sandbox:\n\
         \x20 image: \"{VALID_IMAGE}\"\n\
         {block}"
    )
}

fn in_process_body(engine_line: &str) -> String {
    let block = if engine_line.is_empty() {
        "review: {}\n".to_string()
    } else {
        format!("review:\n{engine_line}")
    };
    format!(
        "state_dir: \"__TMP__/state\"\n\
         watched_repos: [\"owner/repo\"]\n\
         {block}"
    )
}

#[test]
fn absent_engine_defaults_to_in_process() {
    let cfg = load(&oci_body("")).expect("config loads");
    let ar = cfg.review().expect("review block present");
    assert_eq!(ar.engine, ReviewEngine::InProcess);
}

#[test]
fn explicit_oci_resolves() {
    let cfg = load(&oci_body("  engine: oci\n")).expect("config loads");
    let ar = cfg.review().expect("review block present");
    assert_eq!(ar.engine, ReviewEngine::Oci);
}

#[test]
fn in_process_resolves_and_needs_no_sandbox() {
    let cfg =
        load(&in_process_body("  engine: in_process\n")).expect("in_process loads without sandbox");
    let ar = cfg.review().expect("review block present");
    assert_eq!(ar.engine, ReviewEngine::InProcess);
}

#[test]
fn in_process_without_sandbox_section_loads() {
    // Absent engine key = in_process default; no sandbox
    // section required (the requirement is OCI-scoped).
    let cfg = load(&in_process_body("")).expect("absent engine key loads without sandbox");
    let ar = cfg.review().expect("review block present");
    assert_eq!(ar.engine, ReviewEngine::InProcess);
}

#[test]
fn legacy_executor_mode_key_rejected_with_oci_engine() {
    let err = load(
        "state_dir: \"__TMP__/state\"\n\
         executor_mode: trusted_host\n\
         review:\n\
         \
         \x20 engine: oci\n",
    )
    .expect_err("legacy executor_mode key must be intercepted");
    match &err {
        CaduceusError::Config(msg) => {
            assert!(
                msg.contains("executor_mode: removed in 3.0"),
                "error: {msg:?}"
            );
            assert!(
                msg.contains("trusted_host execution is deleted"),
                "error: {msg:?}"
            )
        }
        other => panic!("expected CaduceusError::Config; got: {other:?}"),
    }
}

#[test]
fn unknown_engine_value_is_hard_error() {
    let err = load(&oci_body("  engine: banana\n")).expect_err("unknown engine must fail");
    match &err {
        CaduceusError::Config(msg) => {
            assert!(msg.contains("review.engine"), "error: {msg:?}");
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
    let ar = cfg.review().expect("review block present");
    assert_eq!(ar.min_display_confidence, Some(40));

    for (line, want) in [
        ("  min_display_confidence: 0\n", Some(0)),
        ("  min_display_confidence: 40\n", Some(40)),
        ("  min_display_confidence: 70\n", Some(70)),
        ("  min_display_confidence: 100\n", Some(100)),
    ] {
        let cfg = load(&oci_body(line)).expect("config loads");
        let ar = cfg.review().expect("review block present");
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
