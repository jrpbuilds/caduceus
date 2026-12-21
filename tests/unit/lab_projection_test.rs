//! D6-style test-side lab projection pins (L4, #930): lab rows
//! project to schema-version + provenance cross-tabs for cohort
//! reporting only. Mirrors the H5a full-H5a aggregator discipline
//! (`h0_aggregator.rs` AGG-1..7): provenance cross-tabulates per
//! lab cohort, never keys a cell, never feeds a threshold, and
//! `phase_timings_ms` is never read as B3 evidence. Production
//! aggregator code is untouched by L4.

use std::collections::BTreeMap;

use caduceus::executor::lab_result::{
    assemble_lab_result, LabEnvelopeFacts, LabPhase, LabPhaseFacts, LabPhaseTimings, LabResult,
    LAB_SCHEMA_VERSION,
};

/// Test-side projection: (lab_schema_version, execution_regime,
/// image-triple present) cohorts, plus the provenance-unavailable
/// count for rows with no regime stamped. Timings are not an
/// input to this projection by construction.
#[derive(Debug, Default, PartialEq, Eq)]
struct LabProjection {
    cohorts: BTreeMap<(u32, String, bool), usize>,
    provenance_unavailable: usize,
}

fn project(rows: &[LabResult]) -> LabProjection {
    let mut projection = LabProjection::default();
    for row in rows {
        let triple = row.image_digest.is_some()
            && row.image_repo_digest.is_some()
            && row.image_pin_digest.is_some();
        match &row.execution_regime {
            Some(regime) => {
                *projection
                    .cohorts
                    .entry((row.lab_schema_version, regime.clone(), triple))
                    .or_insert(0) += 1;
            }
            None => projection.provenance_unavailable += 1,
        }
    }
    projection
}

const HEX_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const HEX_C: &str = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";

fn lab_row(regime: Option<&str>, with_triple: bool, timings: LabPhaseTimings) -> LabResult {
    let pin = format!("sha256:{HEX_C}");
    assemble_lab_result(
        LabEnvelopeFacts {
            run_id: "01PROJROW".to_string(),
            repo: "jrpbuilds/caduceus".to_string(),
            head_sha: "abc123".to_string(),
            merge_base_sha: String::new(),
            phase_timings_ms: timings,
            image_digest: with_triple.then(|| format!("sha256:{HEX_A}")),
            image_repo_digest: with_triple.then(|| format!("ghcr.io/jrpbuilds/caduceus-lab@{pin}")),
            image_pin_digest: with_triple.then(|| pin.clone()),
            execution_regime: regime.map(str::to_string),
        },
        vec![LabPhaseFacts {
            phase: LabPhase::Test,
            exec_outcome: "completed".to_string(),
            exec_exit_code: Some(0),
            exec_duration_ms: 10,
            raw_stdout: "ok".to_string(),
            raw_stderr: String::new(),
        }],
        None,
    )
}

#[test]
fn projection_cross_tabs_schema_and_provenance_cohorts() {
    let old_row: LabResult = serde_json::from_str(&format!(
        r#"{{"lab_schema_version":1,"run_id":"01OLDPROJ","repo":"jrpbuilds/caduceus","head_sha":"abc123","phases":[{{"phase":"test","exec_outcome":"completed","exec_duration_ms":1,"stdout_sha256":"{HEX_A}","stdout_scrubbed_len":1,"stderr_sha256":"{HEX_A}","stderr_scrubbed_len":0}}]}}"#
    ))
    .expect("old row decodes");
    let rows = vec![
        lab_row(Some("oci_binary"), true, LabPhaseTimings::default()),
        lab_row(Some("oci_binary"), true, LabPhaseTimings::default()),
        lab_row(Some("in_process"), false, LabPhaseTimings::default()),
        old_row,
    ];
    let projection = project(&rows);
    assert_eq!(projection.provenance_unavailable, 1);
    assert_eq!(
        projection
            .cohorts
            .get(&(LAB_SCHEMA_VERSION, "oci_binary".to_string(), true)),
        Some(&2)
    );
    assert_eq!(
        projection
            .cohorts
            .get(&(LAB_SCHEMA_VERSION, "in_process".to_string(), false)),
        Some(&1)
    );
    assert_eq!(projection.cohorts.len(), 2);
}

#[test]
fn phase_timings_never_feed_the_projection() {
    // B3-evidence shape pin: rows differing only in lab timings
    // project identically. Timings are lab evidence only and can
    // never move a cohort count, a cell, or a verdict input here.
    let quiet = lab_row(Some("oci_binary"), true, LabPhaseTimings::default());
    let loud = lab_row(
        Some("oci_binary"),
        true,
        LabPhaseTimings {
            prep_ms: Some(999_999),
            finder_ms: Some(999_999),
            verifier_ms: Some(999_999),
            synth_ms: Some(999_999),
        },
    );
    assert_eq!(
        project(std::slice::from_ref(&quiet)),
        project(std::slice::from_ref(&loud))
    );
}
