//! Phase 2 schema v3 pins (T1–T24 matrix, W3 design): one
//! bump-or-additive step — distinct v3 types, `migrate_v2_to_v3`
//! in `parse_review_result_any`, frozen v1/v2 contracts, blob
//! text immutability, history validation branch, gate coherence,
//! usage denominators, rubric strata. Renderer-side pins
//! (T14/T15/T22) live in `sticky_table_v2_test.rs`; finalizer
//! routing (T12) in `finalizer_test.rs`; CLI display (T13) in
//! `tests/cli/review_cli_test.rs`.

use caduceus::infra::error::CaduceusError;
use caduceus::review::engine::prep::prior_findings_from;
use caduceus::review::engine::synth::{aggregate_usage_and_counts, scrub_blob_field};
use caduceus::review::{
    derive_verdict_v3, finding_fingerprint, migrate_v2_to_v3, parse_review_result,
    parse_review_result_any, rubric_stratum, validate_review_result_v2, validate_review_result_v3,
    Category, Evidence, ExecutionStatus, Finding, FindingV2, FindingV3, GateStratum,
    LaneFailureRecord, Repro, ReproKind, Review, ReviewResult, ReviewResultV2, ReviewResultV3,
    ReviewV2, ReviewV3, RubricStratum, RunMeta, RunMetaV3, Severity, TokenUsage, Verdict,
    Verification, VerifierOutcome, VerifierOutcomeV3, REVIEW_SCHEMA_VERSION,
    REVIEW_SCHEMA_VERSION_V2, REVIEW_SCHEMA_VERSION_V3,
};
use caduceus::state::review::{
    parse_review_history, serialize_review_history, ReviewHistoryFile, ReviewHistoryRow,
    REVIEW_HISTORY_FILE_VERSION,
};

fn expect_config_contains(err: &CaduceusError, needle: &str) {
    match err {
        CaduceusError::Config(msg) => {
            assert!(msg.contains(needle), "expected {needle:?} in {msg:?}")
        }
        other => panic!("expected Config error, got {other:?}"),
    }
}

fn v1_finding(severity: Severity, title: &str) -> Finding {
    Finding {
        severity,
        title: title.to_string(),
        body: "body".to_string(),
        path: Some("src/main.rs".to_string()),
        line: Some(12),
        remediation: Some("fix it".to_string()),
    }
}

fn v1_doc(verdict: Verdict, findings: Vec<Finding>) -> String {
    serde_json::to_string(&ReviewResult {
        schema_version: REVIEW_SCHEMA_VERSION,
        status: ExecutionStatus::Success,
        review: Some(Review {
            verdict,
            summary: "s".to_string(),
            findings,
        }),
    })
    .expect("v1 serializes")
}

fn migrated_id(title: &str) -> String {
    finding_fingerprint(Category::Other, Some("src/main.rs"), Some(12), None, title)
}

fn native_v2(verifier: Option<VerifierOutcome>) -> ReviewResultV2 {
    ReviewResultV2 {
        schema_version: REVIEW_SCHEMA_VERSION_V2,
        status: ExecutionStatus::Success,
        review: Some(ReviewV2 {
            verdict: Verdict::Pass,
            summary: "looks fine".to_string(),
            findings: vec![FindingV2 {
                id: migrated_id("off-by-one"),
                severity: Severity::Warning,
                category: Category::Other,
                confidence: 85,
                title: "off-by-one".to_string(),
                body: "loop bound".to_string(),
                path: Some("src/main.rs".to_string()),
                line: Some(10),
                line_end: Some(12),
                symbol: Some("run".to_string()),
                evidence: vec![Evidence {
                    path: "src/main.rs".to_string(),
                    line_start: 10,
                    line_end: 12,
                    snippet: "for i in 0..=n".to_string(),
                }],
                repro: Some(Repro {
                    kind: ReproKind::Test,
                    detail: "cargo test loop_bound".to_string(),
                }),
                remediation: Some("use 0..n".to_string()),
                source_finder: "core".to_string(),
                verifier,
                legacy: false,
            }],
        }),
        meta: RunMeta {
            engine_version: "test-engine-1".to_string(),
            finder_model: Some("finder-x".to_string()),
            verifier_model: None,
            synth_model: None,
            usage: Some(TokenUsage {
                prompt_tokens: Some(10),
                completion_tokens: Some(5),
                total_tokens: Some(15),
                input_uncached: None,
                cache_read: None,
                cache_write: None,
                output_visible: None,
                reasoning: None,
                reported_charged_micro_usd: None,
                upstream_micro_usd: None,
                is_byok: None,
                legs_complete: false,
                ..Default::default()
            }),
            tool_calls: 3,
            started_at: Some("2026-12-15T10:00:00Z".parse().expect("ts")),
            finished_at: Some("2026-12-15T10:00:05Z".parse().expect("ts")),
            migrated_from_schema_version: None,
        },
    }
}

fn native_v3() -> ReviewResultV3 {
    ReviewResultV3 {
        schema_version: REVIEW_SCHEMA_VERSION_V3,
        status: ExecutionStatus::Success,
        review: Some(ReviewV3 {
            verdict: Verdict::Pass,
            summary: "looks fine".to_string(),
            findings: vec![FindingV3 {
                id: migrated_id("off-by-one"),
                severity: Severity::Warning,
                category: Category::Other,
                confidence: 85,
                title: "off-by-one".to_string(),
                body: "loop bound".to_string(),
                path: Some("src/main.rs".to_string()),
                line: Some(10),
                line_end: Some(12),
                symbol: Some("run".to_string()),
                evidence: vec![Evidence {
                    path: "src/main.rs".to_string(),
                    line_start: 10,
                    line_end: 12,
                    snippet: "for i in 0..=n".to_string(),
                }],
                repro: Some(Repro {
                    kind: ReproKind::Test,
                    detail: "cargo test loop_bound".to_string(),
                }),
                remediation: Some("use 0..n".to_string()),
                source_finder: "core".to_string(),
                verifier: Some(VerifierOutcomeV3 {
                    verdict: Verification::Confirmed,
                    confidence: 90,
                    rationale: "re-read the loop".to_string(),
                    category_agrees: true,
                }),
                legacy: false,
                finder_confidence: Some(85),
                proposed_severity: None,
                gate: Some(GateStratum::Gated),
            }],
        }),
        meta: RunMetaV3 {
            engine_version: "caduceus-engine-3".to_string(),
            finder_model: Some("finder-x".to_string()),
            verifier_model: Some("verifier-x".to_string()),
            synth_model: None,
            usage: Some(TokenUsage {
                prompt_tokens: Some(10),
                completion_tokens: Some(5),
                total_tokens: Some(15),
                input_uncached: None,
                cache_read: None,
                cache_write: None,
                output_visible: None,
                reasoning: None,
                reported_charged_micro_usd: None,
                upstream_micro_usd: None,
                is_byok: None,
                legs_complete: false,
                ..Default::default()
            }),
            tool_calls: 3,
            started_at: Some("2026-12-15T10:00:00Z".parse().expect("ts")),
            finished_at: Some("2026-12-15T10:00:05Z".parse().expect("ts")),
            migrated_from_schema_version: None,
            rubric_version: Some(1),
            gate_ran: true,
            lane_failures: Vec::new(),
            degraded_reason: None,
            usage_calls_total: 2,
            usage_prompt_n: 2,
            usage_completion_n: 2,
            usage_total_n: 2,
            usd_ceiling_micro: 0,
            usd_pooled_micro: 0,
            usd_upstream_micro: 0,
            usd_computed_micro: 0,
            usd_estimated_micro: 0,
            usd_unavailable_n: 0,
            billed_equiv_tokens: None,
            billed_equiv_incomplete_n: 0,
            counted_face_tokens: None,
            weighted_charged_tokens: None,
            cached_read_tokens: 0,
            cached_read_incomplete_n: 0,
            leg_weight_stage: String::new(),
            finder_usage: None,
            verifier_usage: None,
            synth_usage: None,
            finder_usd_micro: None,
            verifier_usd_micro: None,
            synth_usd_micro: None,
            finder_tool_calls: None,
            verifier_tool_calls: None,
            synth_tool_calls: None,
        },
    }
}

// ---------------------------------------------------------------------------
// T1: v1 blob → canonical V3
// ---------------------------------------------------------------------------

#[test]
fn t1_v1_blob_canonicalises_to_v3() {
    let doc = v1_doc(
        Verdict::Pass,
        vec![v1_finding(Severity::Warning, "heads up")],
    );
    let canon = parse_review_result_any(&doc).expect("v1 migrates");
    assert_eq!(canon.schema_version, REVIEW_SCHEMA_VERSION_V3);
    let review = canon.review.as_ref().expect("review present");
    assert_eq!(review.verdict, Verdict::Pass);
    let f = &review.findings[0];
    assert_eq!(f.category, Category::Other);
    assert_eq!(f.confidence, 70);
    assert!(f.legacy);
    assert_eq!(f.source_finder, "legacy-v1");
    assert_eq!(f.id, migrated_id("heads up"));
    // New wire fields default — never guessed post-hoc.
    assert_eq!(
        f.finder_confidence, None,
        "not backfilled from synthetic 70"
    );
    assert_eq!(f.proposed_severity, None);
    assert_eq!(f.gate, None);
    assert_eq!(f.verifier, None);
    assert_eq!(canon.meta.migrated_from_schema_version, Some(1));
    assert_eq!(canon.meta.engine_version, "legacy-v1-migration");
    assert_eq!(canon.meta.rubric_version, None);
    assert!(!canon.meta.gate_ran);
    assert!(canon.meta.lane_failures.is_empty());
    assert_eq!(canon.meta.degraded_reason, None);
    assert_eq!(canon.meta.usage_calls_total, 0);
    assert_eq!(canon.meta.usage_prompt_n, 0);
    assert_eq!(canon.meta.usage_completion_n, 0);
    assert_eq!(canon.meta.usage_total_n, 0);
    validate_review_result_v3(&canon).expect("canonical v3 validates");

    // Blocking v1 finding derives Fail through the v3 rule.
    let doc = v1_doc(Verdict::Fail, vec![v1_finding(Severity::Blocking, "boom")]);
    let canon = parse_review_result_any(&doc).expect("v1 migrates");
    assert_eq!(canon.review.expect("review").verdict, Verdict::Fail);
}

#[test]
fn t1_v1_failure_blob_keeps_meta_without_review() {
    let v1 = ReviewResult {
        schema_version: REVIEW_SCHEMA_VERSION,
        status: ExecutionStatus::Failure,
        review: None,
    };
    let canon =
        parse_review_result_any(&serde_json::to_string(&v1).unwrap()).expect("failure migrates");
    assert_eq!(canon.status, ExecutionStatus::Failure);
    assert_eq!(canon.review, None);
    assert_eq!(canon.meta.migrated_from_schema_version, Some(1));
    validate_review_result_v3(&canon).expect("validates");
}

// ---------------------------------------------------------------------------
// T2/T3: v2 → V3 migration fidelity
// ---------------------------------------------------------------------------

#[test]
fn t2_v2_blob_migrates_preserving_every_field() {
    for verifier in [
        None,
        Some(VerifierOutcome {
            verdict: Verification::Confirmed,
            confidence: 90,
            rationale: "re-read the loop".to_string(),
        }),
    ] {
        let doc = native_v2(verifier);
        let json = serde_json::to_string(&doc).expect("serializes");
        let canon = parse_review_result_any(&json).expect("v2 migrates");
        let f = &canon.review.as_ref().expect("review").findings[0];
        let orig = &doc.review.as_ref().expect("review").findings[0];
        assert_eq!(canon.schema_version, 3);
        assert_eq!(f.id, orig.id);
        assert_eq!(f.severity, orig.severity);
        assert_eq!(f.category, orig.category);
        assert_eq!(f.confidence, orig.confidence);
        assert_eq!(f.title, orig.title);
        assert_eq!(f.body, orig.body);
        assert_eq!(f.path, orig.path);
        assert_eq!(f.line, orig.line);
        assert_eq!(f.line_end, orig.line_end);
        assert_eq!(f.symbol, orig.symbol);
        assert_eq!(f.evidence, orig.evidence);
        assert_eq!(f.repro, orig.repro);
        assert_eq!(f.remediation, orig.remediation);
        assert_eq!(f.source_finder, orig.source_finder);
        assert_eq!(f.legacy, orig.legacy);
        // New fields: finder_confidence stays None even though
        // post-gate confidence is 85 — never backfilled.
        assert_eq!(f.finder_confidence, None);
        assert_eq!(f.proposed_severity, None);
        assert_eq!(f.gate, None);
        match (&f.verifier, &orig.verifier) {
            (None, None) => {}
            (Some(migrated), Some(orig)) => {
                assert_eq!(migrated.verdict, orig.verdict);
                assert_eq!(migrated.confidence, orig.confidence);
                assert_eq!(migrated.rationale, orig.rationale);
                assert!(migrated.category_agrees, "T20: migration sets true");
            }
            other => panic!("verifier mismatch: {other:?}"),
        }
        assert_eq!(canon.meta.migrated_from_schema_version, None);
        assert_eq!(canon.meta.usage, doc.meta.usage);
        assert_eq!(canon.meta.tool_calls, doc.meta.tool_calls);
        assert_eq!(canon.meta.engine_version, doc.meta.engine_version);
        assert_eq!(canon.meta.rubric_version, None);
        assert_eq!(canon.meta.usage_calls_total, 0);
        validate_review_result_v3(&canon).expect("migrated validates");
    }
    // Direct migration fn agrees with the parse path.
    let doc = native_v2(None);
    let json = serde_json::to_string(&doc).unwrap();
    assert_eq!(
        migrate_v2_to_v3(doc),
        parse_review_result_any(&json).unwrap()
    );
}

#[test]
fn t3_missing_legacy_key_still_parses_through_migration() {
    let doc = native_v2(None);
    let mut value: serde_json::Value =
        serde_json::from_str(&serde_json::to_string(&doc).unwrap()).unwrap();
    value["review"]["findings"][0]
        .as_object_mut()
        .unwrap()
        .remove("legacy");
    let canon = parse_review_result_any(&value.to_string()).expect("parses without legacy");
    assert!(!canon.review.unwrap().findings[0].legacy);
}

// ---------------------------------------------------------------------------
// T4: native v3 round-trip
// ---------------------------------------------------------------------------

#[test]
fn t4_native_v3_round_trips_and_carries_wire_fields() {
    let doc = native_v3();
    validate_review_result_v3(&doc).expect("fixture valid");
    let json = serde_json::to_string(&doc).expect("serializes");
    for needle in [
        "\"schema_version\":3",
        "\"category_agrees\":true",
        "\"finder_confidence\":85",
        "\"gate\":\"gated\"",
        "\"rubric_version\":1",
        "\"gate_ran\":true",
        "\"usage_calls_total\":2",
        "\"usage_prompt_n\":2",
        "\"usage_completion_n\":2",
        "\"usage_total_n\":2",
        "\"usd_ceiling_micro\":0",
        "\"usd_pooled_micro\":0",
        "\"usd_upstream_micro\":0",
        "\"usd_computed_micro\":0",
        "\"usd_estimated_micro\":0",
    ] {
        assert!(json.contains(needle), "missing {needle} in {json}");
    }
    let back = parse_review_result_any(&json).expect("parses");
    assert_eq!(back, doc);
    // V3 blob with the defaulted fields deleted still parses
    // (forward tolerance within v3).
    let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
    let finding = value["review"]["findings"][0].as_object_mut().unwrap();
    finding.remove("finder_confidence");
    finding.remove("proposed_severity");
    finding.remove("gate");
    finding.remove("legacy");
    // gate_ran defaults to false on deletion (S2 cross-check):
    // the finding goes pre-gate so the row stays coherent.
    value["review"]["findings"][0]["gate"] = serde_json::Value::Null;
    let meta = value["meta"].as_object_mut().unwrap();
    meta.remove("gate_ran");
    meta.remove("rubric_version");
    meta.remove("lane_failures");
    meta.remove("degraded_reason");
    meta.remove("usage_calls_total");
    meta.remove("usage_prompt_n");
    meta.remove("usage_completion_n");
    meta.remove("usage_total_n");
    let back = parse_review_result_any(&value.to_string()).expect("defaults fill");
    let f = &back.review.unwrap().findings[0];
    assert_eq!(f.finder_confidence, None);
    assert!(!f.legacy);
}

// ---------------------------------------------------------------------------
// T5/T18: legacy readers reject v3 (rollback posture, pinned)
// ---------------------------------------------------------------------------

#[test]
fn t5_t18_legacy_readers_reject_v3_blobs() {
    let json = serde_json::to_string(&native_v3()).unwrap();
    // v1 parser rejects: the full v3 document never deserializes
    // as v1 (deny_unknown_fields on `meta`), and a v1-shaped
    // document tagged 3 hits the typed version rejection.
    assert!(parse_review_result(&json).is_err());
    let err = parse_review_result(r#"{"schema_version":3,"status":"success","review":null}"#)
        .expect_err("v1 parser rejects version 3");
    assert!(matches!(
        err,
        CaduceusError::ReviewSchemaVersion {
            found: 3,
            supported: 1
        }
    ));
    // v2 typed read: deny_unknown_fields rejects the v3 wire set.
    assert!(serde_json::from_str::<ReviewResultV2>(&json).is_err());
}

// ---------------------------------------------------------------------------
// T6: blob text immutability
// ---------------------------------------------------------------------------

#[test]
fn t6_parse_any_never_rewrites_source_blobs() {
    let v1_json = v1_doc(Verdict::Fail, vec![v1_finding(Severity::Blocking, "boom")]);
    let before = v1_json.clone();
    parse_review_result_any(&v1_json).expect("v1 migrates");
    assert_eq!(v1_json, before, "v1 text untouched");
    parse_review_result(&v1_json).expect("still parses as v1");

    let v2 = native_v2(None);
    let v2_json = serde_json::to_string(&v2).unwrap();
    let before = v2_json.clone();
    parse_review_result_any(&v2_json).expect("v2 migrates");
    assert_eq!(v2_json, before, "v2 text untouched");
    let reparsed: ReviewResultV2 = serde_json::from_str(&v2_json).unwrap();
    validate_review_result_v2(&reparsed).expect("still validates as v2");
}

// ---------------------------------------------------------------------------
// T7: history loader mixed rows
// ---------------------------------------------------------------------------

fn history_text(rows: Vec<(String, String)>) -> String {
    let file = ReviewHistoryFile {
        version: REVIEW_HISTORY_FILE_VERSION,
        rows: rows
            .into_iter()
            .enumerate()
            .map(|(i, (run_id, result_json))| ReviewHistoryRow {
                review_run_id: run_id,
                repository: caduceus::review::RepositoryId {
                    owner: "octocat".to_string(),
                    repo: "hello-world".to_string(),
                },
                pull_request: 42,
                head_sha: format!("{}{}", i, "a".repeat(39)),
                review_generation: 1,
                completed_at: "2026-12-15T10:00:00Z".parse().expect("ts"),
                result_json,
            })
            .collect(),
    };
    serialize_review_history(&file).expect("history serializes")
}

#[test]
fn t7_history_loads_mixed_versions_and_rejects_invalid_v3() {
    let v1 = v1_doc(Verdict::Pass, vec![]);
    let v2 = serde_json::to_string(&native_v2(None)).unwrap();
    let v3 = serde_json::to_string(&native_v3()).unwrap();
    parse_review_history(&history_text(vec![
        ("run-v1".into(), v1),
        ("run-v2".into(), v2),
        ("run-v3".into(), v3),
        (
            "run-99".into(),
            r#"{"schema_version":99,"status":"success","review":null}"#.to_string(),
        ),
    ]))
    .expect("mixed valid history loads; 99 stays opaque");

    // Invalid v3 (wire-verdict mismatch) is StateCorrupt at load.
    let mut bad = native_v3();
    bad.review.as_mut().unwrap().verdict = Verdict::Fail;
    let bad_json = serde_json::to_string(&bad).unwrap();
    let err = parse_review_history(&history_text(vec![("run-bad".into(), bad_json)]))
        .expect_err("invalid v3 rejected");
    assert!(
        matches!(err, CaduceusError::StateCorrupt { .. }),
        "got: {err:?}"
    );
    assert!(
        format!("{err:?}").contains("ReviewResultV2/V3"),
        "got: {err:?}"
    );

    // Cap violation in history (A3 m4): finder_confidence 101
    // rejects through the same branch end-to-end.
    let mut bad = native_v3();
    bad.review.as_mut().unwrap().findings[0].finder_confidence = Some(101);
    let bad_json = serde_json::to_string(&bad).unwrap();
    let err = parse_review_history(&history_text(vec![("run-cap".into(), bad_json)]))
        .expect_err("cap-violating v3 rejected");
    assert!(
        matches!(err, CaduceusError::StateCorrupt { .. }),
        "got: {err:?}"
    );
    assert!(
        format!("{err:?}").contains("finder_confidence"),
        "got: {err:?}"
    );
}

// ---------------------------------------------------------------------------
// T8: dispatch rejections
// ---------------------------------------------------------------------------

#[test]
fn t8_dispatch_rejections() {
    let err = parse_review_result_any(r#"{"schema_version":99,"status":"success"}"#)
        .expect_err("unknown version");
    assert!(matches!(
        err,
        CaduceusError::ReviewSchemaVersion {
            found: 99,
            supported: 3
        }
    ));
    let err = parse_review_result_any(r#"{"status":"success"}"#).expect_err("missing version");
    expect_config_contains(&err, "missing integer schema_version");
    let err = parse_review_result_any(r#"{"schema_version":"3"}"#).expect_err("string version");
    expect_config_contains(&err, "missing integer schema_version");
}

// ---------------------------------------------------------------------------
// T9/T10: v3 validator + verdict keep-check
// ---------------------------------------------------------------------------

#[test]
fn t9_v3_validator_rejections() {
    validate_review_result_v3(&native_v3()).expect("base valid");

    let mut doc = native_v3();
    doc.review.as_mut().unwrap().findings[0].finder_confidence = Some(101);
    expect_config_contains(
        &validate_review_result_v3(&doc).expect_err("finder_confidence 101"),
        "finder_confidence must be <= 100",
    );

    let mut doc = native_v3();
    doc.meta.usage_prompt_n = 3; // total is 2
    expect_config_contains(
        &validate_review_result_v3(&doc).expect_err("n > total"),
        "must not exceed usage_calls_total",
    );

    let mut doc = native_v3();
    doc.meta.rubric_version = Some(0);
    expect_config_contains(
        &validate_review_result_v3(&doc).expect_err("rubric 0"),
        "rubric_version must be >= 1",
    );

    let mut doc = native_v3();
    doc.review.as_mut().unwrap().findings[0]
        .verifier
        .as_mut()
        .unwrap()
        .confidence = 101;
    expect_config_contains(
        &validate_review_result_v3(&doc).expect_err("verifier conf 101"),
        "verifier confidence must be <= 100",
    );

    // JSON-level: unknown fields at every layer, unknown gate variant.
    let json = serde_json::to_string(&native_v3()).unwrap();
    let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
    value
        .as_object_mut()
        .unwrap()
        .insert("surprise".to_string(), serde_json::json!(true));
    let err = parse_review_result_any(&value.to_string()).expect_err("unknown top field");
    assert!(format!("{err:?}").contains("unknown field"), "got: {err:?}");

    let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
    value["review"]["findings"][0]["surprise"] = serde_json::json!(true);
    let err = parse_review_result_any(&value.to_string()).expect_err("unknown finding field");
    assert!(format!("{err:?}").contains("unknown field"), "got: {err:?}");

    let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
    value["review"]["findings"][0]["gate"] = serde_json::json!("banana");
    assert!(parse_review_result_any(&value.to_string()).is_err());
}

#[test]
fn t10_wire_verdict_is_checked_against_derivation() {
    let mut doc = native_v3();
    doc.review.as_mut().unwrap().verdict = Verdict::Fail;
    expect_config_contains(
        &validate_review_result_v3(&doc).expect_err("fail without blocking"),
        "requires at least one blocking",
    );
    let mut doc = native_v3();
    doc.review.as_mut().unwrap().findings[0].severity = Severity::Blocking;
    expect_config_contains(
        &validate_review_result_v3(&doc).expect_err("pass with blocking"),
        "must not carry blocking",
    );
    // Pure-severity derivation pin (v3 twin of the v2 pin).
    assert_eq!(derive_verdict_v3(&[]), Verdict::Pass);
    let mut findings = native_v3().review.unwrap().findings;
    findings[0].severity = Severity::Blocking;
    findings[0].confidence = 0;
    assert_eq!(derive_verdict_v3(&findings), Verdict::Fail);
}

// ---------------------------------------------------------------------------
// T11: prior-findings projection identical across versions
// ---------------------------------------------------------------------------

#[test]
fn t11_prior_findings_identical_across_versions() {
    // Same finding in all three shapes: line 10 to match the
    // native fixtures (the fingerprint buckets by decade, so
    // the id is identical either way).
    let mut finding = v1_finding(Severity::Warning, "off-by-one");
    finding.line = Some(10);
    let v1 = parse_review_result_any(&v1_doc(Verdict::Pass, vec![finding])).expect("v1 canonical");
    let v2 = parse_review_result_any(&serde_json::to_string(&native_v2(None)).unwrap())
        .expect("v2 canonical");
    let v3 = parse_review_result_any(&serde_json::to_string(&native_v3()).unwrap())
        .expect("v3 canonical");
    let from_v1 = prior_findings_from(&v1);
    assert_eq!(from_v1.len(), 1);
    assert_eq!(from_v1, prior_findings_from(&v2));
    assert_eq!(from_v1, prior_findings_from(&v3));
}

// ---------------------------------------------------------------------------
// T19 (WA-6): gate coherence matrix
// ---------------------------------------------------------------------------

fn finding_mut(doc: &mut ReviewResultV3) -> &mut FindingV3 {
    &mut doc.review.as_mut().unwrap().findings[0]
}

#[test]
fn t19_gate_coherence_rules() {
    // Base gated fixture is valid (native_v3: Gated + Confirmed
    // agrees + conf 85).
    validate_review_result_v3(&native_v3()).expect("gated base valid");

    let mut doc = native_v3();
    finding_mut(&mut doc).verifier = None;
    expect_config_contains(
        &validate_review_result_v3(&doc).expect_err("gated without verifier"),
        "gated requires a verifier outcome",
    );

    let mut doc = native_v3();
    finding_mut(&mut doc).verifier.as_mut().unwrap().verdict = Verification::Refuted;
    expect_config_contains(
        &validate_review_result_v3(&doc).expect_err("gated refuted"),
        "must not persist a refuted",
    );

    let mut doc = native_v3();
    finding_mut(&mut doc).confidence = 39;
    expect_config_contains(
        &validate_review_result_v3(&doc).expect_err("gated below drop band"),
        "confidence >= 40",
    );

    let mut doc = native_v3();
    finding_mut(&mut doc).gate = Some(GateStratum::GateOff);
    expect_config_contains(
        &validate_review_result_v3(&doc).expect_err("gate_off with verifier"),
        "gate_off must not carry",
    );

    let mut doc = native_v3();
    {
        let f = finding_mut(&mut doc);
        f.gate = Some(GateStratum::StaticExempt);
        f.verifier = None;
        // source_finder is "core" — not static:.
    }
    expect_config_contains(
        &validate_review_result_v3(&doc).expect_err("static_exempt non-static"),
        "requires a static: source_finder",
    );

    // StaticExempt with a verifier outcome rejects even on a
    // static: source (A3 M1 — the last unpinned WA-6 cell).
    let mut doc = native_v3();
    {
        let f = finding_mut(&mut doc);
        f.gate = Some(GateStratum::StaticExempt);
        f.source_finder = "static:core/merge-conflict-marker".to_string();
        // verifier stays Some from the fixture.
    }
    expect_config_contains(
        &validate_review_result_v3(&doc).expect_err("static_exempt with verifier"),
        "static_exempt must not carry a verifier outcome",
    );

    let mut doc = native_v3();
    finding_mut(&mut doc).gate = Some(GateStratum::VerifierError);
    expect_config_contains(
        &validate_review_result_v3(&doc).expect_err("verifier_error with verifier"),
        "verifier_error must not carry",
    );

    let mut doc = native_v3();
    {
        let f = finding_mut(&mut doc);
        f.gate = Some(GateStratum::VerifierError);
        f.verifier = None;
        f.severity = Severity::Blocking;
    }
    doc.review.as_mut().unwrap().verdict = Verdict::Fail;
    expect_config_contains(
        &validate_review_result_v3(&doc).expect_err("verifier_error blocking"),
        "requires severity below blocking",
    );

    // Accepted strata.
    let mut doc = native_v3();
    {
        let f = finding_mut(&mut doc);
        f.gate = Some(GateStratum::GateOff);
        f.verifier = None;
    }
    validate_review_result_v3(&doc).expect("gate_off clean validates");

    let mut doc = native_v3();
    {
        let f = finding_mut(&mut doc);
        f.gate = Some(GateStratum::StaticExempt);
        f.verifier = None;
        f.source_finder = "static:core/merge-conflict-marker".to_string();
    }
    validate_review_result_v3(&doc).expect("static_exempt clean validates");

    let mut doc = native_v3();
    {
        let f = finding_mut(&mut doc);
        f.gate = Some(GateStratum::VerifierError);
        f.verifier = None;
        f.severity = Severity::Warning;
    }
    validate_review_result_v3(&doc).expect("verifier_error clean validates");

    // gate=None tolerance: legacy-shaped rows keep validating
    // even with a verifier present at any confidence.
    let mut doc = native_v3();
    {
        let f = finding_mut(&mut doc);
        f.gate = None;
        f.confidence = 30;
    }
    validate_review_result_v3(&doc).expect("gate None is unconstrained");

    // Acceptance-side cells (A3 m5): Gated+Uncertain at/above the
    // drop band validates; GateOff may carry Blocking; a
    // VerifierError Suggestion validates (cap never promotes).
    let mut doc = native_v3();
    finding_mut(&mut doc).verifier.as_mut().unwrap().verdict = Verification::Uncertain;
    validate_review_result_v3(&doc).expect("gated uncertain >= 40 validates");

    let mut doc = native_v3();
    {
        let f = finding_mut(&mut doc);
        f.gate = Some(GateStratum::GateOff);
        f.verifier = None;
        f.severity = Severity::Blocking;
    }
    doc.review.as_mut().unwrap().verdict = Verdict::Fail;
    validate_review_result_v3(&doc).expect("gate_off blocking validates");

    let mut doc = native_v3();
    {
        let f = finding_mut(&mut doc);
        f.gate = Some(GateStratum::VerifierError);
        f.verifier = None;
        f.severity = Severity::Suggestion;
    }
    validate_review_result_v3(&doc).expect("verifier_error suggestion validates");
}

// ---------------------------------------------------------------------------
// T20: category_agrees
// ---------------------------------------------------------------------------

#[test]
fn t20_category_agrees_required_and_caps_blocking() {
    // Missing in v3 JSON rejects (no serde default).
    let json = serde_json::to_string(&native_v3()).unwrap();
    let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
    value["review"]["findings"][0]["verifier"]
        .as_object_mut()
        .unwrap()
        .remove("category_agrees");
    let err = parse_review_result_any(&value.to_string()).expect_err("missing category_agrees");
    assert!(
        format!("{err:?}").contains("category_agrees"),
        "got: {err:?}"
    );

    // false + Blocking rejects at validation (any gate stratum).
    let mut doc = native_v3();
    {
        let f = finding_mut(&mut doc);
        f.severity = Severity::Blocking;
        f.verifier.as_mut().unwrap().category_agrees = false;
    }
    doc.review.as_mut().unwrap().verdict = Verdict::Fail;
    expect_config_contains(
        &validate_review_result_v3(&doc).expect_err("mismatch blocking"),
        "category_agrees false caps severity below blocking",
    );

    // false + Warning is fine (cap is an upper bound, no promotion).
    let mut doc = native_v3();
    finding_mut(&mut doc)
        .verifier
        .as_mut()
        .unwrap()
        .category_agrees = false;
    validate_review_result_v3(&doc).expect("mismatch warning validates");
}

// ---------------------------------------------------------------------------
// T21: usage aggregation fixture (WA-1)
// ---------------------------------------------------------------------------

#[test]
fn t21_usage_aggregation_counts_per_field_responses() {
    let usage = |p: Option<u64>, c: Option<u64>, t: Option<u64>| {
        Some(TokenUsage {
            prompt_tokens: p,
            completion_tokens: c,
            total_tokens: t,
            input_uncached: None,
            cache_read: None,
            cache_write: None,
            output_visible: None,
            reasoning: None,
            reported_charged_micro_usd: None,
            upstream_micro_usd: None,
            is_byok: None,
            legs_complete: false,
            ..Default::default()
        })
    };
    // 10 responses: prompt on all 10, completion on 3, total on 5.
    let mut responses: Vec<Option<TokenUsage>> = Vec::new();
    for i in 0..10 {
        responses.push(usage(
            Some(100),
            if i < 3 { Some(10) } else { None },
            if i < 5 { Some(110) } else { None },
        ));
    }
    let (agg, counts) = aggregate_usage_and_counts(&responses);
    assert_eq!(counts.calls_total, 10);
    assert_eq!(counts.prompt_n, 10);
    assert_eq!(counts.completion_n, 3);
    assert_eq!(counts.total_n, 5);
    let agg = agg.expect("some fields reported");
    assert_eq!(agg.prompt_tokens, Some(1000));
    assert_eq!(agg.completion_tokens, Some(30));
    assert_eq!(agg.total_tokens, Some(550));

    // Blind gateway: responses exist, none carry usage.
    let blind = vec![None, None, None, None];
    let (agg, counts) = aggregate_usage_and_counts(&blind);
    assert_eq!(agg, None);
    assert_eq!(counts.calls_total, 4, "total counts blind responses");
    assert_eq!(counts.prompt_n, 0);
    assert_eq!(counts.completion_n, 0);
    assert_eq!(counts.total_n, 0);

    // A `None` element mixed in counts toward total only.
    let mixed = vec![usage(Some(7), None, None), None];
    let (agg, counts) = aggregate_usage_and_counts(&mixed);
    assert_eq!(counts.calls_total, 2);
    assert_eq!(counts.prompt_n, 1);
    assert_eq!(agg.expect("agg").prompt_tokens, Some(7));
}

// ---------------------------------------------------------------------------
// T23: lane-failure caps + scrub composition
// ---------------------------------------------------------------------------

#[test]
fn t23_lane_failure_caps_and_blob_scrub() {
    let failure = |lane: &str, class: &str, message: &str| LaneFailureRecord {
        lane: lane.to_string(),
        class: class.to_string(),
        message: message.to_string(),
    };
    let mut doc = native_v3();
    doc.meta.lane_failures = vec![failure("core/security", "infrastructure", "boom")];
    validate_review_result_v3(&doc).expect("one clean failure validates");

    let mut doc = native_v3();
    doc.meta.lane_failures = (0..9).map(|_| failure("core", "worker", "boom")).collect();
    expect_config_contains(
        &validate_review_result_v3(&doc).expect_err("9 entries"),
        "lane_failures exceeds limit",
    );

    for (bad, needle) in [
        (failure("", "worker", "boom"), "lane"),
        (failure("core", "", "boom"), "class"),
        (failure("core", "worker", ""), "message"),
    ] {
        let mut doc = native_v3();
        doc.meta.lane_failures = vec![bad];
        let err = validate_review_result_v3(&doc).expect_err("empty field");
        expect_config_contains(&err, needle);
    }

    let mut doc = native_v3();
    doc.meta.lane_failures = vec![failure("core", "worker", &"x".repeat(513))];
    expect_config_contains(
        &validate_review_result_v3(&doc).expect_err("513B message"),
        "message exceeds limit",
    );

    let mut doc = native_v3();
    doc.meta.lane_failures = vec![failure(&"l".repeat(65), "worker", "boom")];
    expect_config_contains(
        &validate_review_result_v3(&doc).expect_err("65B lane"),
        "lane exceeds limit",
    );

    // Scrub composition at write: PEM body lines and token
    // shapes never survive into a blob field.
    let dirty = "failed on -----BEGIN PRIVATE KEY-----\nABCDEFGHSECRET\n-----END PRIVATE KEY----- with ghp_1234567890abcdef and Bearer abcdefgh12345678";
    let cleaned = scrub_blob_field(dirty, None);
    assert!(
        !cleaned.contains("ABCDEFGHSECRET"),
        "PEM body leaked: {cleaned}"
    );
    assert!(
        !cleaned.contains("ghp_1234567890abcdef"),
        "token leaked: {cleaned}"
    );
    assert!(
        !cleaned.contains("abcdefgh12345678"),
        "bearer leaked: {cleaned}"
    );
    assert!(cleaned.len() <= 512);
}

// ---------------------------------------------------------------------------
// T24: rubric strata inference (R-8a widening)
// ---------------------------------------------------------------------------

#[test]
fn t24_rubric_strata_inferred_never_stored() {
    // Stamped wins.
    let doc = native_v3();
    assert_eq!(
        rubric_stratum(&doc.meta, &doc.review.as_ref().unwrap().findings),
        RubricStratum::Version(1)
    );
    // Unstamped + legacy findings (migrated v1) → Legacy.
    let v1 = parse_review_result_any(&v1_doc(
        Verdict::Pass,
        vec![v1_finding(Severity::Warning, "heads up")],
    ))
    .unwrap();
    assert_eq!(
        rubric_stratum(&v1.meta, &v1.review.as_ref().unwrap().findings),
        RubricStratum::Legacy
    );
    // Unstamped + non-legacy → Unstamped (v0-equivalent), whatever
    // the engine_version string says (R-8a: provenance only).
    let mut doc = native_v3();
    doc.meta.rubric_version = None;
    assert_eq!(
        rubric_stratum(&doc.meta, &doc.review.as_ref().unwrap().findings),
        RubricStratum::Unstamped
    );
    doc.meta.engine_version = "caduceus-engine-3".to_string();
    assert_eq!(
        rubric_stratum(&doc.meta, &doc.review.as_ref().unwrap().findings),
        RubricStratum::Unstamped
    );
    // Migration never backfills a rubric version.
    let migrated =
        parse_review_result_any(&serde_json::to_string(&native_v2(None)).unwrap()).unwrap();
    assert_eq!(migrated.meta.rubric_version, None);
    // Zero-findings migrated v1 → Legacy via the run-level witness.
    let v1_empty = parse_review_result_any(&v1_doc(Verdict::Pass, vec![])).unwrap();
    assert_eq!(
        rubric_stratum(&v1_empty.meta, &v1_empty.review.as_ref().unwrap().findings),
        RubricStratum::Legacy
    );
    // Zero-findings native unstamped → Unstamped (unchanged).
    let mut empty = native_v3();
    empty.meta.rubric_version = None;
    empty.review.as_mut().unwrap().findings.clear();
    assert_eq!(
        rubric_stratum(&empty.meta, &empty.review.as_ref().unwrap().findings),
        RubricStratum::Unstamped
    );
}

// ---------------------------------------------------------------------------
// B1 egress pin: prior-findings projection redacts migrated titles
// ---------------------------------------------------------------------------

#[test]
fn prior_findings_projection_redacts_token_shapes() {
    let mut doc = native_v2(None);
    doc.review.as_mut().unwrap().findings[0].title = "leak ghp_1234567890abcdef here".to_string();
    let canon = migrate_v2_to_v3(doc);
    let projected = prior_findings_from(&canon);
    assert_eq!(projected.len(), 1);
    assert!(
        !projected[0].title.contains("ghp_1234567890abcdef"),
        "token shape egressed via prior findings: {}",
        projected[0].title
    );
    assert!(projected[0].title.contains("«redacted»"));
}

/// #505 residual: the projection caps at MAX_PRIOR_FINDINGS (100),
/// keeping the first 100 findings in review order.
#[test]
fn prior_findings_projection_caps_at_100_in_order() {
    let template = native_v3()
        .review
        .expect("native doc has review")
        .findings
        .into_iter()
        .next()
        .expect("native doc has one finding");
    let make = |count: usize| {
        let mut doc = native_v3();
        doc.review.as_mut().expect("review").findings = (0..count)
            .map(|i| {
                let mut finding = template.clone();
                finding.id = format!("finding-{i}");
                finding.title = format!("title {i}");
                finding.line = Some(i as u32 + 1);
                finding
            })
            .collect();
        doc
    };

    let capped = prior_findings_from(&make(101));
    assert_eq!(capped.len(), 100, "101 findings must cap to 100");
    assert_eq!(capped[0].id, "finding-0");
    assert_eq!(capped[99].id, "finding-99");
    assert!(
        !capped.iter().any(|f| f.id == "finding-100"),
        "the 101st finding must be capped out"
    );

    assert_eq!(
        prior_findings_from(&make(100)).len(),
        100,
        "exactly at the cap, everything survives"
    );

    let mut bare = make(3);
    bare.review = None;
    assert!(
        prior_findings_from(&bare).is_empty(),
        "no review block projects to no prior findings"
    );
}

// ---------------------------------------------------------------------------
// Barkley gen-1 pins: gate_ran cross-check (S2), blind usage counts (S1)
// ---------------------------------------------------------------------------

#[test]
fn barkley_gate_ran_cross_check_and_blind_usage_counts() {
    // S2: a Gated stamp with gate_ran=false rejects.
    let mut doc = native_v3();
    doc.meta.gate_ran = false;
    expect_config_contains(
        &validate_review_result_v3(&doc).expect_err("gated without gate_ran"),
        "gate gated requires meta.gate_ran",
    );

    // S1 first direction: usage absent with nonzero per-field
    // counts rejects; calls_total alone (blind gateway) is fine.
    let mut doc = native_v3();
    doc.meta.usage = None;
    doc.meta.usage_prompt_n = 2;
    expect_config_contains(
        &validate_review_result_v3(&doc).expect_err("blind with counts"),
        "per-field usage counts must be zero when usage is absent",
    );
    let mut doc = native_v3();
    doc.meta.usage = None;
    doc.meta.usage_prompt_n = 0;
    doc.meta.usage_completion_n = 0;
    doc.meta.usage_total_n = 0;
    validate_review_result_v3(&doc).expect("blind gateway shape validates");

    // S1 converse deliberately unenforced: the migrated shape
    // (usage present, all counts zero) validates — it is
    // indistinguishable from forged native, and migrated v2
    // history rows carry exactly this shape.
    let mut doc = native_v3();
    doc.meta.usage_calls_total = 0;
    doc.meta.usage_prompt_n = 0;
    doc.meta.usage_completion_n = 0;
    doc.meta.usage_total_n = 0;
    validate_review_result_v3(&doc).expect("migrated usage shape validates");
}

#[test]
fn stage_tool_calls_serde_defaults_none_and_round_trips() {
    let mut doc = native_v3();
    doc.meta.finder_tool_calls = Some(12);
    doc.meta.verifier_tool_calls = Some(0);
    doc.meta.synth_tool_calls = None;

    let mut value = serde_json::to_value(&doc.meta).expect("meta serialises");
    assert_eq!(value["finder_tool_calls"], serde_json::json!(12));
    assert_eq!(value["verifier_tool_calls"], serde_json::json!(0));
    assert_eq!(value["synth_tool_calls"], serde_json::Value::Null);

    let round_tripped: RunMetaV3 =
        serde_json::from_value(value.clone()).expect("populated meta deserialises");
    assert_eq!(round_tripped.finder_tool_calls, Some(12));
    assert_eq!(round_tripped.verifier_tool_calls, Some(0));
    assert_eq!(round_tripped.synth_tool_calls, None);

    // Legacy v3 blobs lacking all three keys deserialize as None.
    let obj = value.as_object_mut().expect("meta object");
    obj.remove("finder_tool_calls");
    obj.remove("verifier_tool_calls");
    obj.remove("synth_tool_calls");
    let legacy: RunMetaV3 =
        serde_json::from_value(value).expect("legacy v3 meta without stage tool calls parses");
    assert_eq!(legacy.finder_tool_calls, None);
    assert_eq!(legacy.verifier_tool_calls, None);
    assert_eq!(legacy.synth_tool_calls, None);
}
