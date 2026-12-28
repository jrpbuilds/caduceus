//! Zero-spend band-pair rescore over exported capture records
//! (#1008). Rebuilds each captured gate row's [`GateInput`] from
//! exactly the capture fields the production gate consumed, re-decides
//! it with [`gate`] at every band pair on a fixed lattice, and reports
//! decision changes against the decisions recorded at
//! [`PRODUCTION_BANDS`]. No LLM calls; captures are read-only inputs.
//! Test-side module (the `tests/unit/h0_aggregator` precedent): the
//! sibling `band_rescore_test.rs` includes this file via `#[path]`,
//! carries the pins, and exposes the env-gated operator entrance over
//! real capture dirs.
//!
//! Cohort contract (issue #1008): PR-group captures only — identity
//! fields (`pull_request`, head stamps) first stamped at capture
//! schema 13, so `schema < 13` rows are unjoinable and stay out
//! (#563 comment 7875584993). Headline cohorts never pool across
//! schema buckets: `primary-schema13` = schema 13 exactly,
//! `extension-schema14-17` = schemas 14–17. Per-capture identity
//! carries run ids, PR numbers and dates — never finding text,
//! titles, paths, or SHAs (captures stay operator-local at 0600 and
//! are never committed).
//!
//! Bootstrap semantics mirror `tests/unit/h0_aggregator.rs`
//! (copy-small with pins): whole-capture resampling, `SplitMix64`
//! PRNG, percentile [2.5%, 97.5%] bounds, zero-denominator units
//! excluded with the exclusion count reported.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;

use caduceus::review::gate::{
    gate, GateAction, GateBands, GateErrorClass, GateEvidence, GateInput, GateReason, PreGate,
    VerifierHalf, PRODUCTION_BANDS,
};
use caduceus::review::{Category, GateStratum, Severity, Verification};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Report schema tag; bumps with any field-shape change.
pub const REPORT_SCHEMA: &str = "band-rescore/1";

/// Bootstrap replicate count (sweep-spec figure; h0 used 2000).
pub const BOOTSTRAP_REPLICATES: usize = 10_000;

/// Fixed report seed: a dated literal, recorded in every report.
/// Any seed change invalidates cross-report CI comparison.
pub const BOOTSTRAP_SEED: u64 = 20261228;

/// Lattice bounds: `high_min` 50..=95 by 5, `drop_min` 25..=90 by 5,
/// constrained `drop_min <= high_min`. The shipped pair (70, 40) is
/// on the lattice; every pair is reported — selection by argmax over
/// the grid is forbidden downstream.
pub const GRID_HIGH_MIN: (u8, u8, u8) = (50, 95, 5);
pub const GRID_DROP_MIN: (u8, u8, u8) = (25, 90, 5);

/// Per-capture flip columns: the four cardinal neighbours of the
/// shipped pair plus the two diagonal neighbours.
pub const PER_CAPTURE_FLIP_PAIRS: [(u8, u8); 6] =
    [(65, 35), (65, 40), (70, 35), (70, 45), (75, 40), (75, 45)];

const STATIC_PATH_GUARD: &str = "static_path_guard";

pub struct RescoreRow {
    pub finding_id: String,
    pub pre: PreGate,
    pub effective_severity: Severity,
    pub finder_confidence: u8,
    /// `Some` iff `pre == Verifiable`; outcome rows carry the
    /// decoded verifier judgement, error rows the failure class.
    pub verifier: Option<RebuiltVerifier>,
    pub evidence_resolved: bool,
    pub union_n: usize,
    pub category: Category,
    pub recorded_action: String,
    pub recorded_reason: String,
    /// Verdict wire name on outcome rows; `None` elsewhere.
    pub verdict: Option<String>,
    pub recorded_final_confidence: Option<u8>,
}

pub enum RebuiltVerifier {
    Outcome {
        verdict: Verification,
        confidence: u8,
        category_agrees: bool,
    },
    Error(GateErrorClass),
}

pub struct CaptureRows {
    pub run_id: String,
    pub pull_request: u64,
    pub capture_schema_version: u32,
    pub degraded: bool,
    pub started_date: String,
    pub rows: Vec<RescoreRow>,
    /// Projection failures with the capture-relative row locator;
    /// a failed row is excluded from every rate, never silently
    /// dropped.
    pub projection_failures: Vec<String>,
}

fn as_u8(value: &Value, what: &str) -> Result<u8, String> {
    value
        .as_u64()
        .filter(|v| *v <= u8::MAX as u64)
        .map(|v| v as u8)
        .ok_or_else(|| format!("{what}: expected u8-range integer"))
}

fn as_bool(value: &Value, what: &str) -> Result<bool, String> {
    value
        .as_bool()
        .ok_or_else(|| format!("{what}: expected bool"))
}

fn decoded<T: for<'de> Deserialize<'de>>(value: &Value, what: &str) -> Result<T, String> {
    serde_json::from_value(value.clone()).map_err(|e| format!("{what}: {e}"))
}

fn gate_error_class(wire: &str) -> Option<GateErrorClass> {
    match wire {
        "decode_failed" => Some(GateErrorClass::DecodeFailed),
        "transport_transient" => Some(GateErrorClass::TransportTransient),
        "budget_exhausted" => Some(GateErrorClass::BudgetExhausted),
        _ => None,
    }
}

/// Pre-gate regime from the recorded stratum. `Gated`/`VerifierError`
/// strata are the verifiable rows; `None` is the legacy pass-through.
fn pre_gate(stratum: Option<GateStratum>) -> PreGate {
    match stratum {
        None => PreGate::Legacy,
        Some(GateStratum::StaticExempt) => PreGate::StaticExempt,
        Some(GateStratum::GateOff) => PreGate::GateOff,
        Some(GateStratum::Gated | GateStratum::VerifierError) => PreGate::Verifiable,
    }
}

fn project_row(meta: &str, row: &Value, locator: &str) -> Result<RescoreRow, String> {
    let get = |key: &str| -> Result<&Value, String> {
        row.get(key)
            .ok_or_else(|| format!("{meta} {locator}: missing {key}"))
    };
    let finding_id = get("finding_id")?
        .as_str()
        .ok_or_else(|| format!("{meta} {locator}: finding_id not a string"))?
        .to_string();
    let effective_severity: Severity = decoded(get("effective_severity")?, "effective_severity")?;
    let category: Category = decoded(get("category")?, "category")?;
    let finder_confidence = as_u8(get("finder_confidence")?, "finder_confidence")?;
    let evidence_resolved = as_bool(get("evidence_resolved")?, "evidence_resolved")?;
    let union_n = get("union_n")?
        .as_u64()
        .ok_or_else(|| format!("{meta} {locator}: union_n not an integer"))?
        as usize;
    let recorded_action = get("gate_action")?
        .as_str()
        .ok_or_else(|| format!("{meta} {locator}: gate_action not a string"))?
        .to_string();
    let recorded_reason = get("gate_reason")?
        .as_str()
        .ok_or_else(|| format!("{meta} {locator}: gate_reason not a string"))?
        .to_string();
    let stratum: Option<GateStratum> = match row.get("gate_stratum") {
        None | Some(Value::Null) => None,
        Some(v) => Some(decoded(v, "gate_stratum")?),
    };
    let verifier = match (row.get("verifier_error"), row.get("verifier")) {
        (Some(Value::Null) | None, Some(v)) if !v.is_null() => {
            let verdict: Verification = decoded(&v["verdict"], "verifier.verdict")?;
            let confidence = as_u8(&v["confidence"], "verifier.confidence")?;
            let category_agrees = as_bool(&v["category_agrees"], "verifier.category_agrees")?;
            Some(RebuiltVerifier::Outcome {
                verdict,
                confidence,
                category_agrees,
            })
        }
        (Some(e), _) if !e.is_null() => {
            let wire = e
                .as_str()
                .ok_or_else(|| format!("{meta} {locator}: verifier_error not a string"))?;
            let class = gate_error_class(wire)
                .ok_or_else(|| format!("{meta} {locator}: unknown verifier_error class {wire}"))?;
            Some(RebuiltVerifier::Error(class))
        }
        _ => None,
    };
    let pre = pre_gate(stratum);
    if matches!(pre, PreGate::Verifiable) && verifier.is_none() {
        // Unrepresentable as a gate input; emitting it would hit the
        // gate's precondition fallback, so it becomes a counted
        // projection failure instead.
        return Err(format!(
            "{meta} {locator}: verifiable row without a verifier half"
        ));
    }
    let verdict = match &verifier {
        Some(RebuiltVerifier::Outcome { verdict, .. }) => Some(verification_wire(verdict)),
        _ => None,
    };
    let recorded_final_confidence = match row.get("final_confidence") {
        None | Some(Value::Null) => None,
        Some(v) => Some(as_u8(v, "final_confidence")?),
    };
    Ok(RescoreRow {
        finding_id,
        pre,
        effective_severity,
        finder_confidence,
        verifier,
        evidence_resolved,
        union_n,
        category,
        recorded_action,
        recorded_reason,
        verdict,
        recorded_final_confidence,
    })
}

fn verification_wire(verdict: &Verification) -> String {
    match verdict {
        Verification::Confirmed => "confirmed",
        Verification::Refuted => "refuted",
        Verification::Uncertain => "uncertain",
    }
    .to_string()
}

/// Projects one capture record. PR-group only: records without a
/// non-zero `pull_request` return `None` (counted by the caller).
pub fn project_capture(record: &Value) -> Result<Option<CaptureRows>, String> {
    let pull_request = record
        .get("pull_request")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if pull_request == 0 {
        return Ok(None);
    }
    let capture_schema_version = record
        .get("capture_schema_version")
        .and_then(Value::as_u64)
        .unwrap_or(0) as u32;
    let run_id = record
        .get("run_id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let degraded = record
        .get("degraded")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let started_date = record
        .get("started_at")
        .and_then(Value::as_str)
        .and_then(|s| s.get(..10))
        .unwrap_or_default()
        .to_string();
    let meta = format!("run {run_id} (schema {capture_schema_version}, pr {pull_request}):");
    let mut rows = Vec::new();
    let mut projection_failures = Vec::new();
    if let Some(clusters) = record.get("clusters").and_then(Value::as_array) {
        for (i, cluster) in clusters.iter().enumerate() {
            match cluster.get("representative") {
                Some(rep) => {
                    match project_row(&meta, rep, &format!("clusters[{i}].representative")) {
                        Ok(projected) => rows.push(projected),
                        Err(e) => projection_failures.push(e),
                    }
                }
                None => projection_failures.push(format!(
                    "{meta} clusters[{i}]: cluster without a representative"
                )),
            }
        }
    }
    if let Some(dropped) = record.get("dropped").and_then(Value::as_array) {
        for (i, row) in dropped.iter().enumerate() {
            match project_row(&meta, row, &format!("dropped[{i}]")) {
                Ok(projected) => rows.push(projected),
                Err(e) => projection_failures.push(e),
            }
        }
    }
    Ok(Some(CaptureRows {
        run_id,
        pull_request,
        capture_schema_version,
        degraded,
        started_date,
        rows,
        projection_failures,
    }))
}

fn gate_input(row: &RescoreRow) -> GateInput {
    GateInput {
        pre: row.pre,
        effective_severity: row.effective_severity,
        finder_confidence: row.finder_confidence,
        verifier: row.verifier.as_ref().map(|v| match v {
            RebuiltVerifier::Outcome {
                verdict,
                confidence,
                category_agrees,
            } => VerifierHalf::Outcome {
                verdict: *verdict,
                confidence: *confidence,
                category_agrees: *category_agrees,
            },
            RebuiltVerifier::Error(class) => VerifierHalf::Error(*class),
        }),
        evidence: GateEvidence {
            representative_resolved: row.evidence_resolved,
            union_n: row.union_n,
        },
        category: row.category,
    }
}

/// The production decision for one row at one band pair.
pub fn decide(row: &RescoreRow, bands: GateBands) -> (GateAction, GateReason) {
    let decision = gate(&gate_input(row), bands);
    (decision.action, decision.reason)
}

fn action_str(action: GateAction) -> &'static str {
    match action {
        GateAction::Persist => "persist",
        GateAction::Drop => "drop",
    }
}

/// Identity verdict for one row at [`PRODUCTION_BANDS`]: recorded
/// vs recomputed. Guard-stamped rows (`static_path_guard`) compare
/// on action only — the engine writes that reason over the band
/// reason after `gate()` (capture.rs contract).
pub fn identity(row: &RescoreRow) -> Result<(), String> {
    let (action, reason) = decide(row, PRODUCTION_BANDS);
    let action_ok = row.recorded_action == action_str(action);
    if row.recorded_reason == STATIC_PATH_GUARD {
        return if action_ok {
            Ok(())
        } else {
            Err(format!(
                "{}: recorded action {} != recomputed {}",
                row.finding_id,
                row.recorded_action,
                action_str(action)
            ))
        };
    }
    if !action_ok || row.recorded_reason != reason.as_str() {
        return Err(format!(
            "{}: recorded ({}, {}) != recomputed ({}, {})",
            row.finding_id,
            row.recorded_action,
            row.recorded_reason,
            action_str(action),
            reason.as_str()
        ));
    }
    Ok(())
}

pub fn band_grid() -> Vec<GateBands> {
    let mut grid = Vec::new();
    let mut high = GRID_HIGH_MIN.0;
    while high <= GRID_HIGH_MIN.1 {
        let mut drop = GRID_DROP_MIN.0;
        while drop <= GRID_DROP_MIN.1 {
            if drop <= high {
                grid.push(GateBands {
                    high_min: high,
                    drop_min: drop,
                });
            }
            drop += GRID_DROP_MIN.2;
        }
        high += GRID_HIGH_MIN.2;
    }
    grid
}

/// SplitMix64, verbatim from `tests/replay/stats.rs` (copy-small
/// precedent; the seeded pin in the sibling test proves the copy).
pub struct SplitMix64(pub u64);

impl SplitMix64 {
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

/// Percentile 95% bounds, verbatim from `tests/replay/stats.rs`.
pub fn percentile_bounds(sorted: &[f64]) -> (f64, f64) {
    let lo = sorted[(0.025 * (sorted.len() - 1) as f64).floor() as usize];
    let hi = sorted[(0.975 * (sorted.len() - 1) as f64).ceil() as usize];
    (lo, hi)
}

/// Whole-capture bootstrap ratio CI: `(numerator, denominator)` per
/// capture, resampled with replacement; zero-denominator units and
/// replicates are excluded and counted (h0 aggregator semantics).
pub fn ratio_ci(pairs: &[(u64, u64)], seed: u64, replicates: usize) -> RatioCi {
    let eligible: Vec<(u64, u64)> = pairs.iter().copied().filter(|(_, den)| *den > 0).collect();
    let zero_denominator_units = pairs.len() - eligible.len();
    if eligible.is_empty() {
        return RatioCi {
            point: None,
            ci_lo: None,
            ci_hi: None,
            excluded_units: zero_denominator_units,
        };
    }
    let point = eligible.iter().map(|(n, _)| n).sum::<u64>() as f64
        / eligible.iter().map(|(_, d)| d).sum::<u64>() as f64;
    let n = eligible.len() as u64;
    let mut rng = SplitMix64(seed);
    let mut reps = Vec::with_capacity(replicates);
    for _ in 0..replicates {
        let mut num = 0u64;
        let mut den = 0u64;
        for _ in 0..eligible.len() {
            let idx = (rng.next_u64() % n) as usize;
            num = num.saturating_add(eligible[idx].0);
            den = den.saturating_add(eligible[idx].1);
        }
        if den > 0 {
            reps.push(num as f64 / den as f64);
        }
    }
    let excluded_units = zero_denominator_units + (replicates - reps.len());
    if reps.is_empty() {
        return RatioCi {
            point: Some(point),
            ci_lo: None,
            ci_hi: None,
            excluded_units,
        };
    }
    reps.sort_by(|x, y| x.partial_cmp(y).expect("finite ratio"));
    let (lo, hi) = percentile_bounds(&reps);
    RatioCi {
        point: Some(point),
        ci_lo: Some(lo),
        ci_hi: Some(hi),
        excluded_units,
    }
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct RatioCi {
    pub point: Option<f64>,
    pub ci_lo: Option<f64>,
    pub ci_hi: Option<f64>,
    pub excluded_units: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct PairResult {
    pub high_min: u8,
    pub drop_min: u8,
    pub outcome_rows: usize,
    pub stable_persist: usize,
    pub stable_drop: usize,
    pub suppressed: usize,
    pub recovered: usize,
    pub suppressed_verdicts: BTreeMap<String, usize>,
    pub recovered_recorded_reasons: BTreeMap<String, usize>,
    pub suppressed_rate: RatioCi,
    pub recovered_rate: RatioCi,
}

#[derive(Clone, Debug, Serialize)]
pub struct CaptureSummary {
    pub run_id: String,
    pub pull_request: u64,
    pub started_date: String,
    pub capture_schema_version: u32,
    pub degraded: bool,
    pub outcome_rows: usize,
    pub error_rows: usize,
    pub pass_through_rows: usize,
    pub verdicts: BTreeMap<String, usize>,
    pub final_confidence_buckets: BTreeMap<String, usize>,
    pub flips: BTreeMap<String, FlipCounts>,
}

#[derive(Clone, Copy, Debug, Default, Serialize, PartialEq, Eq)]
pub struct FlipCounts {
    pub suppressed: usize,
    pub recovered: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct CohortReport {
    pub name: String,
    pub schema_versions: Vec<u32>,
    pub captures: usize,
    pub captures_with_rows: usize,
    pub captures_with_projection_failures: usize,
    pub projection_failures: usize,
    pub rows: RowCensus,
    pub verdicts: BTreeMap<String, usize>,
    pub final_confidence_buckets: BTreeMap<String, usize>,
    pub identity: IdentityReport,
    pub grid: Vec<PairResult>,
    pub per_capture: Vec<CaptureSummary>,
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct RowCensus {
    pub outcome: usize,
    pub verifier_error: usize,
    pub static_exempt: usize,
    pub gate_off: usize,
    pub legacy: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct IdentityReport {
    pub rows_checked: usize,
    pub matched: usize,
    pub static_path_guard_rows: usize,
    pub mismatches: Vec<String>,
}

pub fn cohort_name_for(schema: u32) -> Option<&'static str> {
    match schema {
        13 => Some("primary-schema13"),
        14..=17 => Some("extension-schema14-17"),
        _ => None,
    }
}

/// Final-confidence bucket key for an outcome row.
pub fn confidence_bucket(confidence: u8) -> &'static str {
    match confidence {
        0..=39 => "lt_40",
        40..=54 => "40_54",
        55..=69 => "55_69",
        _ => "70_100",
    }
}

fn bump(map: &mut BTreeMap<String, usize>, key: &str) {
    *map.entry(key.to_string()).or_insert(0) += 1;
}

fn is_outcome(row: &RescoreRow) -> bool {
    matches!(row.pre, PreGate::Verifiable)
        && matches!(row.verifier, Some(RebuiltVerifier::Outcome { .. }))
}

pub fn report_cohort(
    name: &str,
    schema_versions: Vec<u32>,
    captures: &[CaptureRows],
) -> CohortReport {
    let mut rows_census = RowCensus::default();
    let mut verdicts = BTreeMap::new();
    let mut buckets = BTreeMap::new();
    let mut identity_report = IdentityReport {
        rows_checked: 0,
        matched: 0,
        static_path_guard_rows: 0,
        mismatches: Vec::new(),
    };
    let mut outcome_rows: Vec<(&CaptureRows, &RescoreRow)> = Vec::new();
    let mut captures_with_rows = 0usize;
    let mut captures_with_projection_failures = 0usize;
    let mut projection_failures = 0usize;
    let mut per_capture = Vec::new();
    for capture in captures {
        projection_failures += capture.projection_failures.len();
        if !capture.projection_failures.is_empty() {
            captures_with_projection_failures += 1;
        }
        if capture.rows.is_empty() {
            continue;
        }
        captures_with_rows += 1;
        let mut summary = CaptureSummary {
            run_id: capture.run_id.clone(),
            pull_request: capture.pull_request,
            started_date: capture.started_date.clone(),
            capture_schema_version: capture.capture_schema_version,
            degraded: capture.degraded,
            outcome_rows: 0,
            error_rows: 0,
            pass_through_rows: 0,
            verdicts: BTreeMap::new(),
            final_confidence_buckets: BTreeMap::new(),
            flips: PER_CAPTURE_FLIP_PAIRS
                .iter()
                .map(|(h, d)| (format!("{h}_{d}"), FlipCounts::default()))
                .collect(),
        };
        for row in &capture.rows {
            identity_report.rows_checked += 1;
            match identity(row) {
                Ok(()) if row.recorded_reason == STATIC_PATH_GUARD => {
                    identity_report.static_path_guard_rows += 1;
                }
                Ok(()) => identity_report.matched += 1,
                Err(e) => identity_report.mismatches.push(e),
            }
            match row.pre {
                PreGate::Verifiable => match row.verifier {
                    Some(RebuiltVerifier::Outcome { .. }) => rows_census.outcome += 1,
                    Some(RebuiltVerifier::Error(_)) | None => {
                        rows_census.verifier_error += 1;
                        summary.error_rows += 1;
                    }
                },
                PreGate::StaticExempt => {
                    rows_census.static_exempt += 1;
                    summary.pass_through_rows += 1;
                }
                PreGate::GateOff => {
                    rows_census.gate_off += 1;
                    summary.pass_through_rows += 1;
                }
                PreGate::Legacy => {
                    rows_census.legacy += 1;
                    summary.pass_through_rows += 1;
                }
            }
            if !is_outcome(row) {
                continue;
            }
            summary.outcome_rows += 1;
            if let Some(verdict) = &row.verdict {
                bump(&mut verdicts, verdict);
                bump(&mut summary.verdicts, verdict);
            }
            match row.recorded_final_confidence {
                Some(confidence) => {
                    let key = confidence_bucket(confidence);
                    bump(&mut buckets, key);
                    bump(&mut summary.final_confidence_buckets, key);
                }
                None => {
                    bump(&mut buckets, "unrecorded");
                    bump(&mut summary.final_confidence_buckets, "unrecorded");
                }
            }
            outcome_rows.push((capture, row));
            let production = decide(row, PRODUCTION_BANDS).0;
            for (high, drop) in PER_CAPTURE_FLIP_PAIRS {
                let candidate = decide(
                    row,
                    GateBands {
                        high_min: high,
                        drop_min: drop,
                    },
                )
                .0;
                let key = format!("{high}_{drop}");
                let entry = summary.flips.get_mut(&key).expect("seeded key");
                match (production, candidate) {
                    (GateAction::Persist, GateAction::Drop) => entry.suppressed += 1,
                    (GateAction::Drop, GateAction::Persist) => entry.recovered += 1,
                    _ => {}
                }
            }
        }
        per_capture.push(summary);
    }
    per_capture.sort_by(|a, b| a.run_id.cmp(&b.run_id));
    let grid = band_grid()
        .into_iter()
        .map(|bands| pair_result(captures, &outcome_rows, bands))
        .collect();
    CohortReport {
        name: name.to_string(),
        schema_versions,
        captures: captures.len(),
        captures_with_rows,
        captures_with_projection_failures,
        projection_failures,
        rows: rows_census,
        verdicts,
        final_confidence_buckets: buckets,
        identity: identity_report,
        grid,
        per_capture,
    }
}

fn pair_result(
    captures: &[CaptureRows],
    outcome_rows: &[(&CaptureRows, &RescoreRow)],
    bands: GateBands,
) -> PairResult {
    let mut stable_persist = 0usize;
    let mut stable_drop = 0usize;
    let mut suppressed = 0usize;
    let mut recovered = 0usize;
    let mut suppressed_verdicts = BTreeMap::new();
    let mut recovered_reasons = BTreeMap::new();
    let mut suppressed_by_run: BTreeMap<&str, u64> = BTreeMap::new();
    let mut recovered_by_run: BTreeMap<&str, u64> = BTreeMap::new();
    for (capture, row) in outcome_rows {
        let production = decide(row, PRODUCTION_BANDS).0;
        let candidate = decide(row, bands).0;
        match (production, candidate) {
            (GateAction::Persist, GateAction::Persist) => stable_persist += 1,
            (GateAction::Drop, GateAction::Drop) => stable_drop += 1,
            (GateAction::Persist, GateAction::Drop) => {
                suppressed += 1;
                if let Some(verdict) = &row.verdict {
                    bump(&mut suppressed_verdicts, verdict);
                }
                *suppressed_by_run
                    .entry(capture.run_id.as_str())
                    .or_insert(0) += 1;
            }
            (GateAction::Drop, GateAction::Persist) => {
                recovered += 1;
                bump(&mut recovered_reasons, &row.recorded_reason);
                *recovered_by_run.entry(capture.run_id.as_str()).or_insert(0) += 1;
            }
        }
    }
    // Bootstrap units span every capture in the cohort, including
    // zero-outcome captures (excluded from the ratio, counted).
    let unit = |by_run: &BTreeMap<&str, u64>, capture: &CaptureRows| {
        (
            by_run.get(capture.run_id.as_str()).copied().unwrap_or(0),
            capture.rows.iter().filter(|r| is_outcome(r)).count() as u64,
        )
    };
    let suppressed_units: Vec<(u64, u64)> = captures
        .iter()
        .map(|c| unit(&suppressed_by_run, c))
        .collect();
    let recovered_units: Vec<(u64, u64)> = captures
        .iter()
        .map(|c| unit(&recovered_by_run, c))
        .collect();
    PairResult {
        high_min: bands.high_min,
        drop_min: bands.drop_min,
        outcome_rows: outcome_rows.len(),
        stable_persist,
        stable_drop,
        suppressed,
        recovered,
        suppressed_verdicts,
        recovered_recorded_reasons: recovered_reasons,
        suppressed_rate: ratio_ci(&suppressed_units, BOOTSTRAP_SEED, BOOTSTRAP_REPLICATES),
        recovered_rate: ratio_ci(&recovered_units, BOOTSTRAP_SEED, BOOTSTRAP_REPLICATES),
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct ProductionBands {
    pub high_min: u8,
    pub drop_min: u8,
}

#[derive(Clone, Debug, Serialize)]
pub struct ReportMethod {
    pub schema: &'static str,
    pub gate: &'static str,
    pub production_bands: ProductionBands,
    pub grid_high_min: &'static str,
    pub grid_drop_min: &'static str,
    pub bootstrap_replicates: usize,
    pub bootstrap_seed: u64,
    pub bootstrap_unit: &'static str,
    pub bootstrap_interval: &'static str,
}

#[derive(Clone, Debug, Serialize)]
pub struct InputsReport {
    pub dirs: Vec<String>,
    pub files: usize,
    pub parsed: usize,
    pub unparseable: usize,
    pub excluded_non_pr_captures: usize,
    pub captures_outside_cohorts: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct Report {
    pub method: ReportMethod,
    pub inputs: InputsReport,
    pub cohorts: Vec<CohortReport>,
}

/// Reads every `run-*.json` under each dir, projects PR-group
/// captures, and reports the cohorts. Non-PR captures are excluded
/// (identity-less, #563 census ruling); captures outside the schema
/// buckets are counted but not rescored.
pub fn build_report(dirs: &[PathBuf]) -> Result<Report, String> {
    let mut parsed = 0usize;
    let mut unparseable = 0usize;
    let mut excluded_non_pr = 0usize;
    let mut outside_cohorts = 0usize;
    let mut files = 0usize;
    let mut by_cohort: BTreeMap<&'static str, Vec<CaptureRows>> = BTreeMap::new();
    let mut cohort_schemas: BTreeMap<&'static str, Vec<u32>> = BTreeMap::new();
    for dir in dirs {
        let mut paths: Vec<PathBuf> = fs::read_dir(dir)
            .map_err(|e| format!("{}: {e}", dir.display()))?
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("run-") && name.ends_with(".json"))
            })
            .collect();
        paths.sort();
        files += paths.len();
        for path in paths {
            let text = fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            let record: Value = match serde_json::from_str(&text) {
                Ok(value) => value,
                Err(_) => {
                    unparseable += 1;
                    continue;
                }
            };
            parsed += 1;
            let capture = match project_capture(&record)? {
                Some(capture) => capture,
                None => {
                    excluded_non_pr += 1;
                    continue;
                }
            };
            match cohort_name_for(capture.capture_schema_version) {
                Some(name) => {
                    let schemas = cohort_schemas.entry(name).or_default();
                    if !schemas.contains(&capture.capture_schema_version) {
                        schemas.push(capture.capture_schema_version);
                    }
                    by_cohort.entry(name).or_default().push(capture);
                }
                None => outside_cohorts += 1,
            }
        }
    }
    let cohorts = by_cohort
        .into_iter()
        .map(|(name, captures)| {
            let mut schemas = cohort_schemas.remove(name).unwrap_or_default();
            schemas.sort_unstable();
            report_cohort(name, schemas, &captures)
        })
        .collect();
    Ok(Report {
        method: ReportMethod {
            schema: REPORT_SCHEMA,
            gate: "caduceus::review::gate::gate (production)",
            production_bands: ProductionBands {
                high_min: PRODUCTION_BANDS.high_min,
                drop_min: PRODUCTION_BANDS.drop_min,
            },
            grid_high_min: "50..=95 step 5",
            grid_drop_min: "25..=90 step 5, drop_min <= high_min",
            bootstrap_replicates: BOOTSTRAP_REPLICATES,
            bootstrap_seed: BOOTSTRAP_SEED,
            bootstrap_unit: "capture (whole-PR-group resampling)",
            bootstrap_interval: "percentile [2.5%, 97.5%]",
        },
        inputs: InputsReport {
            dirs: dirs
                .iter()
                .map(|d| {
                    d.file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "unnamed-capture-dir".to_string())
                })
                .collect(),
            files,
            parsed,
            unparseable,
            excluded_non_pr_captures: excluded_non_pr,
            captures_outside_cohorts: outside_cohorts,
        },
        cohorts,
    })
}

pub fn render_report(report: &Report) -> Result<String, String> {
    serde_json::to_string_pretty(report).map_err(|e| format!("serialize report: {e}"))
}

/// Parses a `:`-separated dir list (h0 aggregator convention).
pub fn parse_dir_list(env_value: &str) -> Vec<PathBuf> {
    env_value
        .split(':')
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .collect()
}

pub fn summary_line(report: &Report) -> String {
    let mut line = String::new();
    for cohort in &report.cohorts {
        let prod = cohort.grid.iter().find(|p| {
            p.high_min == PRODUCTION_BANDS.high_min && p.drop_min == PRODUCTION_BANDS.drop_min
        });
        let _ = writeln!(
            line,
            "{}: captures {} / with rows {} / outcome rows {}; identity matched {}/{} (guard rows {}); production pair suppressed {} recovered {}",
            cohort.name,
            cohort.captures,
            cohort.captures_with_rows,
            cohort.rows.outcome,
            cohort.identity.matched,
            cohort.identity.rows_checked,
            cohort.identity.static_path_guard_rows,
            prod.map(|p| p.suppressed).unwrap_or(0),
            prod.map(|p| p.recovered).unwrap_or(0),
        );
    }
    line
}
