//! Phase 0.3 schema v2: v1 stays v1, in-memory migration, native
//! v2 round-trip and rejections, and the history-row version
//! branch.

use caduceus::infra::error::CaduceusError;
use caduceus::review::{
    derive_verdict, finding_fingerprint, migrate_v1_to_v2, migrate_v2_to_v3, parse_review_result,
    parse_review_result_any, review_schema_version_supported, validate_review_result_v2, Category,
    Evidence, ExecutionStatus, Finding, FindingV2, RepositoryId, Repro, ReproKind, Review,
    ReviewResult, ReviewResultV2, ReviewV2, RunMeta, Severity, TokenUsage, Verdict, Verification,
    VerifierOutcome, REVIEW_SCHEMA_VERSION, REVIEW_SCHEMA_VERSION_V2,
};
use caduceus::state::review::{
    parse_review_history, serialize_review_history, ReviewHistoryFile, ReviewHistoryRow,
    REVIEW_HISTORY_FILE_VERSION,
};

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

fn native_v2() -> ReviewResultV2 {
    ReviewResultV2 {
        schema_version: REVIEW_SCHEMA_VERSION_V2,
        status: ExecutionStatus::Success,
        review: Some(ReviewV2 {
            verdict: Verdict::Pass,
            summary: "looks fine".to_string(),
            findings: vec![FindingV2 {
                id: "f_0123456789abcdef0123456789abcdef".to_string(),
                severity: Severity::Warning,
                category: Category::Correctness,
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
                verifier: Some(VerifierOutcome {
                    verdict: Verification::Confirmed,
                    confidence: 90,
                    rationale: "re-read the loop".to_string(),
                }),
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

fn expect_config_contains(err: &CaduceusError, needle: &str) {
    match err {
        CaduceusError::Config(msg) => {
            assert!(msg.contains(needle), "expected {needle:?} in {msg:?}")
        }
        other => panic!("expected Config error, got {other:?}"),
    }
}

#[test]
fn v1_stays_v1() {
    assert_eq!(REVIEW_SCHEMA_VERSION, 1);
    assert_eq!(REVIEW_SCHEMA_VERSION_V2, 2);
    assert!(review_schema_version_supported(1));
    assert!(!review_schema_version_supported(2));

    // A v1-shaped document tagged version 2 reaches the v1
    // parser's version check and is rejected with the typed error.
    let tagged_v2 = r#"{"schema_version":2,"status":"success","review":{"verdict":"pass","summary":"s","findings":[]}}"#;
    let err = parse_review_result(tagged_v2).expect_err("v1 parser rejects v2");
    assert!(matches!(
        err,
        CaduceusError::ReviewSchemaVersion {
            found: 2,
            supported: 1
        }
    ));
    // A full native v2 document (carrying `meta`) is likewise
    // rejected by the v1 parser — it never deserializes as v1.
    let v2_json = serde_json::to_string(&native_v2()).expect("v2 serializes");
    assert!(parse_review_result(&v2_json).is_err());
}

#[test]
fn migration_pass_finding_shape() {
    let doc = v1_doc(
        Verdict::Pass,
        vec![v1_finding(Severity::Warning, "heads up")],
    );
    let v1 = parse_review_result(&doc).expect("v1 parses");
    let migrated = migrate_v1_to_v2(v1);
    assert_eq!(migrated.schema_version, 2);
    assert_eq!(migrated.status, ExecutionStatus::Success);

    let review = migrated.review.expect("review present");
    assert_eq!(review.verdict, Verdict::Pass);
    assert_eq!(review.summary, "s");
    assert_eq!(review.findings.len(), 1);
    let f = &review.findings[0];
    assert_eq!(f.category, Category::Other);
    assert_eq!(f.confidence, 70);
    assert!(f.legacy);
    assert_eq!(f.verifier, None);
    assert!(f.evidence.is_empty());
    assert_eq!(f.repro, None);
    assert_eq!(f.line_end, None);
    assert_eq!(f.symbol, None);
    assert_eq!(f.source_finder, "legacy-v1");
    assert_eq!(f.title, "heads up");
    assert_eq!(f.path.as_deref(), Some("src/main.rs"));
    assert_eq!(f.line, Some(12));
    assert_eq!(f.remediation.as_deref(), Some("fix it"));

    assert_eq!(migrated.meta.migrated_from_schema_version, Some(1));
    assert_eq!(migrated.meta.engine_version, "legacy-v1-migration");
    assert_eq!(migrated.meta.usage, None);
    assert_eq!(migrated.meta.finder_model, None);
    assert_eq!(migrated.meta.verifier_model, None);
    assert_eq!(migrated.meta.synth_model, None);
    assert_eq!(migrated.meta.tool_calls, 0);
}

#[test]
fn migration_fail_derives_fail_verdict() {
    let doc = v1_doc(Verdict::Fail, vec![v1_finding(Severity::Blocking, "boom")]);
    let v1 = parse_review_result(&doc).expect("v1 parses");
    let migrated = migrate_v1_to_v2(v1);
    assert_eq!(migrated.review.expect("review").verdict, Verdict::Fail);
}

#[test]
fn migration_execution_failure_has_no_review_but_meta() {
    let v1 = ReviewResult {
        schema_version: REVIEW_SCHEMA_VERSION,
        status: ExecutionStatus::Failure,
        review: None,
    };
    let migrated = migrate_v1_to_v2(v1);
    assert_eq!(migrated.status, ExecutionStatus::Failure);
    assert_eq!(migrated.review, None);
    assert_eq!(migrated.meta.migrated_from_schema_version, Some(1));
}

#[test]
fn migration_ids_are_deterministic_and_content_scoped() {
    let doc_a = v1_doc(Verdict::Pass, vec![v1_finding(Severity::Warning, "alpha")]);
    let doc_b = v1_doc(Verdict::Pass, vec![v1_finding(Severity::Warning, "beta")]);
    let id_a1 = migrate_v1_to_v2(parse_review_result(&doc_a).unwrap())
        .review
        .unwrap()
        .findings[0]
        .id
        .clone();
    let id_a2 = migrate_v1_to_v2(parse_review_result(&doc_a).unwrap())
        .review
        .unwrap()
        .findings[0]
        .id
        .clone();
    let id_b = migrate_v1_to_v2(parse_review_result(&doc_b).unwrap())
        .review
        .unwrap()
        .findings[0]
        .id
        .clone();
    assert_eq!(id_a1, id_a2, "same v1 twice -> identical ids");
    assert_ne!(id_a1, id_b, "differing title -> different ids");
    assert!(id_a1.starts_with("f_"));
    assert!(id_a1.len() <= 64, "id within cap: {id_a1}");
}

#[test]
fn fingerprint_buckets_lines_and_prefers_symbol() {
    let at = |line: u32| {
        finding_fingerprint(
            Category::Security,
            Some("src/main.rs"),
            Some(line),
            None,
            "evidence head",
        )
    };
    assert_eq!(at(11), at(19), "same decade bucket");
    assert_ne!(at(11), at(21), "different decade bucket");
    let with_symbol = finding_fingerprint(
        Category::Security,
        Some("src/main.rs"),
        Some(11),
        Some("run"),
        "evidence head",
    );
    let with_symbol_other_line = finding_fingerprint(
        Category::Security,
        Some("src/main.rs"),
        Some(99),
        Some("run"),
        "evidence head",
    );
    assert_eq!(with_symbol, with_symbol_other_line);
    assert_ne!(with_symbol, at(11));
}

#[test]
fn derive_verdict_is_pure_severity() {
    assert_eq!(derive_verdict(&[]), Verdict::Pass);
    let mut doc = native_v2();
    let findings = &mut doc.review.as_mut().unwrap().findings;
    findings[0].severity = Severity::Blocking;
    findings[0].confidence = 0;
    findings[0].verifier = Some(VerifierOutcome {
        verdict: Verification::Refuted,
        confidence: 100,
        rationale: "looked again".to_string(),
    });
    assert_eq!(
        derive_verdict(findings),
        Verdict::Fail,
        "blocking always fails, regardless of confidence/verifier"
    );
}

#[test]
fn native_v2_round_trips_through_parse_any() {
    // Canonical shape is v3 since the schema v3 bump: a native
    // v2 blob validates under the frozen v2 contract, then
    // migrates forward in memory (blob text untouched).
    let doc = native_v2();
    let json = serde_json::to_string(&doc).expect("serializes");
    let back = parse_review_result_any(&json).expect("parses");
    assert_eq!(back, migrate_v2_to_v3(doc));

    // Missing `legacy` parses as false (its serde default).
    let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
    value["review"]["findings"][0]
        .as_object_mut()
        .unwrap()
        .remove("legacy");
    let back = parse_review_result_any(&value.to_string()).expect("parses without legacy");
    assert!(!back.review.unwrap().findings[0].legacy);
}

#[test]
fn parse_any_version_dispatch() {
    let err = parse_review_result_any(r#"{"schema_version":99,"status":"success"}"#)
        .expect_err("unknown version rejected");
    assert!(matches!(
        err,
        CaduceusError::ReviewSchemaVersion {
            found: 99,
            supported: 3
        }
    ));

    let err =
        parse_review_result_any(r#"{"status":"success"}"#).expect_err("missing version rejected");
    expect_config_contains(&err, "missing integer schema_version");

    let err = parse_review_result_any(r#"{"schema_version":"2"}"#)
        .expect_err("non-integer version rejected");
    expect_config_contains(&err, "missing integer schema_version");
}

#[test]
fn v2_validator_rejections() {
    let base = native_v2();
    validate_review_result_v2(&base).expect("base is valid");

    let mut doc = base.clone();
    doc.review.as_mut().unwrap().findings[0].confidence = 101;
    expect_config_contains(
        &validate_review_result_v2(&doc).expect_err("confidence 101"),
        "confidence must be <= 100",
    );

    let mut doc = base.clone();
    doc.review.as_mut().unwrap().findings[0].severity = Severity::Blocking;
    expect_config_contains(
        &validate_review_result_v2(&doc).expect_err("pass with blocking"),
        "must not carry blocking",
    );

    let mut doc = base.clone();
    doc.review.as_mut().unwrap().verdict = Verdict::Fail;
    expect_config_contains(
        &validate_review_result_v2(&doc).expect_err("fail without blocking"),
        "requires at least one blocking",
    );

    let mut doc = base.clone();
    doc.review = None;
    expect_config_contains(
        &validate_review_result_v2(&doc).expect_err("success without review"),
        "must be present",
    );

    let mut doc = base.clone();
    let extra = doc.review.as_ref().unwrap().findings[0].evidence[0].clone();
    for _ in 0..4 {
        doc.review.as_mut().unwrap().findings[0]
            .evidence
            .push(extra.clone());
    }
    expect_config_contains(
        &validate_review_result_v2(&doc).expect_err("evidence count 5"),
        "evidence exceeds limit",
    );

    let mut doc = base.clone();
    doc.review.as_mut().unwrap().findings[0].evidence[0].line_end = 9;
    expect_config_contains(
        &validate_review_result_v2(&doc).expect_err("evidence span inverted"),
        "evidence[0]",
    );

    let mut doc = base.clone();
    doc.review.as_mut().unwrap().findings[0].line = Some(0);
    expect_config_contains(
        &validate_review_result_v2(&doc).expect_err("line 0"),
        "1-based",
    );

    let mut doc = base.clone();
    doc.review.as_mut().unwrap().findings[0].path = None;
    expect_config_contains(
        &validate_review_result_v2(&doc).expect_err("line without path"),
        "line requires a path",
    );

    let mut doc = base.clone();
    doc.review.as_mut().unwrap().findings[0].path = Some("../x.rs".to_string());
    expect_config_contains(
        &validate_review_result_v2(&doc).expect_err("dotdot path"),
        "'..' components",
    );

    let mut doc = base.clone();
    doc.review.as_mut().unwrap().findings[0]
        .verifier
        .as_mut()
        .unwrap()
        .confidence = 101;
    expect_config_contains(
        &validate_review_result_v2(&doc).expect_err("verifier confidence 101"),
        "verifier confidence must be <= 100",
    );

    let mut doc = base.clone();
    doc.meta.finished_at = doc.meta.started_at;
    doc.meta.started_at = Some("2026-12-15T11:00:00Z".parse().expect("ts"));
    expect_config_contains(
        &validate_review_result_v2(&doc).expect_err("started after finished"),
        "precedes",
    );
}

#[test]
fn v2_json_level_rejections() {
    let json = serde_json::to_string(&native_v2()).expect("serializes");

    let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
    value["review"]["findings"][0]["category"] = serde_json::json!("banana");
    let err = parse_review_result_any(&value.to_string()).expect_err("unknown category");
    assert!(format!("{err:?}").contains("malformed"), "got: {err:?}");

    let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
    value
        .as_object_mut()
        .unwrap()
        .insert("surprise".to_string(), serde_json::json!(true));
    let err = parse_review_result_any(&value.to_string()).expect_err("unknown field");
    assert!(format!("{err:?}").contains("unknown field"), "got: {err:?}");
}

fn history_text(result_json: &str) -> String {
    let file = ReviewHistoryFile {
        version: REVIEW_HISTORY_FILE_VERSION,
        rows: vec![ReviewHistoryRow {
            review_run_id: "run-v2".to_string(),
            repository: RepositoryId {
                owner: "octocat".to_string(),
                repo: "hello-world".to_string(),
            },
            pull_request: 42,
            head_sha: "a".repeat(40),
            review_generation: 1,
            completed_at: "2026-12-15T10:00:00Z".parse().expect("ts"),
            result_json: result_json.to_string(),
        }],
    };
    serialize_review_history(&file).expect("history serializes")
}

#[test]
fn history_branch_validates_v2_and_keeps_other_versions_opaque() {
    // Valid v2 row loads.
    let v2_json = serde_json::to_string(&native_v2()).expect("serializes");
    parse_review_history(&history_text(&v2_json)).expect("valid v2 row loads");

    // v2 row with a verdict mismatch is StateCorrupt at load.
    let mut bad = native_v2();
    bad.review.as_mut().unwrap().verdict = Verdict::Fail;
    let bad_json = serde_json::to_string(&bad).expect("serializes");
    let err = parse_review_history(&history_text(&bad_json)).expect_err("invalid v2 rejected");
    assert!(
        matches!(err, CaduceusError::StateCorrupt { .. }),
        "got: {err:?}"
    );
    assert!(
        format!("{err:?}").contains("not a valid ReviewResultV2/V3"),
        "got: {err:?}"
    );

    // Valid v1 row still loads through the v1 branch.
    let v1_json = v1_doc(Verdict::Pass, vec![]);
    parse_review_history(&history_text(&v1_json)).expect("valid v1 row loads");

    // Unknown future version stays opaque-accepted.
    parse_review_history(&history_text(
        r#"{"schema_version":99,"status":"success","review":null}"#,
    ))
    .expect("version 99 opaque");
}

#[test]
fn parse_any_never_rewrites_the_v1_document() {
    let doc = v1_doc(Verdict::Fail, vec![v1_finding(Severity::Blocking, "boom")]);
    let migrated = parse_review_result_any(&doc).expect("migrates");
    assert_eq!(migrated.review.expect("review").verdict, Verdict::Fail);

    // The original text is untouched and still parses as v1.
    let v1 = parse_review_result(&doc).expect("still v1");
    assert_eq!(v1.review.expect("review").verdict, Verdict::Fail);
}

#[test]
fn validator_rejects_malformed_finding_ids() {
    // Fingerprint format is pinned: `f_` + 32 lowercase hex chars.
    for bad in [
        "x",
        "f_0123",
        "f_0123456789ABCDEF0123456789abcdef",
        "f_0123456789abcdef0123456789abcdeg",
        "f_0123456789abcdef0123456789abcdef0",
    ] {
        let mut doc = native_v2();
        doc.review.as_mut().expect("review").findings[0].id = bad.to_string();
        let err = validate_review_result_v2(&doc).expect_err("malformed id must fail");
        assert!(
            format!("{err}").contains("32 lowercase hex"),
            "{bad}: got {err}"
        );
    }
    // The canonical fixture id still validates.
    validate_review_result_v2(&native_v2()).expect("canonical id validates");
}
