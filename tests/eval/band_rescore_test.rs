//! Band-rescore pins (issue #1008 evidence tooling): projection of
//! captured gate rows, production-decision identity at
//! `PRODUCTION_BANDS`, grid coverage, bootstrap determinism, and the
//! flip-classification semantics. The module is test-side (the
//! `tests/unit/h0_aggregator` precedent); the env-gated
//! `band_rescore_tool_run` entrance below is the operator tool over
//! real capture dirs — it prints the report JSON and writes nothing.

#[path = "band_rescore.rs"]
mod band_rescore;

use band_rescore::{
    band_grid, build_report, confidence_bucket, decide, identity, parse_dir_list,
    percentile_bounds, project_capture, ratio_ci, render_report, report_cohort, summary_line,
    BOOTSTRAP_SEED, GRID_DROP_MIN, GRID_HIGH_MIN, PER_CAPTURE_FLIP_PAIRS, REPORT_SCHEMA,
};
use caduceus::review::gate::{GateAction, GateBands, PRODUCTION_BANDS};
use serde_json::{json, Value};

fn capture_with(rows: Value) -> Value {
    json!({
        "capture_schema_version": 13,
        "run_id": "01TESTRUN00000000000000000",
        "pull_request": 42,
        "degraded": false,
        "started_at": "2026-12-18T12:00:00Z",
        "clusters": rows.get("clusters").cloned().unwrap_or(json!([])),
        "dropped": rows.get("dropped").cloned().unwrap_or(json!([])),
    })
}

#[allow(clippy::too_many_arguments)]
fn outcome_row(
    finding_id: &str,
    severity: &str,
    finder: u64,
    verdict: &str,
    verifier: u64,
    final_confidence: u64,
    action: &str,
    reason: &str,
) -> Value {
    json!({
        "finding_id": finding_id,
        "category": "correctness",
        "effective_severity": severity,
        "finder_confidence": finder,
        "evidence_resolved": true,
        "union_n": 2,
        "verifier": {"verdict": verdict, "confidence": verifier, "category_agrees": true},
        "verifier_error": null,
        "gate_action": action,
        "gate_reason": reason,
        "gate_stratum": "gated",
        "persisted_severity": severity,
        "persisted_confidence": final_confidence,
        "final_confidence": final_confidence,
    })
}

fn cluster_row(
    finding_id: &str,
    severity: &str,
    finder: u64,
    verdict: &str,
    verifier: u64,
    final_confidence: u64,
) -> Value {
    let (action, reason) = if verdict == "refuted" {
        ("drop", "refuted")
    } else if final_confidence < 40 {
        ("drop", "below_drop_band")
    } else {
        ("persist", "confirmed_high")
    };
    json!({ "representative": outcome_row(finding_id, severity, finder, verdict, verifier, final_confidence, action, reason) })
}

#[test]
fn grid_covers_lattice_and_contains_production_pair() {
    let grid = band_grid();
    assert_eq!(grid.len(), 104);
    assert!(grid.contains(&PRODUCTION_BANDS));
    for bands in &grid {
        assert!(bands.drop_min <= bands.high_min);
        assert!(bands.high_min % GRID_HIGH_MIN.2 == 0);
        assert!(bands.drop_min % GRID_DROP_MIN.2 == 0);
        assert!(bands.high_min >= GRID_HIGH_MIN.0 && bands.high_min <= GRID_HIGH_MIN.1);
        assert!(bands.drop_min >= GRID_DROP_MIN.0 && bands.drop_min <= GRID_DROP_MIN.1);
    }
}

#[test]
fn production_pair_is_identity_for_every_gate_row_shape() {
    let rows = vec![
        // Confirmed high, evidence resolved: persisted unchanged.
        (
            "confirmed_high",
            "blocking",
            85u64,
            "confirmed",
            90u64,
            85u64,
            "persist",
            "confirmed_high",
        ),
        // Confirmed below high band on a warning: band hold.
        (
            "band_hold",
            "warning",
            70,
            "confirmed",
            60,
            60,
            "persist",
            "band_hold",
        ),
        // Confirmed below high band on a blocking row: band downgrade.
        (
            "band_downgrade",
            "blocking",
            75,
            "confirmed",
            65,
            65,
            "persist",
            "band_downgrade",
        ),
        // Uncertain suggestion: suggestion band hold.
        (
            "suggestion_band_hold",
            "suggestion",
            50,
            "uncertain",
            55,
            50,
            "persist",
            "suggestion_band_hold",
        ),
        // Below drop band: dropped.
        (
            "below_drop_band",
            "warning",
            45,
            "confirmed",
            30,
            30,
            "drop",
            "below_drop_band",
        ),
        // Refuted: dropped regardless of confidence.
        (
            "refuted", "warning", 90, "refuted", 95, 90, "drop", "refuted",
        ),
    ];
    for (finding_id, severity, finder, verdict, verifier, final_confidence, action, reason) in rows
    {
        let record = capture_with(json!({
            "clusters": [json!({ "representative": outcome_row(
                finding_id, severity, finder, verdict, verifier, final_confidence, action, reason,
            ) })],
        }));
        let capture = project_capture(&record)
            .expect("project")
            .expect("pr-group");
        assert!(
            capture.projection_failures.is_empty(),
            "{finding_id}: {}",
            capture.projection_failures.join("; ")
        );
        assert_eq!(capture.rows.len(), 1, "{finding_id}");
        let row = &capture.rows[0];
        identity(row).unwrap_or_else(|e| panic!("{finding_id}: {e}"));
        assert_eq!(row.recorded_action, action);
        assert_eq!(row.recorded_reason, reason);
    }
}

#[test]
fn pass_through_and_error_rows_are_band_invariant() {
    let static_exempt = json!({
        "finding_id": "static_row",
        "category": "security",
        "effective_severity": "warning",
        "finder_confidence": 80,
        "evidence_resolved": false,
        "union_n": 0,
        "verifier": null,
        "verifier_error": null,
        "gate_action": "persist",
        "gate_reason": "static_exempt",
        "gate_stratum": "static_exempt",
        "persisted_severity": "warning",
        "persisted_confidence": 80,
        "final_confidence": null,
    });
    let legacy = json!({
        "finding_id": "legacy_row",
        "category": "style",
        "effective_severity": "suggestion",
        "finder_confidence": 40,
        "evidence_resolved": false,
        "union_n": 0,
        "verifier": null,
        "verifier_error": null,
        "gate_action": "persist",
        "gate_reason": "legacy_excluded",
        "gate_stratum": null,
        "persisted_severity": "suggestion",
        "persisted_confidence": 40,
        "final_confidence": null,
    });
    let error = json!({
        "finding_id": "error_row",
        "category": "performance",
        "effective_severity": "warning",
        "finder_confidence": 66,
        "evidence_resolved": true,
        "union_n": 1,
        "verifier": null,
        "verifier_error": "transport_transient",
        "gate_action": "persist",
        "gate_reason": "verifier_error",
        "gate_stratum": "verifier_error",
        "persisted_severity": "warning",
        "persisted_confidence": 66,
        "final_confidence": null,
    });
    let record = capture_with(json!({
        "clusters": [
            json!({ "representative": static_exempt }),
            json!({ "representative": legacy }),
            json!({ "representative": error }),
        ]
    }));
    let capture = project_capture(&record)
        .expect("project")
        .expect("pr-group");
    assert_eq!(capture.rows.len(), 3);
    for row in &capture.rows {
        identity(row).unwrap_or_else(|e| panic!("{}: {e}", row.finding_id));
        for (high, drop) in PER_CAPTURE_FLIP_PAIRS {
            let (action, _) = decide(
                row,
                GateBands {
                    high_min: high,
                    drop_min: drop,
                },
            );
            assert_eq!(
                action,
                GateAction::Persist,
                "{} at {high}/{drop}",
                row.finding_id
            );
        }
    }
}

#[test]
fn flips_follow_band_semantics() {
    // confirmed 85 final, evidence resolved: persists at 70/40,
    // drops (band path) when high_min rises to 90; recovers nothing.
    let record = capture_with(json!({
        "clusters": [cluster_row("a", "warning", 85, "confirmed", 90, 85)],
        "dropped": [outcome_row("b", "warning", 45, "confirmed", 30, 30, "drop", "below_drop_band")],
    }));
    let capture = project_capture(&record)
        .expect("project")
        .expect("pr-group");
    assert_eq!(capture.rows.len(), 2);
    let persist_row = &capture.rows[0];
    let drop_row = &capture.rows[1];
    identity(persist_row).expect("identity a");
    identity(drop_row).expect("identity b");
    let (action, reason) = decide(
        persist_row,
        GateBands {
            high_min: 90,
            drop_min: 40,
        },
    );
    assert_eq!(action, GateAction::Persist);
    assert_eq!(reason.as_str(), "band_hold");
    let (action, _) = decide(
        drop_row,
        GateBands {
            high_min: 70,
            drop_min: 25,
        },
    );
    assert_eq!(action, GateAction::Persist);
    let (action, _) = decide(
        persist_row,
        GateBands {
            high_min: 70,
            drop_min: 45,
        },
    );
    assert_eq!(action, GateAction::Persist);
    let (action, _) = decide(
        drop_row,
        GateBands {
            high_min: 70,
            drop_min: 45,
        },
    );
    assert_eq!(action, GateAction::Drop);
}

#[test]
fn static_path_guard_rows_compare_on_action_only() {
    let guarded = json!({
        "finding_id": "guarded",
        "category": "correctness",
        "effective_severity": "warning",
        "finder_confidence": 90,
        "evidence_resolved": true,
        "union_n": 1,
        "verifier": {"verdict": "confirmed", "confidence": 92, "category_agrees": false},
        "verifier_error": null,
        "gate_action": "persist",
        "gate_reason": "static_path_guard",
        "gate_stratum": "gated",
        "persisted_severity": "warning",
        "persisted_confidence": 90,
        "final_confidence": 90,
    });
    let record = capture_with(json!({ "clusters": [json!({ "representative": guarded })] }));
    let capture = project_capture(&record)
        .expect("project")
        .expect("pr-group");
    identity(&capture.rows[0]).expect("guard row identity on action");
}

#[test]
fn non_pr_captures_and_unprojectable_rows_are_counted() {
    let record = capture_with(json!({}));
    let mut record = record;
    record["pull_request"] = json!(0);
    assert!(project_capture(&record).expect("project").is_none());
    let missing_verifier = json!({
        "capture_schema_version": 13,
        "run_id": "01TESTRUN00000000000000000",
        "pull_request": 7,
        "degraded": false,
        "started_at": "2026-12-18T12:00:00Z",
        "clusters": [json!({ "representative": json!({
            "finding_id": "x",
            "category": "correctness",
            "effective_severity": "warning",
            "finder_confidence": 50,
            "evidence_resolved": true,
            "union_n": 1,
            "gate_action": "persist",
            "gate_reason": "band_hold",
            "gate_stratum": "gated",
        }) })],
        "dropped": [],
    });
    let capture = project_capture(&missing_verifier)
        .expect("project")
        .expect("pr-group");
    assert!(capture.rows.is_empty());
    assert_eq!(capture.projection_failures.len(), 1);
    assert!(capture.projection_failures[0].contains("verifier half"));
}

#[test]
fn cohort_report_counts_and_buckets_match_rows() {
    // a: confirmed 44 at 70/40 persists (band_hold); drops when
    // drop_min rises past 44. b: uncertain persists everywhere.
    // c: confirmed 36 drops at 70/40; recovers when drop_min <= 36.
    let record = capture_with(json!({
        "clusters": [
            json!({ "representative": outcome_row(
                "a", "warning", 44, "confirmed", 90, 44, "persist", "band_hold",
            ) }),
            json!({ "representative": outcome_row(
                "b", "suggestion", 50, "uncertain", 55, 50, "persist", "suggestion_band_hold",
            ) }),
        ],
        "dropped": [outcome_row("c", "warning", 45, "confirmed", 36, 36, "drop", "below_drop_band")],
    }));
    let capture = project_capture(&record)
        .expect("project")
        .expect("pr-group");
    let report = report_cohort("primary-schema13", vec![13], &[capture]);
    assert_eq!(report.captures, 1);
    assert_eq!(report.captures_with_rows, 1);
    assert_eq!(report.rows.outcome, 3);
    assert_eq!(report.identity.mismatches, Vec::<String>::new());
    assert_eq!(report.verdicts.get("confirmed"), Some(&2));
    assert_eq!(report.verdicts.get("uncertain"), Some(&1));
    assert_eq!(report.final_confidence_buckets.get("40_54"), Some(&2));
    assert_eq!(report.final_confidence_buckets.get("lt_40"), Some(&1));
    let production = report
        .grid
        .iter()
        .find(|p| p.high_min == 70 && p.drop_min == 40)
        .expect("production pair on grid");
    assert_eq!(production.suppressed, 0);
    assert_eq!(production.recovered, 0);
    assert_eq!(production.outcome_rows, 3);
    let tighter = report
        .grid
        .iter()
        .find(|p| p.high_min == 75 && p.drop_min == 45)
        .expect("(75, 45) on grid");
    assert_eq!(tighter.suppressed, 1);
    assert_eq!(tighter.suppressed_verdicts.get("confirmed"), Some(&1));
    assert_eq!(tighter.recovered, 0);
    let looser = report
        .grid
        .iter()
        .find(|p| p.high_min == 65 && p.drop_min == 35)
        .expect("(65, 35) on grid");
    assert_eq!(looser.suppressed, 0);
    assert_eq!(looser.recovered, 1);
    assert_eq!(
        looser.recovered_recorded_reasons.get("below_drop_band"),
        Some(&1)
    );
    let summary = &report.per_capture[0];
    assert_eq!(summary.outcome_rows, 3);
    assert_eq!(summary.flips.get("70_45").map(|f| f.suppressed), Some(1));
    assert_eq!(summary.flips.get("65_35").map(|f| f.recovered), Some(1));
    assert_eq!(
        summary.flips.get("70_40"),
        None,
        "production pair is not a flip column"
    );
}

#[test]
fn bootstrap_is_deterministic_and_excludes_zero_denominator_units() {
    let pairs = vec![(1, 10), (0, 10), (3, 10), (0, 0)];
    let a = ratio_ci(&pairs, BOOTSTRAP_SEED, 500);
    let b = ratio_ci(&pairs, BOOTSTRAP_SEED, 500);
    assert_eq!(a.point, b.point);
    assert_eq!(a.ci_lo, b.ci_lo);
    assert_eq!(a.ci_hi, b.ci_hi);
    // (0,0) is the only zero-denominator unit and every replicate
    // draws den = 10, so exactly one unit is excluded.
    assert_eq!(a.excluded_units, 1);
    let empty = ratio_ci(&[(0, 0)], BOOTSTRAP_SEED, 100);
    assert!(empty.point.is_none() && empty.ci_lo.is_none());
}

#[test]
fn percentile_bounds_match_stats_rs_indexing() {
    let sample: Vec<f64> = (1..=100).map(f64::from).collect();
    let (lo, hi) = percentile_bounds(&sample);
    assert_eq!(lo, 3.0);
    assert_eq!(hi, 98.0);
}

#[test]
fn confidence_buckets_cover_the_u8_range() {
    assert_eq!(confidence_bucket(0), "lt_40");
    assert_eq!(confidence_bucket(39), "lt_40");
    assert_eq!(confidence_bucket(40), "40_54");
    assert_eq!(confidence_bucket(54), "40_54");
    assert_eq!(confidence_bucket(55), "55_69");
    assert_eq!(confidence_bucket(69), "55_69");
    assert_eq!(confidence_bucket(70), "70_100");
    assert_eq!(confidence_bucket(100), "70_100");
}

#[test]
fn dir_list_parser_splits_on_colon() {
    let dirs = parse_dir_list("/a:/b::/c");
    assert_eq!(
        dirs.iter()
            .map(|d| d.display().to_string())
            .collect::<Vec<_>>(),
        vec!["/a", "/b", "/c"]
    );
}

#[test]
fn build_report_renders_full_json_for_fixture_dir() {
    let dir =
        std::env::temp_dir().join(format!("caduceus-band-rescore-pin-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let record = capture_with(json!({
        "clusters": [cluster_row("a", "warning", 85, "confirmed", 90, 85)],
    }));
    std::fs::write(
        dir.join("run-01TESTRUN00000000000000000.json"),
        serde_json::to_string(&record).expect("serialize"),
    )
    .expect("write");
    let other_schema = json!({
        "capture_schema_version": 5,
        "run_id": "01TESTRUN00000000000000001",
        "pull_request": 9,
        "degraded": true,
        "started_at": "2026-12-18T13:00:00Z",
        "clusters": [],
        "dropped": [],
    });
    std::fs::write(
        dir.join("run-01TESTRUN00000000000000001.json"),
        serde_json::to_string(&other_schema).expect("serialize"),
    )
    .expect("write");
    std::fs::write(dir.join("run-bad.json"), "not json").expect("write");
    std::fs::write(dir.join("SCHEMA"), "13").expect("write");
    let report = build_report(std::slice::from_ref(&dir)).expect("report");
    assert_eq!(report.inputs.files, 3);
    assert_eq!(report.inputs.parsed, 2);
    assert_eq!(report.inputs.unparseable, 1);
    assert_eq!(report.inputs.captures_outside_cohorts, 1);
    let leaf = dir
        .file_name()
        .expect("temp dir has a file name")
        .to_string_lossy()
        .into_owned();
    assert_eq!(report.inputs.dirs, vec![leaf]);
    assert_eq!(report.cohorts.len(), 1);
    assert_eq!(report.cohorts[0].name, "primary-schema13");
    let text = render_report(&report).expect("render");
    assert!(text.contains(REPORT_SCHEMA));
    assert!(text.contains("01TESTRUN00000000000000000"));
    assert!(!text.contains("01TESTRUN00000000000000001"));
    let line = summary_line(&report);
    assert!(line.contains("primary-schema13"));
    assert!(line.contains("identity matched 1/1"));
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[test]
fn build_report_serializes_absolute_dirs_as_leaf_names_only() {
    // An absolute operator-local path must never leak into the
    // published report: only the final path component is serialized
    // (#1159).
    let base =
        std::env::temp_dir().join(format!("caduceus-band-rescore-leaf-{}", std::process::id()));
    let nested = base.join("operator-local").join("capture-dir");
    std::fs::create_dir_all(&nested).expect("mkdir");
    let record = capture_with(json!({
        "clusters": [cluster_row("a", "warning", 85, "confirmed", 90, 85)],
    }));
    std::fs::write(
        nested.join("run-01TESTRUN00000000000000000.json"),
        serde_json::to_string(&record).expect("serialize"),
    )
    .expect("write");
    let report = build_report(std::slice::from_ref(&nested)).expect("report");
    assert_eq!(report.inputs.dirs, vec!["capture-dir".to_string()]);
    let text = render_report(&report).expect("render");
    assert!(!text.contains("operator-local"));
    assert!(!text.contains(&base.display().to_string()));
    std::fs::remove_dir_all(&base).expect("cleanup");
}

#[test]
fn build_report_never_serializes_unnamed_capture_paths() {
    // A path ending in `..` has no file_name(); the fallback must
    // emit a fixed placeholder, never the raw absolute path (#1161
    // warning round 1).
    let base = std::env::temp_dir().join(format!(
        "caduceus-band-rescore-dotdot-{}",
        std::process::id()
    ));
    let operator_local = base.join("operator-local");
    let captures = operator_local.join("captures");
    std::fs::create_dir_all(&captures).expect("mkdir");
    let record = capture_with(json!({
        "clusters": [cluster_row("a", "warning", 85, "confirmed", 90, 85)],
    }));
    std::fs::write(
        operator_local.join("run-01TESTRUN00000000000000000.json"),
        serde_json::to_string(&record).expect("serialize"),
    )
    .expect("write");
    // `captures/..` resolves to `operator_local` for read_dir but
    // file_name() returns None for the trailing `..`.
    let dotdot = captures.join("..");
    assert!(
        dotdot.file_name().is_none(),
        "path ending in .. has no file_name"
    );
    let report = build_report(std::slice::from_ref(&dotdot)).expect("report");
    assert_eq!(report.inputs.dirs, vec!["unnamed-capture-dir".to_string()]);
    let text = render_report(&report).expect("render");
    assert!(!text.contains("operator-local"));
    assert!(!text.contains(&base.display().to_string()));
    assert!(!text.contains(&dotdot.display().to_string()));
    std::fs::remove_dir_all(&base).expect("cleanup");
}

/// Operator entrance: set `CADUCEUS_BAND_RESCORE_CAPTURE_DIRS`
/// (`:`-separated capture dirs) and run `cargo nextest run
/// --test band_rescore_test band_rescore_tool_run --ignored`.
/// Prints the report JSON on stdout; writes nothing.
#[test]
#[ignore = "operator tool entrance: set CADUCEUS_BAND_RESCORE_CAPTURE_DIRS and run with --ignored"]
fn band_rescore_tool_run() {
    let dirs = parse_dir_list(
        &std::env::var("CADUCEUS_BAND_RESCORE_CAPTURE_DIRS")
            .expect("CADUCEUS_BAND_RESCORE_CAPTURE_DIRS must be set"),
    );
    let report = build_report(&dirs).expect("build report");
    println!("{}", render_report(&report).expect("render"));
    eprint!("{}", summary_line(&report));
}
