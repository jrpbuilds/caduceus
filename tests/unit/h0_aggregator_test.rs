//! H0-AGG builder acceptance pins (design §9) over synthetic
//! capture JSON fixtures, plus segmentation/gate pins for the
//! Jake 2026-12-21 rulings (min-N 20, CI-bound rule, H2 trigger,
//! HV prerequisite cap, diet plateau sub-axis). The aggregator
//! under test is the sibling module included below (repo
//! `#[path]` precedent from `tests/replay/stats.rs`).

#[path = "h0_aggregator.rs"]
mod h0_aggregator;

use std::path::{Path, PathBuf};

use h0_aggregator::{
    aggregate, aggregate_dirs, render_markdown, AggregatorParams, AppliesTo, LabTapRow,
    PrereqBoundary, RegimeEntry, Report,
};
use serde_json::{json, Value};

const JAN: &str = "2026-01-15T10:00:00Z";
const JUL: &str = "2026-07-15T10:00:00Z";

fn approx(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-9
}

fn usage(
    prompt: u64,
    cr: Option<u64>,
    cw: Option<u64>,
    unc: Option<u64>,
    tool_calls: u32,
) -> Value {
    let mut entry = json!({ "prompt_tokens": prompt });
    if let Some(v) = cr {
        entry["cache_read"] = json!(v);
    }
    if let Some(v) = cw {
        entry["cache_write"] = json!(v);
    }
    if let Some(v) = unc {
        entry["input_uncached"] = json!(v);
    }
    if tool_calls > 0 {
        entry["tool_calls"] = json!(tool_calls);
    }
    entry
}

fn stats_json(
    lane: &str,
    tool: Option<u64>,
    model: Option<u64>,
    saving: Option<u64>,
    tool_rounds: u64,
    executed: u64,
    rounds: u64,
) -> Value {
    let mut entry = json!({
        "lane": lane,
        "rounds_run": rounds,
        "executed_calls": executed,
        "stubbed_calls": 0,
        "tool_rounds": tool_rounds,
    });
    if let Some(v) = tool {
        entry["tool_exec_ms"] = json!(v);
    }
    if let Some(v) = model {
        entry["model_send_ms"] = json!(v);
    }
    if let Some(v) = saving {
        entry["batch_saving_ms"] = json!(v);
    }
    entry
}

fn lane_usage(lane: &str, model: &str, responses: &[Value]) -> Value {
    json!({ "lane": lane, "model_used": model, "usage_responses": responses })
}

#[derive(Clone)]
struct CapOpts {
    started: String,
    reviewable: u64,
    churn: u64,
    changed: u64,
    synth_outcome: Option<String>,
    verifier_ms: Option<u64>,
    synth_ms: Option<u64>,
    prep: Option<(u64, u64, u64)>,
    route_class: Option<String>,
    template: Option<String>,
    clusters: usize,
    verifier_responses: Vec<Value>,
    extra: Value,
}

impl Default for CapOpts {
    fn default() -> Self {
        Self {
            started: JAN.to_string(),
            reviewable: 10,
            churn: 100,
            changed: 10,
            synth_outcome: Some("accepted".to_string()),
            verifier_ms: None,
            synth_ms: None,
            prep: None,
            route_class: None,
            template: None,
            clusters: 0,
            verifier_responses: Vec::new(),
            extra: json!({}),
        }
    }
}

/// One synthetic capture file as `(file_name, content)`. Lane
/// pairs are `(usage entry, stats entry)`.
fn capture(run_id: &str, lanes: &[(Value, Value)], opts: &CapOpts) -> (String, String) {
    let mut finder_concat: Vec<Value> = Vec::new();
    for (usage_entry, _stats) in lanes {
        if let Some(responses) = usage_entry["usage_responses"].as_array() {
            finder_concat.extend(responses.iter().cloned());
        }
    }
    let clusters: Vec<Value> = (0..opts.clusters).map(|i| json!({ "i": i })).collect();
    let mut doc = json!({
        "capture_schema_version": 15,
        "run_id": run_id,
        "engine_version": "test",
        "gate_ran": true,
        "degraded": opts.synth_outcome.is_none(),
        "started_at": opts.started,
        "finished_at": "2026-12-31T10:00:00Z",
        "finder_usage_responses": finder_concat,
        "verifier_usage_responses": opts.verifier_responses,
        "finder_lane_usage_responses": lanes.iter().map(|(u, _)| u.clone()).collect::<Vec<_>>(),
        "finder_lane_loop_stats": lanes.iter().map(|(_, s)| s.clone()).collect::<Vec<_>>(),
        "clusters": clusters,
        "dropped": [],
        "lane_skips": [],
        "lane_failures": [],
        "changed_files": opts.changed,
        "reviewable_files": opts.reviewable,
        "total_churn": opts.churn,
        "synth_attempts": 1,
    });
    match &opts.synth_outcome {
        Some(outcome) => doc["synth_outcome"] = json!(outcome),
        None => doc["synth_outcome"] = Value::Null,
    }
    if let Some(v) = opts.verifier_ms {
        doc["verifier_ms"] = json!(v);
    }
    if let Some(v) = opts.synth_ms {
        doc["synth_ms"] = json!(v);
    }
    if let Some((prep, listing, fetch)) = opts.prep {
        doc["prep_ms"] = json!(prep);
        doc["prep_listing_ms"] = json!(listing);
        doc["prep_fetch_ms"] = json!(fetch);
    }
    if let Some(route) = &opts.route_class {
        doc["route_class"] = json!(route);
    }
    if let Some(template) = &opts.template {
        doc["system_template_sha256"] = json!(template);
    }
    if let Some(extra_obj) = opts.extra.as_object() {
        for (key, value) in extra_obj {
            doc[key] = value.clone();
        }
    }
    (format!("run-{run_id}.json"), doc.to_string())
}

/// Single-lane echoed run: wall = tool + model_send.
fn std_run(
    run_id: &str,
    opts: &CapOpts,
    tool: u64,
    model_send: u64,
    saving: u64,
    responses: &[Value],
) -> (String, String) {
    let lane = lane_usage("core/correctness", "model-a", responses);
    let stats = stats_json(
        "core/correctness",
        Some(tool),
        Some(model_send),
        Some(saving),
        1,
        2,
        2,
    );
    capture(run_id, &[(lane, stats)], opts)
}

fn timeline(entries: &[(&str, &str, &str, &str)]) -> Vec<RegimeEntry> {
    entries
        .iter()
        .map(|(from, engine, route, diet)| RegimeEntry {
            effective_from: (*from).to_string(),
            engine_regime: (*engine).to_string(),
            route_class: (*route).to_string(),
            diet_plateau: (*diet).to_string(),
            evidence_ref: "test".to_string(),
        })
        .collect()
}

fn base_timeline() -> Vec<RegimeEntry> {
    timeline(&[(
        "2026-01-01T00:00:00Z",
        "in_process",
        "",
        "evict_rewrite@160k",
    )])
}

fn test_params() -> AggregatorParams {
    AggregatorParams {
        gate_sha: "testbase".to_string(),
        ..AggregatorParams::default()
    }
}

fn gate<'a>(report: &'a Report, name: &str) -> &'a h0_aggregator::GateOutcome {
    report
        .gates
        .iter()
        .find(|g| g.gate == name)
        .expect("gate present")
}

fn cell<'a>(report: &'a Report, engine: &str) -> &'a h0_aggregator::CellReport {
    report
        .cells
        .iter()
        .find(|c| c.key.engine_regime == engine)
        .expect("cell present")
}

// --- Design §9 pin 1: subset reconciliation -------------------------------

#[test]
fn pin1_subset_reconciliation_and_anomaly() {
    let opts = CapOpts::default();
    let responses = vec![
        usage(1000, Some(800), Some(100), Some(100), 0),
        usage(1000, Some(800), None, Some(100), 0),
        usage(100, Some(200), None, None, 0),
    ];
    let run = std_run("r1", &opts, 10, 90, 0, &responses);
    let mut params = test_params();
    params.descriptive_floor = 1;
    let report = aggregate(&[run], &base_timeline(), &[], &[], &[], &params).expect("aggregate");
    let found = &report.cells[0];
    let est = &found.estimators;
    // Measurable: first two rows. R = 1600/2000. R_legs = 1600/1900.
    assert!(approx(est.e4_cache_ratio.expect("R"), 0.8));
    assert!(approx(
        est.e4_legs_ratio_sensitivity.expect("R_legs"),
        1600.0 / 1900.0
    ));
    assert_eq!(found.coverage.measurable, 2);
    assert_eq!(found.coverage.invalid_legs, 1);
    // Row 2 present legs (900) != prompt (1000): subset mismatch.
    assert_eq!(found.coverage.legs_only, 0);
    assert!(found
        .flags
        .iter()
        .any(|f| f.starts_with("subset_mismatch_n=1")));

    // Aggregate anomaly: every row reports cache_read above prompt.
    let anomaly_run = std_run(
        "r2",
        &opts,
        10,
        90,
        0,
        &[usage(100, Some(200), None, None, 0)],
    );
    let report =
        aggregate(&[anomaly_run], &base_timeline(), &[], &[], &[], &params).expect("aggregate");
    assert!(report.cells[0].flags.iter().any(|f| f == "ratio_anomaly"));
}

// --- Design §9 pin 2: blind rows ------------------------------------------

#[test]
fn pin2_blind_rows_and_first_send() {
    let opts = CapOpts::default();
    let responses = vec![Value::Null, usage(1000, Some(800), None, Some(200), 0)];
    let run = std_run("r1", &opts, 10, 90, 0, &responses);
    let mut params = test_params();
    params.descriptive_floor = 1;
    let report = aggregate(&[run], &base_timeline(), &[], &[], &[], &params).expect("aggregate");
    let found = &report.cells[0];
    assert_eq!(found.coverage.all_sends, 2);
    assert!(approx(found.coverage.coverage.expect("cov"), 0.5));
    let lane = report
        .lane_cells
        .iter()
        .find(|l| l.lane_id == "core/correctness")
        .expect("lane cell");
    assert_eq!(lane.first_blind, 1);
    assert_eq!(lane.first_measurable, 0);
    assert!(approx(lane.blind_first_rate.expect("rate"), 1.0));
}

// --- Design §9 pin 3: batch-1 counterexample ------------------------------

#[test]
fn pin3_batch1_high_share_zero_saving_declines_b3() {
    let opts = CapOpts::default();
    let mut inputs = Vec::new();
    for i in 0..20 {
        let responses = vec![usage(1000, Some(500), None, Some(500), 1)];
        inputs.push(std_run(&format!("r{i:02}"), &opts, 900, 100, 0, &responses));
    }
    let report =
        aggregate(&inputs, &base_timeline(), &[], &[], &[], &test_params()).expect("aggregate");
    let found = &report.cells[0];
    assert!(approx(
        found.estimators.e1_tool_wall_share.point.expect("S"),
        0.9
    ));
    assert!(approx(
        found.estimators.e2_expected_saving.point.expect("X"),
        0.0
    ));
    assert!(approx(
        found.estimators.e3_batch.batch1_share.expect("b1"),
        1.0
    ));
    let b3 = gate(&report, "B3");
    assert_eq!(b3.verdict, "decline", "evidence: {}", b3.evidence);
}

// --- Design §9 pin 4: wall-weighting ---------------------------------------

#[test]
fn pin4_wall_weighting_ratio_of_sums() {
    let opts = CapOpts::default();
    let a = std_run(
        "ra",
        &opts,
        10,
        0,
        0,
        &[usage(100, Some(0), None, Some(100), 0)],
    );
    let b = std_run(
        "rb",
        &opts,
        50,
        950,
        0,
        &[usage(100, Some(0), None, Some(100), 0)],
    );
    let mut params = test_params();
    params.descriptive_floor = 1;
    let report = aggregate(&[a, b], &base_timeline(), &[], &[], &[], &params).expect("aggregate");
    let est = &report.cells[0].estimators;
    assert!(approx(
        est.e1_tool_wall_share.point.expect("S"),
        60.0 / 1010.0
    ));
    assert!(approx(est.median_share_descriptive.expect("median"), 0.525));
}

// --- Design §9 pin 5: no pooling across regimes ----------------------------

#[test]
fn pin5_no_pooling_across_regimes() {
    let tl = timeline(&[
        (
            "2026-01-01T00:00:00Z",
            "in_process",
            "",
            "evict_rewrite@160k",
        ),
        (
            "2026-06-01T00:00:00Z",
            "oci_binary",
            "",
            "evict_rewrite@160k",
        ),
    ]);
    let mut inputs = Vec::new();
    for i in 0..20 {
        let jan = CapOpts {
            started: JAN.to_string(),
            ..CapOpts::default()
        };
        inputs.push(std_run(
            &format!("jan{i:02}"),
            &jan,
            500,
            500,
            400,
            &[usage(1000, Some(500), None, Some(500), 2)],
        ));
        let jul = CapOpts {
            started: JUL.to_string(),
            ..CapOpts::default()
        };
        inputs.push(std_run(
            &format!("jul{i:02}"),
            &jul,
            500,
            500,
            0,
            &[usage(1000, Some(500), None, Some(500), 1)],
        ));
    }
    let report = aggregate(&inputs, &tl, &[], &[], &[], &test_params()).expect("aggregate");
    assert_eq!(report.cells.len(), 2);
    let b3 = gate(&report, "B3");
    let b3_cell = b3.cell.as_ref().expect("b3 cell");
    assert_eq!(b3_cell.engine_regime, "oci_binary");
    // Gate statistic reads only the shipping (latest) regime: X = 0.
    assert!(approx(b3.stat.expect("b3 stat"), 0.0));
    assert!(approx(
        cell(&report, "in_process")
            .estimators
            .e2_expected_saving
            .point
            .expect("jan X"),
        0.4
    ));
}

// --- Design §9 pin 6: mixed model ------------------------------------------

#[test]
fn pin6_mixed_model_excluded() {
    let opts = CapOpts::default();
    let lane_a = lane_usage(
        "core/correctness",
        "model-a",
        &[usage(100, Some(0), None, Some(100), 0)],
    );
    let stats_a = stats_json("core/correctness", Some(1), Some(1), Some(0), 0, 0, 1);
    let lane_b = lane_usage(
        "core/security",
        "model-b",
        &[usage(100, Some(0), None, Some(100), 0)],
    );
    let stats_b = stats_json("core/security", Some(1), Some(1), Some(0), 0, 0, 1);
    let run = capture("mixed1", &[(lane_a, stats_a), (lane_b, stats_b)], &opts);
    let report =
        aggregate(&[run], &base_timeline(), &[], &[], &[], &test_params()).expect("aggregate");
    assert_eq!(report.accounting.mixed_model_excluded, 1);
    assert!(report.cells.is_empty());
}

// --- Design §9 pin 7: bucket edges -----------------------------------------

#[test]
fn pin7_bucket_edges_and_unstamped() {
    let cases: [(u64, u64, &str); 6] = [
        (5, 250, "B0"),
        (6, 250, "B1"),
        (15, 1500, "B1"),
        (16, 1500, "B2"),
        (60, 6000, "B2"),
        (61, 6000, "B3"),
    ];
    let mut inputs = Vec::new();
    for (idx, (files, churn, _want)) in cases.iter().enumerate() {
        let opts = CapOpts {
            reviewable: *files,
            churn: *churn,
            changed: *files,
            ..CapOpts::default()
        };
        inputs.push(std_run(
            &format!("b{idx}"),
            &opts,
            10,
            90,
            0,
            &[usage(100, Some(0), None, Some(100), 0)],
        ));
    }
    let zero = CapOpts {
        reviewable: 0,
        churn: 0,
        changed: 0,
        ..CapOpts::default()
    };
    inputs.push(std_run(
        "zero",
        &zero,
        10,
        90,
        0,
        &[usage(100, Some(0), None, Some(100), 0)],
    ));
    let report =
        aggregate(&inputs, &base_timeline(), &[], &[], &[], &test_params()).expect("aggregate");
    let counts = &report.cells[0].bucket_counts;
    assert_eq!(counts.get("B0"), Some(&1));
    assert_eq!(counts.get("B1"), Some(&2));
    assert_eq!(counts.get("B2"), Some(&2));
    assert_eq!(counts.get("B3"), Some(&1));
    assert_eq!(counts.get("unstamped"), Some(&1));
}

// --- Design §9 pin 8: bootstrap determinism --------------------------------

#[test]
fn pin8_bootstrap_determinism_and_exact_ci() {
    let opts = CapOpts::default();
    let a = std_run(
        "ra",
        &opts,
        10,
        90,
        2,
        &[usage(100, Some(0), None, Some(100), 0)],
    );
    let b = std_run(
        "rb",
        &opts,
        50,
        950,
        40,
        &[usage(100, Some(0), None, Some(100), 0)],
    );
    let mut params = test_params();
    params.descriptive_floor = 1;
    let first = aggregate(
        &[a.clone(), b.clone()],
        &base_timeline(),
        &[],
        &[],
        &[],
        &params,
    )
    .expect("aggregate");
    let second = aggregate(&[a, b], &base_timeline(), &[], &[], &[], &params).expect("aggregate");
    assert_eq!(render_markdown(&first), render_markdown(&second));
    assert_eq!(first.to_json(), second.to_json());
    let stat = &first.cells[0].estimators.e1_tool_wall_share;
    // Exact tuple pinned from the documented stream discipline
    // (fresh SplitMix64(seed) per cell-statistic, B replicates,
    // percentile_bounds indexing). Values filled from the first
    // gated run; any drift in stream/indexing breaks this pin.
    let (lo, hi) = (stat.ci_lo.expect("lo"), stat.ci_hi.expect("hi"));
    assert!((lo - PIN8_CI_LO).abs() < 1e-12, "lo {lo} != {PIN8_CI_LO}");
    assert!((hi - PIN8_CI_HI).abs() < 1e-12, "hi {hi} != {PIN8_CI_HI}");
    assert!(lo <= hi);
}

/// Pin-8 expected CI lower bound. The resample space is
/// {(10/100), (60/1100), (50/1000)} with masses {¼, ½, ¼}; the
/// 2.5%/97.5% precedent indices land in the extreme masses for
/// any conforming stream, pinning (0.05, 0.10) exactly.
const PIN8_CI_LO: f64 = 0.05;
/// Pin-8 expected CI upper bound (see `PIN8_CI_LO`).
const PIN8_CI_HI: f64 = 0.1;

// --- Design §9 pin 9: pre-ECHO rows ----------------------------------------

#[test]
fn pin9_pre_echo_rows_measure_cache_not_timing() {
    let opts = CapOpts::default();
    let mut inputs = Vec::new();
    for i in 0..20 {
        let lane = lane_usage(
            "core/correctness",
            "model-a",
            &[usage(1000, Some(800), None, Some(200), 1)],
        );
        let stats = stats_json("core/correctness", None, None, None, 0, 1, 1);
        inputs.push(capture(&format!("pre{i:02}"), &[(lane, stats)], &opts));
    }
    let report =
        aggregate(&inputs, &base_timeline(), &[], &[], &[], &test_params()).expect("aggregate");
    let found = &report.cells[0];
    assert_eq!(found.echo_state, "no_echo");
    assert!(approx(found.estimators.e4_cache_ratio.expect("R"), 0.8));
    let b3 = gate(&report, "B3");
    assert_eq!(b3.verdict, "unmeasurable");
    assert_eq!(b3.reason.as_deref(), Some("no_echo"));
}

// --- Design §9 pin 10: unknown additive fields -----------------------------

#[test]
fn pin10_unknown_fields_project_fine() {
    let opts = CapOpts {
        extra: json!({ "future_field": { "nested": [1, 2, 3] }, "another_future": "x" }),
        ..CapOpts::default()
    };
    let run = std_run(
        "r1",
        &opts,
        10,
        90,
        0,
        &[usage(100, Some(50), None, Some(50), 0)],
    );
    let report =
        aggregate(&[run], &base_timeline(), &[], &[], &[], &test_params()).expect("aggregate");
    assert_eq!(report.accounting.parse_excluded, 0);
    assert_eq!(report.cells.len(), 1);
}

// --- Design §9 pin 11: accounting identity + report order ------------------

#[test]
fn pin11_accounting_identity_and_report_order() {
    let opts = CapOpts::default();
    let ok = std_run(
        "ok1",
        &opts,
        10,
        90,
        0,
        &[usage(100, Some(50), None, Some(50), 0)],
    );
    let dup = std_run(
        "ok1",
        &opts,
        20,
        80,
        0,
        &[usage(100, Some(50), None, Some(50), 0)],
    );
    let mixed_lane_a = lane_usage(
        "core/correctness",
        "model-a",
        &[usage(100, Some(0), None, Some(100), 0)],
    );
    let mixed_stats_a = stats_json("core/correctness", Some(1), Some(1), Some(0), 0, 0, 1);
    let mixed_lane_b = lane_usage(
        "core/security",
        "model-b",
        &[usage(100, Some(0), None, Some(100), 0)],
    );
    let mixed_stats_b = stats_json("core/security", Some(1), Some(1), Some(0), 0, 0, 1);
    let mixed = capture(
        "mixed1",
        &[(mixed_lane_a, mixed_stats_a), (mixed_lane_b, mixed_stats_b)],
        &opts,
    );
    let partial_opts = CapOpts {
        synth_outcome: None,
        reviewable: 0,
        churn: 0,
        changed: 0,
        ..CapOpts::default()
    };
    let partial = std_run(
        "part1",
        &partial_opts,
        10,
        90,
        0,
        &[usage(100, Some(50), None, Some(50), 0)],
    );
    let inputs = vec![
        ok,
        dup,
        ("run-bad.json".to_string(), "not json".to_string()),
        (
            "run-nosplit.json".to_string(),
            json!({ "run_id": "x" }).to_string(),
        ),
        mixed,
        partial,
    ];
    let report =
        aggregate(&inputs, &base_timeline(), &[], &[], &[], &test_params()).expect("aggregate");
    let acc = &report.accounting;
    assert_eq!(acc.files_seen, 6);
    assert_eq!(acc.parse_excluded, 2);
    assert_eq!(acc.duplicate_run_id, 1);
    assert_eq!(acc.mixed_model_excluded, 1);
    assert_eq!(acc.partial_captures, 1);
    assert_eq!(acc.complete_captures, 1);
    assert_eq!(acc.partial_in_cells, 1);
    assert_eq!(acc.complete_in_cells, 1);
    let md = render_markdown(&report);
    let accounting_at = md.find("## Accounting").expect("accounting section");
    let ntable_at = md.find("## N-table").expect("n-table section");
    let verdicts_at = md.find("## Gate verdicts").expect("verdicts section");
    assert!(accounting_at < ntable_at && ntable_at < verdicts_at);
}

// --- Design §9 pin 12: expiry splits tool-wall only -------------------------

#[test]
fn pin12_expiry_tool_wall_only() {
    let boundaries = vec![PrereqBoundary {
        effective_from: "2026-06-01T00:00:00Z".to_string(),
        applies_to: AppliesTo::ToolWall,
        reference: "#748 blob-cache shape".to_string(),
    }];
    let mut inputs = Vec::new();
    for i in 0..20 {
        inputs.push(std_run(
            &format!("jan{i:02}"),
            &CapOpts::default(),
            500,
            500,
            400,
            &[usage(1000, Some(500), None, Some(500), 2)],
        ));
        inputs.push(std_run(
            &format!("jul{i:02}"),
            &CapOpts {
                started: JUL.to_string(),
                ..CapOpts::default()
            },
            500,
            500,
            0,
            &[usage(1000, Some(500), None, Some(500), 1)],
        ));
    }
    let report = aggregate(
        &inputs,
        &base_timeline(),
        &boundaries,
        &[],
        &[],
        &test_params(),
    )
    .expect("aggregate");
    let b3 = gate(&report, "B3");
    assert_eq!(b3.n, 20, "evidence: {}", b3.evidence);
    assert_eq!(b3.verdict, "decline");
    // Cache estimator unaffected by the tool-wall boundary: all
    // 40 runs' responses remain measurable in the cell.
    assert_eq!(report.cells[0].n_measurable, 40);
    assert_eq!(report.cells[0].n_runs, 40);
}

/// Design §9 pin 12 companion: a cache-family boundary expires
/// only the cache estimators (H2 Δ groups), never tool-wall.
#[test]
fn pin12b_cache_expiry_filters_h2_groups() {
    let boundaries = vec![PrereqBoundary {
        effective_from: "2026-06-01T00:00:00Z".to_string(),
        applies_to: AppliesTo::Cache,
        reference: "#745 diet shapes cache denominators".to_string(),
    }];
    let mut inputs = h2_inputs(JAN, 200);
    inputs.extend(h2_inputs(JUL, 100));
    let report = aggregate(
        &inputs,
        &base_timeline(),
        &boundaries,
        &[],
        &[],
        &test_params(),
    )
    .expect("aggregate");
    // Only the July (Δ=0) cohort survives the cache boundary.
    let h2 = gate(&report, "H2");
    assert_eq!(h2.verdict, "decline", "evidence: {}", h2.evidence);
}

// --- Diet plateau sub-axis ---------------------------------------------------

#[test]
fn diet_plateau_subaxis_splits_cells() {
    let tl = timeline(&[
        ("2026-01-01T00:00:00Z", "in_process", "", "append_only@160k"),
        ("2026-06-01T00:00:00Z", "in_process", "", "append_only@80k"),
    ]);
    let a = std_run(
        "a",
        &CapOpts::default(),
        10,
        90,
        0,
        &[usage(100, Some(0), None, Some(100), 0)],
    );
    let b = std_run(
        "b",
        &CapOpts {
            started: JUL.to_string(),
            ..CapOpts::default()
        },
        10,
        90,
        0,
        &[usage(100, Some(0), None, Some(100), 0)],
    );
    let report = aggregate(&[a, b], &tl, &[], &[], &[], &test_params()).expect("aggregate");
    assert_eq!(report.cells.len(), 2);
    let diets: Vec<&str> = report
        .cells
        .iter()
        .map(|c| c.key.diet_plateau.as_str())
        .collect();
    assert!(diets.contains(&"append_only@160k"));
    assert!(diets.contains(&"append_only@80k"));
}

// --- HV prerequisite cap -------------------------------------------------------

#[test]
fn hv_caps_at_prereq_835_until_deployed() {
    let opts = CapOpts {
        verifier_ms: Some(900),
        synth_ms: Some(100),
        clusters: 15,
        verifier_responses: vec![usage(500, Some(100), None, Some(400), 0)],
        ..CapOpts::default()
    };
    let mut inputs = Vec::new();
    for i in 0..20 {
        inputs.push(std_run(
            &format!("v{i:02}"),
            &opts,
            100,
            900,
            10,
            &[usage(1000, Some(500), None, Some(500), 1)],
        ));
    }
    let boundaries = vec![PrereqBoundary {
        effective_from: "2026-06-01T00:00:00Z".to_string(),
        applies_to: AppliesTo::Verifier,
        reference: "#835 deadline-raced sends".to_string(),
    }];
    let report = aggregate(
        &inputs,
        &base_timeline(),
        &boundaries,
        &[],
        &[],
        &test_params(),
    )
    .expect("aggregate");
    let hv = gate(&report, "HV");
    assert_eq!(hv.verdict, "unmeasurable");
    assert_eq!(hv.reason.as_deref(), Some("prereq_835"));
}

/// Heavy-bucket runs for the HV arm: both verifier-tail
/// buckets at the gate floor, tail share 900/1000 over the
/// 20% prior, so a lifted cap reaches the build arm and a
/// capped one still caps.
fn hv_heavy_inputs() -> Vec<(String, String)> {
    let mut inputs = Vec::new();
    for (prefix, clusters) in [("vh", 15usize), ("vw", 30usize)] {
        let opts = CapOpts {
            verifier_ms: Some(900),
            synth_ms: Some(100),
            clusters,
            verifier_responses: vec![usage(500, Some(100), None, Some(400), 0)],
            ..CapOpts::default()
        };
        for i in 0..20 {
            inputs.push(std_run(
                &format!("{prefix}{i:02}"),
                &opts,
                100,
                900,
                10,
                &[usage(1000, Some(500), None, Some(500), 1)],
            ));
        }
    }
    inputs
}

#[test]
fn hv_lifts_off_prereq_cap_via_entrance_override() {
    // Only explicit truthy spellings lift the cap; unset or
    // unrecognised values stay capped so shipped gate
    // behaviour is unchanged when no override is supplied.
    assert!(!prereq_835_deployed_override(None));
    assert!(!test_params().prereq_835_deployed);
    assert!(prereq_835_deployed_override(Some("1")));
    assert!(prereq_835_deployed_override(Some("true")));
    assert!(!prereq_835_deployed_override(Some("0")));
    assert!(!prereq_835_deployed_override(Some("false")));
    assert!(!prereq_835_deployed_override(Some("yes")));

    let inputs = hv_heavy_inputs();
    let capped = aggregate(&inputs, &base_timeline(), &[], &[], &[], &test_params())
        .expect("aggregate capped");
    let hv = gate(&capped, "HV");
    assert_eq!(hv.verdict, "unmeasurable");
    assert_eq!(hv.reason.as_deref(), Some("prereq_835"));

    // Lifted through the same parser the operator entrance
    // uses: the tail statistic reaches the build arm instead
    // of reporting the prerequisite cap at n=0.
    let mut lifted_params = test_params();
    lifted_params.prereq_835_deployed = prereq_835_deployed_override(Some("1"));
    let lifted = aggregate(&inputs, &base_timeline(), &[], &[], &[], &lifted_params)
        .expect("aggregate lifted");
    let hv = gate(&lifted, "HV");
    assert_eq!(hv.verdict, "build", "evidence: {}", hv.evidence);
    assert_eq!(hv.reason, None);
    assert_eq!(hv.n, 20);
}

// --- H2 trigger (spec rule) ----------------------------------------------------

fn h2_inputs(started: &str, later_cr: u64) -> Vec<(String, String)> {
    let mut inputs = Vec::new();
    for i in 0..20 {
        let lane0 = lane_usage(
            "core/correctness",
            "model-a",
            &[usage(1000, Some(100), None, Some(900), 0)],
        );
        let stats0 = stats_json("core/correctness", Some(10), Some(90), Some(0), 0, 0, 1);
        let lane1 = lane_usage(
            "core/security",
            "model-a",
            &[usage(1000, Some(later_cr), None, Some(1000 - later_cr), 0)],
        );
        let stats1 = stats_json("core/security", Some(10), Some(90), Some(0), 0, 0, 1);
        let lane2 = lane_usage(
            "core/performance",
            "model-a",
            &[usage(1000, Some(later_cr), None, Some(1000 - later_cr), 0)],
        );
        let stats2 = stats_json("core/performance", Some(10), Some(90), Some(0), 0, 0, 1);
        inputs.push(capture(
            &format!("h{started}-{i:02}"),
            &[(lane0, stats0), (lane1, stats1), (lane2, stats2)],
            &CapOpts {
                started: started.to_string(),
                ..CapOpts::default()
            },
        ));
    }
    inputs
}

#[test]
fn h2_trigger_redesign_and_decline() {
    // Δ = 100 tok, lane-0 median 100: CI lower > 0 and Δ ≥ 10%.
    let report = aggregate(
        &h2_inputs(JAN, 200),
        &base_timeline(),
        &[],
        &[],
        &[],
        &test_params(),
    )
    .expect("aggregate");
    let h2 = gate(&report, "H2");
    assert_eq!(h2.verdict, "redesign", "evidence: {}", h2.evidence);

    // Δ = 0 with degenerate CI at 0: decline.
    let report = aggregate(
        &h2_inputs(JAN, 100),
        &base_timeline(),
        &[],
        &[],
        &[],
        &test_params(),
    )
    .expect("aggregate");
    let h2 = gate(&report, "H2");
    assert_eq!(h2.verdict, "decline", "evidence: {}", h2.evidence);
}

// --- Min-N blocks passage -------------------------------------------------------

#[test]
fn under_min_n_never_passes() {
    let opts = CapOpts::default();
    let mut inputs = Vec::new();
    for i in 0..19 {
        inputs.push(std_run(
            &format!("n{i:02}"),
            &opts,
            500,
            500,
            500,
            &[usage(1000, Some(500), None, Some(500), 2)],
        ));
    }
    let report =
        aggregate(&inputs, &base_timeline(), &[], &[], &[], &test_params()).expect("aggregate");
    let b3 = gate(&report, "B3");
    assert_eq!(b3.verdict, "unmeasurable");
    assert_eq!(b3.reason.as_deref(), Some("n"));
}

// --- Route derivation fallbacks ---------------------------------------------------

#[test]
fn route_echo_beats_timeline_beats_unknown() {
    let tl = timeline(&[(
        "2026-01-01T00:00:00Z",
        "in_process",
        "public",
        "evict_rewrite@160k",
    )]);
    let echoed = std_run(
        "echoed",
        &CapOpts {
            route_class: Some("local".to_string()),
            ..CapOpts::default()
        },
        10,
        90,
        0,
        &[usage(100, Some(0), None, Some(100), 0)],
    );
    let from_timeline = std_run(
        "tl",
        &CapOpts::default(),
        10,
        90,
        0,
        &[usage(100, Some(0), None, Some(100), 0)],
    );
    let report =
        aggregate(&[echoed, from_timeline], &tl, &[], &[], &[], &test_params()).expect("aggregate");
    let routes: Vec<&str> = report
        .cells
        .iter()
        .map(|c| c.key.route_class.as_str())
        .collect();
    assert!(routes.contains(&"local"));
    assert!(routes.contains(&"public"));

    let no_timeline_report = aggregate(
        &[std_run(
            "u",
            &CapOpts::default(),
            10,
            90,
            0,
            &[usage(100, Some(0), None, Some(100), 0)],
        )],
        &[],
        &[],
        &[],
        &[],
        &test_params(),
    )
    .expect("aggregate");
    assert_eq!(no_timeline_report.cells[0].key.route_class, "route_unknown");
    assert_eq!(no_timeline_report.cells[0].key.engine_regime, "unsegmented");
    // Unsegmented cells cannot pass gates.
    assert_eq!(gate(&no_timeline_report, "B3").verdict, "unmeasurable");
}

// --- Template hash segment ---------------------------------------------------------

#[test]
fn template_hash_unavailable_until_stamped() {
    let plain = std_run(
        "p",
        &CapOpts::default(),
        10,
        90,
        0,
        &[usage(100, Some(0), None, Some(100), 0)],
    );
    let stamped = std_run(
        "s",
        &CapOpts {
            template: Some("0123456789abcdef0123456789abcdef".to_string()),
            ..CapOpts::default()
        },
        10,
        90,
        0,
        &[usage(100, Some(0), None, Some(100), 0)],
    );
    let report = aggregate(
        &[plain, stamped],
        &base_timeline(),
        &[],
        &[],
        &[],
        &test_params(),
    )
    .expect("aggregate");
    let templates: Vec<&str> = report
        .cells
        .iter()
        .map(|c| c.key.system_template_sha256.as_str())
        .collect();
    assert!(templates.contains(&"hash_unavailable"));
    assert!(templates.contains(&"0123456789abcdef0123456789abcdef"));
}

// --- Modelled E2 fallback is labelled and blocked -----------------------------------

#[test]
fn modelled_e2_cannot_pass_b3() {
    let opts = CapOpts::default();
    let mut inputs = Vec::new();
    for i in 0..20 {
        let lane = lane_usage(
            "core/correctness",
            "model-a",
            &[usage(1000, Some(500), None, Some(500), 4)],
        );
        // batch_saving absent, tool/model present.
        let stats = stats_json("core/correctness", Some(400), Some(600), None, 5, 20, 5);
        inputs.push(capture(&format!("m{i:02}"), &[(lane, stats)], &opts));
    }
    let taps: Vec<LabTapRow> = (0..40)
        .map(|i| LabTapRow {
            lane: "core/correctness".to_string(),
            round: i / 4,
            duration_ms: 10 + u64::from(i % 5) * 10,
            binary_sha256: "digest-a".to_string(),
        })
        .collect();
    let report =
        aggregate(&inputs, &base_timeline(), &[], &taps, &[], &test_params()).expect("aggregate");
    let b3 = gate(&report, "B3");
    assert_eq!(b3.verdict, "unmeasurable");
    assert_eq!(b3.reason.as_deref(), Some("modelled_only"));
    assert!(report.cells[0].estimators.e2_modelled_point.is_some());
    assert_eq!(report.lab.n_rows, 40);
}

// --- File entrance -------------------------------------------------------------------

#[test]
fn aggregate_dirs_enumerates_run_files_sorted() {
    let dir = tempfile::tempdir().expect("tempdir");
    let opts = CapOpts::default();
    for (name, content) in [
        std_run(
            "b2",
            &opts,
            10,
            90,
            0,
            &[usage(100, Some(0), None, Some(100), 0)],
        ),
        std_run(
            "a1",
            &opts,
            10,
            90,
            0,
            &[usage(100, Some(0), None, Some(100), 0)],
        ),
    ] {
        std::fs::write(dir.path().join(name), content).expect("write fixture");
    }
    std::fs::write(dir.path().join("SCHEMA"), "15").expect("write stamp");
    let report = aggregate_dirs(
        &[dir.path()],
        &base_timeline(),
        &[],
        &[],
        &[],
        &test_params(),
    )
    .expect("aggregate dirs");
    assert_eq!(report.accounting.files_seen, 2);
    assert_eq!(report.cells[0].n_runs, 2);
}

// --- Operator tool entrance (ignored; run explicitly with env) ------------------------

/// Truthy spellings for the `CADUCEUS_H0_PREREQ_835_DEPLOYED`
/// entrance override. Strict on purpose: an unrecognised
/// value must never lift the HV cap by accident, so anything
/// but `1`/`true` leaves the deployed flag false.
fn prereq_835_deployed_override(raw: Option<&str>) -> bool {
    matches!(raw.map(|value| value.trim()), Some("1") | Some("true"))
}

/// Runnable tool entrance over real capture dirs:
/// `CADUCEUS_H0_CAPTURE_DIRS` (`:`-separated, first/winning
/// dir first), optional `CADUCEUS_H0_TIMELINE` (JSON file of
/// regime entries), `CADUCEUS_H0_BOUNDARIES` (JSON file),
/// `CADUCEUS_H0_GATE_SHA`, `CADUCEUS_H0_CORE_PACK_TOKENS`,
/// `CADUCEUS_H0_PREREQ_835_DEPLOYED` (set `1` once #835/S4
/// is deployed to lift the HV prerequisite cap; unset keeps
/// the cap), `CADUCEUS_H0_REPORT_MD` / `CADUCEUS_H0_REPORT_JSON`
/// outputs.
#[test]
#[ignore = "operator tool entrance: set CADUCEUS_H0_CAPTURE_DIRS and run with --ignored"]
fn h0_tool_run() {
    let dirs_env =
        std::env::var("CADUCEUS_H0_CAPTURE_DIRS").expect("CADUCEUS_H0_CAPTURE_DIRS must be set");
    let dirs: Vec<PathBuf> = dirs_env.split(':').map(PathBuf::from).collect();
    let dir_refs: Vec<&Path> = dirs.iter().map(|p| p.as_path()).collect();
    let timeline: Vec<RegimeEntry> = match std::env::var("CADUCEUS_H0_TIMELINE") {
        Ok(path) => {
            serde_json::from_str(&std::fs::read_to_string(path).expect("timeline file readable"))
                .expect("timeline JSON")
        }
        Err(_) => Vec::new(),
    };
    let boundaries: Vec<PrereqBoundary> = match std::env::var("CADUCEUS_H0_BOUNDARIES") {
        Ok(path) => {
            serde_json::from_str(&std::fs::read_to_string(path).expect("boundaries file readable"))
                .expect("boundaries JSON")
        }
        Err(_) => Vec::new(),
    };
    let mut params = test_params();
    params.gate_sha = std::env::var("CADUCEUS_H0_GATE_SHA").unwrap_or_default();
    if let Ok(tokens) = std::env::var("CADUCEUS_H0_CORE_PACK_TOKENS") {
        params.core_pack_tokens = tokens.parse().ok();
    }
    if let Ok(raw) = std::env::var("CADUCEUS_H0_PREREQ_835_DEPLOYED") {
        params.prereq_835_deployed = prereq_835_deployed_override(Some(&raw));
    }
    let report =
        aggregate_dirs(&dir_refs, &timeline, &boundaries, &[], &[], &params).expect("aggregate");
    let md_path =
        std::env::var("CADUCEUS_H0_REPORT_MD").unwrap_or_else(|_| "h0-report.md".to_string());
    let json_path =
        std::env::var("CADUCEUS_H0_REPORT_JSON").unwrap_or_else(|_| "h0-report.json".to_string());
    std::fs::write(&md_path, render_markdown(&report)).expect("report md written");
    std::fs::write(
        &json_path,
        serde_json::to_string_pretty(&report.to_json()).expect("report json"),
    )
    .expect("report json written");
}

// --- PR-H5a full (AGG-1..7): provenance consumption pins ---
// Provenance is read as stamped, never recomputed; image
// fields cross-tabulate per cell and never key it; B3
// verdict math is unchanged by provenance presence.

fn rep64(s: &str) -> String {
    s.repeat(64)
}

fn prov(
    version: u64,
    binary: Option<&str>,
    regime: Option<&str>,
    image: Option<&str>,
    repo: Option<&str>,
    pin: Option<&str>,
) -> Value {
    let mut extra = json!({ "capture_schema_version": version });
    if let Some(v) = binary {
        extra["worker_binary_sha256"] = json!(v);
    }
    if let Some(v) = regime {
        extra["execution_regime"] = json!(v);
    }
    if let Some(v) = image {
        extra["image_digest"] = json!(v);
    }
    if let Some(v) = repo {
        extra["image_repo_digest"] = json!(v);
    }
    if let Some(v) = pin {
        extra["image_pin_digest"] = json!(v);
    }
    extra
}

fn prov_opts(started: &str, extra: Value) -> CapOpts {
    CapOpts {
        started: started.to_string(),
        extra,
        ..CapOpts::default()
    }
}

fn prov_run(run_id: &str, opts: &CapOpts) -> (String, String) {
    std_run(
        run_id,
        opts,
        100,
        900,
        0,
        &[usage(100, Some(100), None, None, 2)],
    )
}

#[test]
fn agg2_agg7_schema_versions_and_unavailable_cohort() {
    let tl = timeline(&[
        (
            "2026-01-01T00:00:00Z",
            "in_process",
            "",
            "evict_rewrite@160k",
        ),
        (
            "2026-06-01T00:00:00Z",
            "oci_binary",
            "",
            "evict_rewrite@160k",
        ),
    ]);
    let bin = rep64("b");
    let inputs = vec![
        prov_run(
            "prov-jan-v15",
            &prov_opts(JAN, prov(15, None, None, None, None, None)),
        ),
        prov_run(
            "prov-jul-1",
            &prov_opts(
                JUL,
                prov(16, Some(&bin), Some("oci_binary"), None, None, None),
            ),
        ),
        prov_run(
            "prov-jul-2",
            &prov_opts(
                JUL,
                prov(16, Some(&bin), Some("oci_binary"), None, None, None),
            ),
        ),
    ];
    let report = aggregate(&inputs, &tl, &[], &[], &[], &test_params()).expect("aggregate");
    let inproc = cell(&report, "in_process");
    assert_eq!(
        inproc.provenance_unavailable, 1,
        "AGG-2: unstamped cohort counted"
    );
    assert_eq!(
        inproc.capture_schema_versions,
        std::collections::BTreeMap::from([(15u64, 1usize)]),
        "AGG-7: v15 cohort visible in the cell cross-tab"
    );
    let oci = cell(&report, "oci_binary");
    assert_eq!(oci.provenance_unavailable, 0);
    assert_eq!(
        oci.capture_schema_versions,
        std::collections::BTreeMap::from([(16u64, 2usize)]),
        "AGG-7: v16 cohort visible, not pooled silently"
    );
}

#[test]
fn agg3_regime_mismatch_flagged_cell_not_primary() {
    let tl = timeline(&[(
        "2026-01-01T00:00:00Z",
        "oci_binary",
        "",
        "evict_rewrite@160k",
    )]);
    let mismatched = vec![prov_run(
        "prov-mismatch",
        &prov_opts(
            JUL,
            prov(16, Some(&rep64("a")), Some("in_process"), None, None, None),
        ),
    )];
    let report = aggregate(&mismatched, &tl, &[], &[], &[], &test_params()).expect("aggregate");
    let c = cell(&report, "oci_binary");
    assert_eq!(c.provenance_timeline_mismatch, 1);
    assert!(
        c.flags.iter().any(|f| f == "provenance_timeline_mismatch"),
        "mismatch flagged on the cell: {:?}",
        c.flags
    );
    let b3 = gate(&report, "B3");
    assert_eq!(b3.verdict, "unmeasurable");
    assert!(b3.cell.is_none(), "mismatched cell excluded from primary");

    // Control: the same run stamped with the timeline regime hosts the primary.
    let clean = vec![prov_run(
        "prov-mismatch",
        &prov_opts(
            JUL,
            prov(16, Some(&rep64("a")), Some("oci_binary"), None, None, None),
        ),
    )];
    let report = aggregate(&clean, &tl, &[], &[], &[], &test_params()).expect("aggregate");
    assert_eq!(cell(&report, "oci_binary").provenance_timeline_mismatch, 0);
    assert!(
        gate(&report, "B3").cell.is_some(),
        "clean cell hosts primary"
    );
}

#[test]
fn agg4_straddle_digest_flagged_and_excluded() {
    let tl = timeline(&[(
        "2026-01-01T00:00:00Z",
        "oci_binary",
        "",
        "evict_rewrite@160k",
    )]);
    let digest = rep64("d");
    let inputs = vec![
        prov_run(
            "prov-straddle-1",
            &prov_opts(
                JUL,
                prov(16, Some(&digest), Some("oci_binary"), None, None, None),
            ),
        ),
        prov_run(
            "prov-straddle-2",
            &prov_opts(
                JUL,
                prov(16, Some(&digest), Some("in_process"), None, None, None),
            ),
        ),
    ];
    let report = aggregate(&inputs, &tl, &[], &[], &[], &test_params()).expect("aggregate");
    assert_eq!(report.provenance_straddle_digests, vec![digest.clone()]);
    let c = cell(&report, "oci_binary");
    assert!(
        c.flags.iter().any(|f| f == "regime:straddle"),
        "straddling cell flagged: {:?}",
        c.flags
    );
    assert!(
        gate(&report, "B3").cell.is_none(),
        "straddling cell not primary"
    );
}

#[test]
fn agg5_image_crosstab_mode_distinct_pin_rate() {
    let tl = timeline(&[(
        "2026-01-01T00:00:00Z",
        "oci_binary",
        "",
        "evict_rewrite@160k",
    )]);
    let bin = rep64("b");
    let img_x = format!("sha256:{}", rep64("d"));
    let img_y = format!("sha256:{}", rep64("e"));
    let pin = format!("sha256:{}", rep64("c"));
    let repo_match = format!("registry.example/worker@sha256:{}", rep64("c"));
    let repo_other = format!("registry.example/worker@sha256:{}", rep64("f"));
    let inputs = vec![
        prov_run(
            "prov-img-1",
            &prov_opts(
                JUL,
                prov(
                    16,
                    Some(&bin),
                    Some("oci_binary"),
                    Some(&img_x),
                    Some(&repo_match),
                    Some(&pin),
                ),
            ),
        ),
        prov_run(
            "prov-img-2",
            &prov_opts(
                JUL,
                prov(
                    16,
                    Some(&bin),
                    Some("oci_binary"),
                    Some(&img_x),
                    Some(&repo_other),
                    Some(&pin),
                ),
            ),
        ),
        prov_run(
            "prov-img-3",
            &prov_opts(
                JUL,
                prov(16, Some(&bin), Some("oci_binary"), Some(&img_y), None, None),
            ),
        ),
    ];
    let report = aggregate(&inputs, &tl, &[], &[], &[], &test_params()).expect("aggregate");
    let c = cell(&report, "oci_binary");
    assert_eq!(c.image_digest_mode.as_deref(), Some(img_x.as_str()));
    assert_eq!(c.image_digest_distinct, 2);
    assert_eq!(c.pin_match_rate, Some(0.5), "1 of 2 stamped pairs match");
    assert_eq!(
        c.key.engine_regime, "oci_binary",
        "image never keys the cell"
    );
}

#[test]
fn agg6_absence_causes_distinguished() {
    let tl = timeline(&[
        (
            "2026-01-01T00:00:00Z",
            "in_process",
            "",
            "evict_rewrite@160k",
        ),
        (
            "2026-06-01T00:00:00Z",
            "oci_binary",
            "",
            "evict_rewrite@160k",
        ),
    ]);
    let image = format!("sha256:{}", rep64("d"));
    let inputs = vec![
        // OCI regime: image present, binary stamp absent.
        prov_run(
            "prov-agg6-oci",
            &prov_opts(
                JUL,
                prov(16, None, Some("oci_binary"), Some(&image), None, None),
            ),
        ),
        // In-process regime with an image stamp: anomaly.
        prov_run(
            "prov-agg6-inproc",
            &prov_opts(
                JAN,
                prov(
                    16,
                    Some(&rep64("a")),
                    Some("in_process"),
                    Some(&image),
                    None,
                    None,
                ),
            ),
        ),
    ];
    let report = aggregate(&inputs, &tl, &[], &[], &[], &test_params()).expect("aggregate");
    let oci = cell(&report, "oci_binary");
    assert_eq!(oci.worker_stamp_missing, 1);
    assert_eq!(oci.provenance_unavailable, 1);
    let inproc = cell(&report, "in_process");
    assert_eq!(inproc.in_process_with_image_anomaly, 1);
    assert_eq!(inproc.worker_stamp_missing, 0);
}

#[test]
fn agg_b3_math_unchanged_by_provenance_fields() {
    let tl = base_timeline();
    let plain = vec![prov_run("b3-plain", &CapOpts::default())];
    let stamped_opts = prov_opts(
        JAN,
        prov(16, Some(&rep64("a")), Some("in_process"), None, None, None),
    );
    let stamped = vec![prov_run("b3-plain", &stamped_opts)];
    let r1 = aggregate(&plain, &tl, &[], &[], &[], &test_params()).expect("aggregate plain");
    let r2 = aggregate(&stamped, &tl, &[], &[], &[], &test_params()).expect("aggregate stamped");
    assert_eq!(
        serde_json::to_value(&r1.gates).expect("gates plain"),
        serde_json::to_value(&r2.gates).expect("gates stamped"),
        "B3 verdict math identical with provenance present (PR1-segment shape)"
    );
}
