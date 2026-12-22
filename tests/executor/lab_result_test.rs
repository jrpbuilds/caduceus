//! L4/H5b LabResult pins (#930): old rows decode, digests only
//! (never raw output, never raw lengths), malformed envelopes
//! rejected at intake and never persisted, persist-seam stamping
//! present-wins with the seam as regime authority.

use caduceus::executor::lab_result::{
    assemble_lab_phase, assemble_lab_result, persist_lab_result, validate_lab_result,
    LabEnvelopeFacts, LabPhase, LabPhaseFacts, LabPhaseTimings, LabProvenanceStamp, LabResult,
    LAB_SCHEMA_VERSION,
};
use caduceus::review::engine::synth::scrub_blob_field_capped;

const SECRET: &str = "AKIATESTSECRETVALUE";
const HEX_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const HEX_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const HEX_C: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

fn pin() -> String {
    format!("sha256:{HEX_C}")
}

fn repo_digest() -> String {
    format!("ghcr.io/jrpbuilds/caduceus-lab@{}", pin())
}

fn facts() -> LabPhaseFacts {
    LabPhaseFacts {
        phase: LabPhase::Test,
        exec_outcome: "completed".to_string(),
        exec_exit_code: Some(0),
        exec_duration_ms: 1234,
        raw_stdout: format!("boot ok token={SECRET} done"),
        raw_stderr: String::new(),
    }
}

fn envelope() -> LabEnvelopeFacts {
    LabEnvelopeFacts {
        run_id: "01LABRUNTEST".to_string(),
        repo: "jrpbuilds/caduceus".to_string(),
        head_sha: "abc123".to_string(),
        merge_base_sha: "def456".to_string(),
        phase_timings_ms: LabPhaseTimings {
            prep_ms: Some(10),
            finder_ms: None,
            verifier_ms: Some(20),
            synth_ms: None,
        },
        image_digest: Some(format!("sha256:{HEX_A}")),
        image_repo_digest: Some(repo_digest()),
        image_pin_digest: Some(pin()),
        execution_regime: Some("oci_binary".to_string()),
    }
}

fn valid_result() -> LabResult {
    assemble_lab_result(envelope(), vec![facts()], Some(SECRET))
}

#[test]
fn old_lab_row_decodes_with_provenance_absent() {
    // A row shape predating the provenance/timing echoes: every
    // additive field absent must still decode (serde-default),
    // and the row must validate.
    let json = format!(
        r#"{{"lab_schema_version":1,"run_id":"01OLDROW","repo":"jrpbuilds/caduceus","head_sha":"abc123","phases":[{{"phase":"test","exec_outcome":"completed","exec_exit_code":0,"exec_duration_ms":99,"stdout_sha256":"{HEX_A}","stdout_scrubbed_len":10,"stderr_sha256":"{HEX_B}","stderr_scrubbed_len":0}}]}}"#
    );
    let row: LabResult = serde_json::from_str(&json).expect("old lab row decodes");
    assert_eq!(row.image_digest, None);
    assert_eq!(row.image_repo_digest, None);
    assert_eq!(row.image_pin_digest, None);
    assert_eq!(row.execution_regime, None);
    assert_eq!(row.merge_base_sha, "");
    assert_eq!(row.phase_timings_ms, LabPhaseTimings::default());
    validate_lab_result(&row).expect("old lab row validates");
}

#[test]
fn unknown_lab_schema_version_refused_and_never_persisted() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut row = valid_result();
    row.lab_schema_version = LAB_SCHEMA_VERSION + 1;
    assert!(validate_lab_result(&row).is_err());
    let stamp = LabProvenanceStamp {
        execution_regime: "oci_binary".to_string(),
        ..LabProvenanceStamp::default()
    };
    assert!(persist_lab_result(temp.path(), &row, &stamp).is_err());
    assert!(!temp
        .path()
        .join("lab")
        .join("run-01LABRUNTEST.json")
        .exists());
}

#[test]
fn digests_cover_scrubbed_text_only_never_raw() {
    let raw = format!("boot ok token={SECRET} done");
    let row = assemble_lab_phase(&facts(), Some(SECRET));
    let scrubbed = scrub_blob_field_capped(&raw, Some(SECRET), usize::MAX);
    // Length is over the scrubbed bytes, computed independently.
    assert_eq!(row.stdout_scrubbed_len, scrubbed.len() as u64);
    // The secret value appears nowhere on the persisted row.
    assert!(!format!("{row:?}").contains(SECRET));
    // Re-assembling from the already-scrubbed text (scrub is
    // idempotent on clean values) yields the identical digest:
    // the digest domain is the scrubbed text, not the raw text.
    let mut clean = facts();
    clean.raw_stdout = scrubbed;
    let row2 = assemble_lab_phase(&clean, Some(SECRET));
    assert_eq!(row.stdout_sha256, row2.stdout_sha256);
    assert_eq!(row.stdout_scrubbed_len, row2.stdout_scrubbed_len);
}

#[test]
fn malformed_shapes_rejected_at_intake() {
    let mut cases: Vec<LabResult> = Vec::new();

    let mut r = valid_result();
    r.phases[0].stdout_sha256 = "not-hex".to_string();
    cases.push(r);

    let mut r = valid_result();
    r.phases[0].exec_outcome = "exploded".to_string();
    cases.push(r);

    let mut r = valid_result();
    r.image_digest = Some("sha256:zz".to_string());
    cases.push(r);

    let mut r = valid_result();
    r.image_pin_digest = Some(HEX_C.to_string()); // bare, missing sha256: prefix
    r.image_repo_digest = None;
    cases.push(r);

    let mut r = valid_result();
    r.image_repo_digest = Some("ghcr.io/jrpbuilds/caduceus-lab".to_string()); // no @digest
    cases.push(r);

    let mut r = valid_result();
    // Repo suffix disagrees with the pin half (D2 checkability).
    r.image_repo_digest = Some(format!("ghcr.io/jrpbuilds/caduceus-lab@sha256:{HEX_A}"));
    cases.push(r);

    let mut r = valid_result();
    r.execution_regime = Some("docker".to_string());
    cases.push(r);

    let mut r = valid_result();
    r.run_id = "../escape".to_string();
    cases.push(r);

    let mut r = valid_result();
    r.phases.clear();
    cases.push(r);

    for (i, case) in cases.iter().enumerate() {
        assert!(
            validate_lab_result(case).is_err(),
            "malformed case {i} must be rejected"
        );
    }
}

#[test]
fn malformed_result_is_never_persisted() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut row = valid_result();
    row.phases[0].stderr_sha256 = "short".to_string();
    let stamp = LabProvenanceStamp {
        execution_regime: "oci_binary".to_string(),
        ..LabProvenanceStamp::default()
    };
    assert!(persist_lab_result(temp.path(), &row, &stamp).is_err());
    assert!(!temp
        .path()
        .join("lab")
        .join("run-01LABRUNTEST.json")
        .exists());
}

#[test]
fn persist_stamp_present_wins_and_regime_seam_wins() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut env = envelope();
    env.execution_regime = Some("in_process".to_string());
    env.image_pin_digest = Some(format!("sha256:{HEX_A}"));
    env.image_repo_digest = None;
    let row = assemble_lab_result(env, vec![facts()], Some(SECRET));
    let stamp = LabProvenanceStamp {
        image_digest: None,
        image_repo_digest: Some(repo_digest()),
        image_pin_digest: Some(pin()),
        execution_regime: "oci_binary".to_string(),
    };
    let path = persist_lab_result(temp.path(), &row, &stamp).expect("persist succeeds");
    let persisted: LabResult =
        serde_json::from_slice(&std::fs::read(&path).expect("read back")).expect("row parses");
    assert_eq!(persisted.execution_regime.as_deref(), Some("oci_binary"));
    assert_eq!(persisted.image_pin_digest.as_deref(), Some(pin().as_str()));
    assert_eq!(
        persisted.image_repo_digest.as_deref(),
        Some(repo_digest().as_str())
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path)
            .expect("metadata")
            .permissions()
            .mode();
        assert_eq!(mode & 0o077, 0, "lab rows persist owner-only");
    }
}

#[test]
fn persist_collision_never_silently_overwrites() {
    let temp = tempfile::tempdir().expect("tempdir");
    let stamp = LabProvenanceStamp {
        execution_regime: "oci_binary".to_string(),
        ..LabProvenanceStamp::default()
    };
    let path = persist_lab_result(temp.path(), &valid_result(), &stamp).expect("first persist");
    let before = std::fs::read(&path).expect("read back");
    let mut other = valid_result();
    other.head_sha = "differenthead".to_string();
    assert!(persist_lab_result(temp.path(), &other, &stamp).is_err());
    assert_eq!(std::fs::read(&path).expect("read back"), before);
}

#[cfg(unix)]
#[test]
fn persist_unreadable_existing_file_fails_closed() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().expect("tempdir");
    let stamp = LabProvenanceStamp {
        execution_regime: "oci_binary".to_string(),
        ..LabProvenanceStamp::default()
    };
    let path = persist_lab_result(temp.path(), &valid_result(), &stamp).expect("first persist");
    let before = std::fs::read(&path).expect("read back");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000))
        .expect("make unreadable");
    let mut other = valid_result();
    other.head_sha = "differenthead".to_string();
    assert!(persist_lab_result(temp.path(), &other, &stamp).is_err());
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        .expect("restore permissions");
    assert_eq!(std::fs::read(&path).expect("read back"), before);
}

#[test]
fn lab_phase_facts_debug_redacts_raw_output() {
    let mut phase_facts = facts();
    phase_facts.raw_stdout = "RAWSTDOUTSECRET".to_string();
    phase_facts.raw_stderr = "RAWSTDERRSECRET".to_string();
    let rendered = format!("{phase_facts:?}");
    assert!(!rendered.contains("RAWSTDOUTSECRET"));
    assert!(!rendered.contains("RAWSTDERRSECRET"));
    assert!(rendered.contains("raw_stdout_len"));
    assert!(rendered.contains("raw_stderr_len"));
}

#[test]
fn phase_timings_keys_are_closed() {
    // Serialized timings carry only named keys present.
    let value = serde_json::to_value(valid_result()).expect("serialize");
    let timings = value["phase_timings_ms"]
        .as_object()
        .expect("timings object");
    let keys: Vec<&String> = timings.keys().collect();
    assert_eq!(keys, vec!["prep_ms", "verifier_ms"]);

    // An unknown timing key is a decode rejection (no free-form map).
    let mut bad = valid_result();
    bad.phase_timings_ms.prep_ms = Some(1);
    let mut raw = serde_json::to_value(&bad).expect("serialize");
    raw["phase_timings_ms"]["bogus_ms"] = serde_json::json!(7);
    assert!(serde_json::from_value::<LabResult>(raw).is_err());
}
