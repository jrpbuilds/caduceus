//! Capture seam tests: pure assembly
//! from fabricated cluster/verifier/decision triples, the
//! fail-soft store, and hygiene pins (N1/N2), over the
//! production `assemble_capture`/`persist_capture` seams.
//! End-to-end capture through `run_engine` rides later
//! wiring; the identity recomputation here pins the
//! assembly tap that wiring will call.

use caduceus::llm::capabilities::is_snapshot_excluded_name;
use caduceus::llm::types::ReasoningEffort;
use caduceus::review::engine::capture::{
    assemble_capture, examined_priority_count, persist_capture, CaptureAssembly,
    CaptureLaneLoopStats, CaptureLaneSkip, CaptureLaneUsage, CapturePersist, CapturePrepFacts,
    CaptureRecord, CAPTURE_DIR_NAME, CAPTURE_SCHEMA_FILE_NAME, CAPTURE_SCHEMA_VERSION,
};
use caduceus::review::engine::dedupe::{dedupe_findings, Cluster, TruncatedClusters};
use caduceus::review::engine::finder::{CandidateCapture, CapturedDrop, FinderOutcome};
use caduceus::review::engine::tools::SpanReadFailure;
use caduceus::review::engine::verifier::{SpanReadOutcome, VerifiedCluster};
use caduceus::review::gate::{
    gate, static_path_guard_applies, GateDecision, GateErrorClass, GateEvidence, GateInput,
    GateReason, PreGate, VerifierHalf, PRODUCTION_BANDS,
};
use caduceus::review::{
    Category, Evidence, Finding, GateStratum, RunMeta, Severity, TokenUsage, Verification,
    VerifierOutcome,
};
#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::tempdir;

#[allow(clippy::too_many_arguments)]
fn finding(
    id: &str,
    severity: Severity,
    category: Category,
    confidence: u8,
    title: &str,
    path: Option<&str>,
    line: Option<u32>,
    source_finder: &str,
) -> Finding {
    Finding {
        id: id.to_string(),
        severity,
        category,
        confidence,
        title: title.to_string(),
        body: format!("body of {title}"),
        path: path.map(str::to_string),
        line,
        line_end: line,
        symbol: None,
        evidence: Vec::new(),
        repro: None,
        remediation: None,
        source_finder: source_finder.to_string(),
        verifier: None,
        legacy: false,
        finder_confidence: Some(confidence),
        proposed_severity: None,
        gate: if source_finder.starts_with("static:") {
            Some(GateStratum::StaticExempt)
        } else {
            None
        },
    }
}

fn ev(path: &str, line: u32, snippet: &str) -> Evidence {
    Evidence {
        path: path.to_string(),
        line_start: line,
        snippet: snippet.to_string(),
        line_end: line,
    }
}

fn usage(prompt: u64) -> Option<TokenUsage> {
    Some(TokenUsage {
        prompt_tokens: Some(prompt),
        completion_tokens: Some(5),
        total_tokens: Some(prompt + 5),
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
}

fn meta() -> RunMeta {
    RunMeta {
        engine_version: "caduceus-engine-3".to_string(),
        finder_model: Some("finder-model".to_string()),
        verifier_model: None,
        synth_model: None,
        usage: None,
        tool_calls: 0,
        started_at: None,
        finished_at: None,
        migrated_from_schema_version: None,
        rubric_version: None,
        gate_ran: true,
        lane_failures: Vec::new(),
        degraded_reason: None,
        usage_calls_total: 0,
        usage_prompt_n: 0,
        usage_completion_n: 0,
        usage_total_n: 0,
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
        gate_mode: None,
        coverage: None,
    }
}

fn outcome_verified(
    verdict: Verification,
    confidence: u8,
    rationale: &str,
    category_agrees: bool,
) -> VerifiedCluster {
    VerifiedCluster {
        half: VerifierHalf::Outcome {
            verdict,
            confidence,
            category_agrees,
        },
        outcome: Some(VerifierOutcome {
            verdict,
            confidence,
            rationale: rationale.to_string(),
            category_agrees,
        }),
        attempts: 1,
        sends: 1,
        usage: vec![usage(10)],
        model_reported: Some("fake-model".to_string()),
        span_read: SpanReadOutcome::NotAttempted,
        effort: Some(ReasoningEffort::High),
    }
}

fn error_verified(class: GateErrorClass, attempts: u8, sends: u32) -> VerifiedCluster {
    VerifiedCluster {
        half: VerifierHalf::Error(class),
        outcome: None,
        attempts,
        sends,
        usage: Vec::new(),
        model_reported: None,
        span_read: SpanReadOutcome::NotAttempted,
        effort: (sends > 0).then_some(ReasoningEffort::High),
    }
}

fn decision_for(
    pre: PreGate,
    effective: Severity,
    finder_confidence: u8,
    verifier: Option<VerifierHalf>,
    resolved: bool,
    union_n: usize,
    category: Category,
) -> GateDecision {
    gate(
        &GateInput {
            pre,
            effective_severity: effective,
            finder_confidence,
            verifier,
            evidence: GateEvidence {
                representative_resolved: resolved,
                union_n,
            },
            category,
        },
        PRODUCTION_BANDS,
    )
}

fn finder_outcome(captures: Vec<CandidateCapture>, drops: Vec<CapturedDrop>) -> FinderOutcome {
    FinderOutcome {
        captures,
        drops,
        usage_responses: vec![usage(20)],
        model_used: "finder-model".to_string(),
        tool_calls: 0,
        degraded: None,
        suspect_decode_failures: 0,
        loop_stats: None,
    }
}

fn assembly<'a>(
    meta_stamp: &'a RunMeta,
    finder: &'a FinderOutcome,
    clusters: &'a [Cluster],
    verified: &'a [VerifiedCluster],
    decisions: &'a [GateDecision],
    truncated: &'a TruncatedClusters,
) -> CaptureAssembly<'a> {
    CaptureAssembly {
        run_id: ulid::Ulid::generate().to_string(),
        meta_stamp,
        degraded: false,
        degraded_reason: None,
        finder_outcome: finder,
        clusters,
        verified,
        decisions,
        truncated,
        suspect_decode_failures: 0,
        secret: None,
        lane_usage: &[],
        lane_failures: &[],
        lane_skips: &[],
        lane_loop_stats: &[],
        review_token_ceiling: 0,
        bucket_token_wall: 0,
        synth_outcome: None,
        synth_attempts: 0,
        ceiling_pre_gate: false,
        review_usd_ceiling_micro: 0,
        pooled_judged_micro_usd: 0,
        usd_unavailable_n: 0,
        prep_facts: CapturePrepFacts::default(),
        leg_weight_stage: String::new(),
        leg_weight_stamp: caduceus::review::engine::capture::LegWeightStamp::default(),
        synth_usage_responses: Vec::new(),
        budget_preset: String::new(),
        pull_request: 0,
        head_sha: String::new(),
        merge_base_sha: String::new(),
        prep_timings: None,
        verifier_ms: None,
        synth_ms: None,
        route_class: String::new(),
        repository: String::new(),
        config_posture_sha256: String::new(),
        gate_signal: None,
        coverage: None,
    }
}

fn no_truncation() -> TruncatedClusters {
    TruncatedClusters {
        count: 0,
        reason: "dedupe_cap_100",
    }
}

/// C1 · Error-class capture halves: each frozen class rows
/// `final_confidence: None`, the snake_case class string
/// single-sourced from `GateErrorClass::as_str()`, persisted
/// confidence == finder value, stratum VerifierError.
#[test]
fn c1_error_rows_capture_class_strings() {
    let cases = [
        (GateErrorClass::DecodeFailed, "verifier_error:decode_failed"),
        (
            GateErrorClass::TransportTransient,
            "verifier_error:transport_transient",
        ),
        (
            GateErrorClass::BudgetExhausted,
            "verifier_error:budget_exhausted",
        ),
    ];
    for (class, expected) in cases {
        let rep = finding(
            "f_err",
            Severity::Blocking,
            Category::Correctness,
            77,
            "error row",
            Some("src/a.rs"),
            Some(10),
            "core",
        );
        let cluster = Cluster {
            representative: rep,
            members: Vec::new(),
            static_tier: None,
        };
        let verified = error_verified(class, 2, 2);
        let decision = decision_for(
            PreGate::Verifiable,
            Severity::Blocking,
            77,
            Some(VerifierHalf::Error(class)),
            true,
            1,
            Category::Correctness,
        );
        let meta = meta();
        let finder = finder_outcome(Vec::new(), Vec::new());
        let record = assemble_capture(assembly(
            &meta,
            &finder,
            std::slice::from_ref(&cluster),
            std::slice::from_ref(&verified),
            std::slice::from_ref(&decision),
            &no_truncation(),
        ));
        assert_eq!(record.clusters.len(), 1, "error row persists as a cluster");
        let row = &record.clusters[0].representative;
        assert_eq!(
            row.verifier_error.as_deref(),
            Some(expected),
            "capture error string is the snake_case class form"
        );
        assert_eq!(
            row.final_confidence, None,
            "error rows carry no final confidence"
        );
        assert_eq!(
            row.persisted_confidence,
            Some(77),
            "persisted confidence is the finder value"
        );
        assert_eq!(
            row.gate_stratum,
            Some(GateStratum::VerifierError),
            "error row stratum is VerifierError"
        );
        assert!(
            row.verifier.is_none(),
            "error rows carry no verifier outcome"
        );
        assert_eq!(
            row.verify_attempts, 2,
            "attempts persisted from the verifier row"
        );
        assert_eq!(row.verify_sends, 2, "sends persisted from the verifier row");
    }
}

/// C2 · Guarded-marker capture reason (re-pointed): the
/// wiring producer marks the decision `StaticPathGuard`
/// (mirrored here on the capture-bound copy, after the
/// decision is taken), and capture echoes it verbatim as
/// `static_path_guard` with no secondary reason — the same
/// bytes the former capture-side heuristic produced.
#[test]
fn c2_static_path_guard_capture_reason() {
    let mut guarded = finding(
        "f_guard",
        Severity::Warning,
        Category::Correctness,
        95,
        "marker",
        Some("docs/guide.md"),
        Some(12),
        "static:core/merge-conflict-marker",
    );
    guarded.proposed_severity = Some(Severity::Blocking);
    // Producer marking, as wiring does after `apply_decision`.
    assert!(
        static_path_guard_applies(
            &guarded.source_finder,
            Severity::Blocking,
            Severity::Warning
        ),
        "fixture satisfies the producer predicate"
    );
    let cluster = Cluster {
        representative: guarded,
        members: Vec::new(),
        static_tier: Some(caduceus::review::engine::dedupe::StaticTier::A),
    };
    let verified = error_verified(GateErrorClass::BudgetExhausted, 0, 0);
    let mut decision = decision_for(
        PreGate::StaticExempt,
        Severity::Warning,
        95,
        None,
        true,
        1,
        Category::Correctness,
    );
    decision.reason = GateReason::StaticPathGuard;
    let meta = meta();
    let finder = finder_outcome(Vec::new(), Vec::new());
    let record = assemble_capture(assembly(
        &meta,
        &finder,
        std::slice::from_ref(&cluster),
        std::slice::from_ref(&verified),
        std::slice::from_ref(&decision),
        &no_truncation(),
    ));
    let row = &record.clusters[0].representative;
    assert_eq!(
        row.gate_reason, "static_path_guard",
        "guarded marker capture reason is the pinned string"
    );
    assert_eq!(
        row.gate_secondary_reason, None,
        "producer marking never duplicates into the secondary field"
    );
    let bytes = serde_json::to_string(&record).expect("serialize capture");
    assert!(
        bytes.contains(r#""gate_reason":"static_path_guard""#),
        "guarded serialised capture carries the pinned reason bytes"
    );
    assert!(
        bytes.contains(r#""gate_secondary_reason":null"#),
        "guarded serialised capture keeps secondary null (byte-identical shape)"
    );
    assert_eq!(
        row.verifier_error, None,
        "static rows never carry a verifier error string"
    );
    assert_eq!(
        row.verify_attempts, 0,
        "static rows record zero verifier attempts"
    );
    assert_eq!(
        row.proposed_severity,
        Severity::Blocking,
        "capture keeps the pre-guard proposal"
    );
    assert_eq!(
        row.persisted_severity,
        Some(Severity::Warning),
        "guarded marker persists at warning"
    );
}

/// Capture inversion: a guarded finding whose
/// decision the producer did NOT mark now echoes the plain
/// decision reason — the deleted capture-side heuristic must
/// not survive as a fallback re-deriving the guard.
#[test]
fn unmarked_guarded_decision_echoes_static_exempt() {
    let mut guarded = finding(
        "f_guard_unmarked",
        Severity::Warning,
        Category::Correctness,
        95,
        "marker",
        Some("docs/guide.md"),
        Some(12),
        "static:core/merge-conflict-marker",
    );
    guarded.proposed_severity = Some(Severity::Blocking);
    let cluster = Cluster {
        representative: guarded,
        members: Vec::new(),
        static_tier: Some(caduceus::review::engine::dedupe::StaticTier::A),
    };
    let verified = error_verified(GateErrorClass::BudgetExhausted, 0, 0);
    let decision = decision_for(
        PreGate::StaticExempt,
        Severity::Warning,
        95,
        None,
        true,
        1,
        Category::Correctness,
    );
    let meta = meta();
    let finder = finder_outcome(Vec::new(), Vec::new());
    let record = assemble_capture(assembly(
        &meta,
        &finder,
        std::slice::from_ref(&cluster),
        std::slice::from_ref(&verified),
        std::slice::from_ref(&decision),
        &no_truncation(),
    ));
    let row = &record.clusters[0].representative;
    assert_eq!(
        row.gate_reason, "static_exempt",
        "unmarked decision echoes verbatim; no heuristic fallback"
    );
}

/// C3/F7b · Static tier recorded per representative and per
/// member, serialised from cluster state.
#[test]
fn c3_static_tier_recorded_per_rep_and_member() {
    let tier_b_rep = finding(
        "f_b",
        Severity::Warning,
        Category::Security,
        85,
        "tier b rep",
        Some("src/a.rs"),
        Some(10),
        "static:core/cloud-credential",
    );
    let tier_b_member = finding(
        "f_bm",
        Severity::Warning,
        Category::Security,
        80,
        "tier b member",
        Some("src/a.rs"),
        Some(12),
        "static:core/credential-assignment",
    );
    let llm_rep = finding(
        "f_l",
        Severity::Blocking,
        Category::Correctness,
        90,
        "llm rep",
        Some("src/b.rs"),
        Some(10),
        "core",
    );
    let llm_member = finding(
        "f_lm",
        Severity::Blocking,
        Category::Correctness,
        85,
        "llm member",
        Some("src/b.rs"),
        Some(11),
        "core",
    );
    let out = dedupe_findings(vec![tier_b_member, llm_member, llm_rep, tier_b_rep]);
    assert_eq!(out.clusters.len(), 2, "two clusters formed");

    let verified: Vec<VerifiedCluster> = out
        .clusters
        .iter()
        .map(|c| {
            if c.representative.source_finder.starts_with("static:") {
                error_verified(GateErrorClass::BudgetExhausted, 0, 0)
            } else {
                outcome_verified(Verification::Confirmed, 90, "looks right", true)
            }
        })
        .collect();
    let decisions: Vec<GateDecision> = out
        .clusters
        .iter()
        .zip(verified.iter())
        .map(|(c, v)| {
            let pre = if c.representative.source_finder.starts_with("static:") {
                PreGate::StaticExempt
            } else {
                PreGate::Verifiable
            };
            decision_for(
                pre,
                c.representative.severity,
                c.representative.confidence,
                if pre == PreGate::StaticExempt {
                    None
                } else {
                    Some(v.half)
                },
                true,
                c.representative.evidence.len(),
                c.representative.category,
            )
        })
        .collect();

    let meta = meta();
    let finder = finder_outcome(Vec::new(), Vec::new());
    let record = assemble_capture(assembly(
        &meta,
        &finder,
        &out.clusters,
        &verified,
        &decisions,
        &out.truncated,
    ));
    let tier_b = record
        .clusters
        .iter()
        .find(|c| c.static_tier.as_deref() == Some("B"))
        .expect("Tier-B cluster recorded");
    assert_eq!(tier_b.members.len(), 1, "Tier-B member recorded");
    assert_eq!(
        tier_b.members[0].static_tier.as_deref(),
        Some("B"),
        "member tier recorded per member"
    );
    let plain = record
        .clusters
        .iter()
        .find(|c| c.static_tier.is_none())
        .expect("plain cluster recorded");
    assert_eq!(
        plain.members[0].static_tier, None,
        "LLM member tier is none"
    );
}

fn capture_with_persisted_and_refuted_rows() -> CaptureRecord {
    let mut kept = finding(
        "f_keep",
        Severity::Blocking,
        Category::Correctness,
        90,
        "kept title",
        Some("src/a.rs"),
        Some(10),
        "core",
    );
    kept.body = "PLANTEDBODY-PERSISTED-1 sk-KEPTBODYSECRET1234567890".to_string();
    kept.evidence.push(ev("src/a.rs", 10, "let a = 1;"));
    let mut dropped_rep = finding(
        "f_drop",
        Severity::Warning,
        Category::Security,
        80,
        "dropped title",
        Some("src/b.rs"),
        Some(10),
        "core",
    );
    dropped_rep.body = "PLANTEDBODY-DROPPED-2 sk-DROPBODYSECRET1234567890".to_string();
    dropped_rep.evidence.push(ev("src/b.rs", 10, "let b = 2;"));

    let clusters = vec![
        Cluster {
            representative: kept,
            members: Vec::new(),
            static_tier: None,
        },
        Cluster {
            representative: dropped_rep,
            members: Vec::new(),
            static_tier: None,
        },
    ];
    let verified = vec![
        outcome_verified(Verification::Confirmed, 83, "real defect", true),
        outcome_verified(Verification::Refuted, 72, "not a defect", true),
    ];
    let decisions = vec![
        decision_for(
            PreGate::Verifiable,
            Severity::Blocking,
            90,
            Some(verified[0].half),
            true,
            1,
            Category::Correctness,
        ),
        decision_for(
            PreGate::Verifiable,
            Severity::Warning,
            80,
            Some(verified[1].half),
            true,
            1,
            Category::Security,
        ),
    ];
    let mut meta = meta();
    meta.started_at = Some("2026-12-28T12:00:00Z".parse().unwrap());
    meta.finished_at = Some("2026-12-28T12:00:37Z".parse().unwrap());
    let finder = finder_outcome(
        Vec::new(),
        vec![CapturedDrop::minimal(
            "invalid_evidence_pointer",
            "bad pointer".into(),
            1,
        )],
    );
    let truncated = no_truncation();
    let mut input = assembly(&meta, &finder, &clusters, &verified, &decisions, &truncated);
    input.pull_request = 42;
    input.repository = "example/synthetic".into();
    input.head_sha = "b".repeat(40);
    input.merge_base_sha = "c".repeat(40);
    input.config_posture_sha256 = "d".repeat(64);
    input.route_class = "local".into();
    input.gate_signal = Some("confidence_bands".into());
    input.pooled_judged_micro_usd = 1_234_567;
    assemble_capture(input)
}

#[test]
fn n1_no_body_text_and_dropped_routing() {
    let record = capture_with_persisted_and_refuted_rows();
    assert_eq!(record.clusters.len(), 1, "persisted row in clusters");
    assert_eq!(record.dropped.len(), 1, "refuted row in dropped");
    assert_eq!(
        record.dropped[0].finding_id, "f_drop",
        "dropped row identity recorded"
    );
    assert_eq!(
        record.dropped[0].gate_action, "drop",
        "dropped row records the drop action"
    );

    let bytes = serde_json::to_string(&record).expect("serialize capture");
    assert!(
        bytes.contains("PLANTEDBODY-PERSISTED-1"),
        "persisted body text retained in capture bytes"
    );
    assert!(
        bytes.contains("PLANTEDBODY-DROPPED-2"),
        "dropped body text retained in capture bytes"
    );
    assert!(
        !bytes.contains("sk-KEPTBODYSECRET") && !bytes.contains("sk-DROPBODYSECRET"),
        "credential shapes scrubbed from retained finding bodies"
    );
    assert!(bytes.contains("kept title"), "titles retained in capture");
}

#[test]
#[ignore = "requires Python 3, exercised by the offline eval workflow"]
fn current_capture_round_trips_through_eval_adapter() {
    use serde_json::{json, Value};
    use std::{fs, process::Command};

    let root = tempdir("capture-eval");
    let record = capture_with_persisted_and_refuted_rows();
    if let CapturePersist::Skipped(reason) = persist_capture(&root, &record, "synthetic-claim") {
        panic!("capture skipped: {reason}");
    }
    let truth = root.join("truth.json");
    fs::write(
        &truth,
        json!({
            "eval_set_version": "synthetic",
            "repository": "example/synthetic",
            "prs": [{"pr": 42, "head_sha": "b".repeat(40), "base_sha": "a".repeat(40)}],
        })
        .to_string(),
    )
    .unwrap();
    let findings = root.join("findings.json");
    let result = Command::new("python3")
        .arg("tests/eval/run_eval.py")
        .arg("--from-captures")
        .arg(root.join(CAPTURE_DIR_NAME))
        .arg("--ground-truth")
        .arg(truth)
        .args(["--eval-set-version", "synthetic", "--output"])
        .arg(&findings)
        .output()
        .expect("start offline adapter");
    assert!(
        result.status.success(),
        "adapter failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );

    let export: Value = serde_json::from_slice(&fs::read(findings).unwrap()).unwrap();
    let run = &export["run"];
    assert_eq!(run["eval_set_version"], "synthetic");
    assert_eq!(run["repository"], "example/synthetic");
    assert_eq!(run["engine_version"], "caduceus-engine-3");
    assert_eq!(
        run["caduceus_sha"],
        record
            .worker_binary_sha256
            .as_deref()
            .expect("binary digest")
    );
    assert_eq!(run["system_template_sha256"], record.system_template_sha256);
    assert_eq!(run["config_hash"], "d".repeat(64));
    assert_eq!(run["route_class"], "local");
    assert_eq!(run["gate_signal"], "confidence_bands");
    assert_eq!(run["provenance"], "unverified", "no operator metadata");

    let [scan] = export["prs"].as_array().unwrap().as_slice() else {
        panic!("expected one adapted scan");
    };
    assert_eq!(scan["pr"], 42);
    assert_eq!(scan["run_id"], record.run_id);
    assert_eq!(scan["head_sha"], "b".repeat(40));
    assert_eq!(scan["merge_base_sha"], "c".repeat(40));
    assert_eq!(scan["cost_usd"], 1.234_567);
    assert_eq!(scan["latency_s"], 37.0);
    assert_eq!(scan["finder_candidates"], 3);
    assert_eq!(scan["verifier_killed"], 1);
    let rows = scan["findings"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "finder drops count only as candidates");
    for (original, id, action, confidence, severity) in [
        (
            &record.clusters[0].representative,
            "f_keep",
            "persist",
            83,
            "blocking",
        ),
        (&record.dropped[0], "f_drop", "drop", 72, "warning"),
    ] {
        let row = rows.iter().find(|row| row["id"] == id).expect("finding");
        assert_eq!(row["gate_action"], action);
        assert_eq!(row["confidence"], confidence);
        assert_eq!(row["severity"], severity);
        assert_eq!(row["path"].as_str(), original.path.as_deref());
        assert_eq!(row["line"], 10);
        assert_eq!(row["evidence"][0]["snippet"], original.evidence[0].snippet);
        assert_eq!(row["title"], original.title);
        assert_eq!(row["body"].as_str(), original.body.as_deref());
        assert_eq!(row.get("label"), Some(&Value::Null));
    }
}

/// N2 · Rationale re-scrubbed at capture write: a token
/// shape reaching assembly (bypassing decode scrub) never
/// lands in capture JSON.
#[test]
fn n2_rationale_rescrubbed_at_capture_write() {
    let rep = finding(
        "f_n2",
        Severity::Blocking,
        Category::Correctness,
        90,
        "n2 row",
        Some("src/a.rs"),
        Some(10),
        "core",
    );
    let cluster = Cluster {
        representative: rep,
        members: Vec::new(),
        static_tier: None,
    };
    let verified = outcome_verified(
        Verification::Confirmed,
        90,
        "looks fine sk-N2TOKENVALUE1234567890 here",
        true,
    );
    let decision = decision_for(
        PreGate::Verifiable,
        Severity::Blocking,
        90,
        Some(verified.half),
        true,
        1,
        Category::Correctness,
    );
    let meta = meta();
    let finder = finder_outcome(Vec::new(), Vec::new());
    let record = assemble_capture(assembly(
        &meta,
        &finder,
        std::slice::from_ref(&cluster),
        std::slice::from_ref(&verified),
        std::slice::from_ref(&decision),
        &no_truncation(),
    ));
    let capture_verifier = record.clusters[0]
        .representative
        .verifier
        .clone()
        .expect("verifier outcome captured");
    assert!(
        !capture_verifier.rationale.contains("sk-N2TOKEN"),
        "token shape scrubbed at capture write"
    );
    assert!(
        capture_verifier.rationale.len() <= 2048,
        "capture rationale bounded at the decode cap"
    );
}

/// R1 · Run-level record: usage vecs stay per-stageseparate,
/// stamps echo meta, degraded and suspect counters pass
/// through, finder drops carry scrubbed labels.
#[test]
fn r1_run_level_fields_and_finder_drops() {
    let rep = finding(
        "f_r1",
        Severity::Blocking,
        Category::Correctness,
        90,
        "r1 row",
        Some("src/a.rs"),
        Some(10),
        "core",
    );
    let cluster = Cluster {
        representative: rep,
        members: Vec::new(),
        static_tier: None,
    };
    let verified = outcome_verified(Verification::Confirmed, 90, "real", true);
    let decision = decision_for(
        PreGate::Verifiable,
        Severity::Blocking,
        90,
        Some(verified.half),
        true,
        1,
        Category::Correctness,
    );
    let meta = meta();
    let mut finder = finder_outcome(
        Vec::new(),
        vec![CapturedDrop::minimal(
            "invalid_evidence_pointer",
            "bad pointer sk-DROPLABELTOKEN1234567890".to_string(),
            2,
        )],
    );
    finder.usage_responses = vec![usage(20), usage(30)];
    let truncated = no_truncation();
    let mut input = assembly(
        &meta,
        &finder,
        std::slice::from_ref(&cluster),
        std::slice::from_ref(&verified),
        std::slice::from_ref(&decision),
        &truncated,
    );
    input.degraded = true;
    input.suspect_decode_failures = 3;
    let record = assemble_capture(input);

    assert!(record.gate_ran, "gate_ran echoes meta");
    assert!(record.degraded, "degraded flag passes through");
    assert_eq!(
        record.engine_version, "caduceus-engine-3",
        "engine version provenance echoes meta"
    );
    assert_eq!(
        record.finder_usage_responses.len(),
        2,
        "finder usage vec kept separate"
    );
    assert_eq!(
        record.verifier_usage_responses.len(),
        1,
        "verifier usage vec kept separate"
    );
    assert_eq!(
        record.suspect_decode_failures, 3,
        "suspect decode failure count passes through"
    );
    assert_eq!(record.finder_drops.len(), 1, "finder drop recorded");
    assert_eq!(
        record.finder_drops[0].reason, "invalid_evidence_pointer",
        "finder drop reason recorded"
    );
    assert!(
        !record.finder_drops[0].label.contains("sk-DROPLABELTOKEN"),
        "finder drop label scrubbed at write"
    );
    assert_eq!(
        record.capture_schema_version, CAPTURE_SCHEMA_VERSION,
        "record stamps the current capture schema version"
    );
}

/// R2 · Truncated-clusters record passes through verbatim.
#[test]
fn r2_truncated_record_passthrough() {
    let meta = meta();
    let finder = finder_outcome(Vec::new(), Vec::new());
    let truncated = TruncatedClusters {
        count: 1,
        reason: "dedupe_cap_100",
    };
    let record = assemble_capture(assembly(&meta, &finder, &[], &[], &[], &truncated));
    assert_eq!(record.truncated_clusters.count, 1, "excess count recorded");
    assert_eq!(
        record.truncated_clusters.reason, "dedupe_cap_100",
        "pinned literal reason recorded"
    );
    assert!(record.clusters.is_empty(), "no truncated rows carried");
}

/// H6 const tie: the capture dir name is the single
/// registration token and the landed snapshot exclusion
/// covers it (list membership itself pinned in
/// capabilities_test).
#[test]
fn h6_capture_dir_name_is_snapshot_excluded() {
    assert_eq!(CAPTURE_DIR_NAME, "capture", "capture dir const value");
    assert!(
        is_snapshot_excluded_name(CAPTURE_DIR_NAME),
        "snapshot exclusion covers the capture dir"
    );
}

#[cfg(unix)]
fn mode_of(path: &std::path::Path) -> u32 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).expect("metadata").mode() & 0o777
}

#[cfg(unix)]
#[test]
fn h1_store_dir_mode_and_symlink_refusal() {
    let root = tempdir("capture-h1");
    let state = root.join("state");
    std::fs::create_dir_all(&state).expect("state dir");
    let meta = meta();
    let finder = finder_outcome(Vec::new(), Vec::new());
    let record = assemble_capture(assembly(&meta, &finder, &[], &[], &[], &no_truncation()));
    let outcome = persist_capture(&state, &record, "claim-h1");
    assert!(
        matches!(outcome, CapturePersist::Written(_)),
        "fresh persist writes the record"
    );
    assert_eq!(
        record.review_run_id, "",
        "persist stamps a clone; the caller's record is never mutated"
    );
    assert_eq!(
        mode_of(&state.join(CAPTURE_DIR_NAME)),
        0o700,
        "capture dir created mode 0700"
    );

    // Planted symlink at the capture path: refused, nothing
    // written through the link.
    let root2 = tempdir("capture-h1-link");
    let state2 = root2.join("state");
    let target = root2.join("target");
    std::fs::create_dir_all(&state2).expect("state2 dir");
    std::fs::create_dir_all(&target).expect("target dir");
    std::os::unix::fs::symlink(&target, state2.join(CAPTURE_DIR_NAME)).expect("plant symlink");
    let outcome = persist_capture(&state2, &record, "claim-h1");
    assert!(
        matches!(outcome, CapturePersist::Skipped("capture_dir_refused")),
        "symlinked capture dir refused"
    );
    let written: Vec<_> = std::fs::read_dir(&target)
        .expect("read target")
        .flatten()
        .collect();
    assert!(written.is_empty(), "nothing written through the symlink");
}

#[cfg(unix)]
#[test]
fn h2_file_mode_naming_and_distinct_runs() {
    let root = tempdir("capture-h2");
    let state = root.join("state");
    std::fs::create_dir_all(&state).expect("state dir");
    let meta = meta();
    let finder = finder_outcome(Vec::new(), Vec::new());
    let truncated = no_truncation();
    let mut first = assembly(&meta, &finder, &[], &[], &[], &truncated);
    let first_run_id = ulid::Ulid::generate().to_string();
    first.run_id = first_run_id.clone();
    let first_path = match persist_capture(&state, &assemble_capture(first), "claim-h2") {
        CapturePersist::Written(path) => path,
        CapturePersist::Skipped(_) => panic!("first persist skipped"),
    };
    assert_eq!(mode_of(&first_path), 0o600, "capture file mode 0600");
    assert_eq!(
        first_path
            .file_name()
            .expect("file name")
            .to_str()
            .expect("utf8"),
        format!("run-{first_run_id}.json"),
        "capture file naming is run-<ulid>.json"
    );
    let first_text = std::fs::read_to_string(&first_path).expect("first capture readable");
    assert!(
        first_text.contains("\"review_run_id\":\"claim-h2\""),
        "written record carries the claim ULID stamp (GT2 join)"
    );

    let mut second = assembly(&meta, &finder, &[], &[], &[], &truncated);
    second.run_id = ulid::Ulid::generate().to_string();
    let second_path = match persist_capture(&state, &assemble_capture(second), "claim-h2b") {
        CapturePersist::Written(path) => path,
        CapturePersist::Skipped(_) => panic!("second persist skipped"),
    };
    assert_ne!(
        first_path, second_path,
        "same-second runs land distinct files"
    );
}

#[test]
fn h3_future_schema_refuses_and_current_passes() {
    let root = tempdir("capture-h3");
    let state = root.join("state");
    let dir = state.join(CAPTURE_DIR_NAME);
    std::fs::create_dir_all(&dir).expect("capture dir");
    let future_path = dir.join("run-01FUTURE.json");
    let future_bytes = br#"{"capture_schema_version":99,"sentinel":true}"#;
    std::fs::write(&future_path, future_bytes).expect("plant future record");

    let meta = meta();
    let finder = finder_outcome(Vec::new(), Vec::new());
    let record = assemble_capture(assembly(&meta, &finder, &[], &[], &[], &no_truncation()));
    let outcome = persist_capture(&state, &record, "claim-h1");
    assert!(
        matches!(outcome, CapturePersist::Skipped("future_capture_schema")),
        "future schema refuses the persist"
    );
    assert_eq!(
        std::fs::read(&future_path).expect("read planted"),
        future_bytes,
        "planted future record byte-identical after refusal"
    );
    let count = std::fs::read_dir(&dir).expect("read dir").flatten().count();
    assert_eq!(count, 1, "nothing written under future schema");

    // Twin: a current-version file does not block the write.
    std::fs::write(
        dir.join("run-01CURRENT.json"),
        format!(r#"{{"capture_schema_version":{CAPTURE_SCHEMA_VERSION}}}"#),
    )
    .expect("plant current record");
    std::fs::remove_file(&future_path).expect("remove future record");
    let outcome = persist_capture(&state, &record, "claim-h1");
    assert!(
        matches!(outcome, CapturePersist::Written(_)),
        "current schema twin persists normally"
    );
}

#[cfg(unix)]
#[test]
fn h4_unwritable_dir_skips_without_error() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempdir("capture-h4");
    let state = root.join("state");
    let dir = state.join(CAPTURE_DIR_NAME);
    std::fs::create_dir_all(&dir).expect("capture dir");
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500))
        .expect("make capture dir read-only");

    let meta = meta();
    let finder = finder_outcome(Vec::new(), Vec::new());
    let record = assemble_capture(assembly(&meta, &finder, &[], &[], &[], &no_truncation()));
    let outcome = persist_capture(&state, &record, "claim-h1");
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))
        .expect("restore capture dir mode");
    assert!(
        matches!(outcome, CapturePersist::Skipped("capture_write_failed")),
        "unwritable capture dir skips fail-soft"
    );
}

/// Assembly identity (T1-lite): decisions recomputed from
/// capture-row fields reproduce the persisted fields —
/// capture is written from the same inputs the gate saw.
#[test]
fn identity_recomputation_from_capture_fields() {
    let mut rep = finding(
        "f_id",
        Severity::Blocking,
        Category::Correctness,
        85,
        "identity row",
        Some("src/a.rs"),
        Some(10),
        "core",
    );
    rep.evidence = vec![ev("src/a.rs", 10, "resolved snippet")];
    let capture = CandidateCapture {
        finding: rep.clone(),
        proposed_severity: Severity::Blocking,
        finder_confidence: 85,
        evidence_resolved: true,
        downgraded: false,
    };
    let cluster = Cluster {
        representative: rep.clone(),
        members: Vec::new(),
        static_tier: None,
    };
    let verified = outcome_verified(Verification::Confirmed, 90, "real defect", true);
    let decision = decision_for(
        PreGate::Verifiable,
        Severity::Blocking,
        85,
        Some(verified.half),
        true,
        1,
        Category::Correctness,
    );
    let meta = meta();
    let finder = finder_outcome(vec![capture], Vec::new());
    let record = assemble_capture(assembly(
        &meta,
        &finder,
        std::slice::from_ref(&cluster),
        std::slice::from_ref(&verified),
        std::slice::from_ref(&decision),
        &no_truncation(),
    ));
    let row = &record.clusters[0].representative;
    assert!(
        row.evidence_resolved,
        "capture joins the landed evidence flag"
    );
    assert_eq!(row.union_n, 1, "capture records the evidence union size");
    assert_eq!(
        row.finder_confidence, 85,
        "capture finder confidence from the capture join"
    );

    // Recompute the decision from capture fields only.
    let recomputed = decision_for(
        PreGate::Verifiable,
        row.effective_severity,
        row.finder_confidence,
        row.verifier.as_ref().map(|v| VerifierHalf::Outcome {
            verdict: v.verdict,
            confidence: v.confidence,
            category_agrees: v.category_agrees,
        }),
        row.evidence_resolved,
        row.union_n,
        Category::Correctness,
    );
    assert_eq!(
        recomputed.action, decision.action,
        "recomputed action matches"
    );
    assert_eq!(
        recomputed.persisted_severity, row.persisted_severity,
        "recomputed persisted severity matches capture"
    );
    assert_eq!(
        recomputed.persisted_confidence, row.persisted_confidence,
        "recomputed persisted confidence matches capture"
    );
    assert_eq!(
        recomputed.final_confidence, row.final_confidence,
        "recomputed final confidence matches capture"
    );
    assert_eq!(
        recomputed.gate_stratum, row.gate_stratum,
        "recomputed stratum matches capture"
    );
}

/// `span_read` threading: each row carries its
/// own cluster's `VerifiedCluster.span_read`, dropped rows
/// included, keyed by the same zip that pairs the row with
/// its source cluster (provenance checked via `finding_id`).
/// The static row mirrors the `no_verifier_row` shape and
/// records `NotAttempted`.
#[test]
fn span_read_threads_to_persisted_dropped_and_static_rows() {
    let kept = finding(
        "f_keep_sr",
        Severity::Blocking,
        Category::Correctness,
        90,
        "kept span row",
        Some("src/a.rs"),
        Some(10),
        "core",
    );
    let dropped = finding(
        "f_drop_sr",
        Severity::Warning,
        Category::Security,
        80,
        "dropped span row",
        Some("src/b.rs"),
        Some(10),
        "core",
    );
    let static_rep = finding(
        "f_static_sr",
        Severity::Warning,
        Category::Correctness,
        95,
        "static span row",
        Some("docs/guide.md"),
        Some(12),
        "static:core/merge-conflict-marker",
    );
    let clusters = vec![
        Cluster {
            representative: kept,
            members: Vec::new(),
            static_tier: None,
        },
        Cluster {
            representative: dropped,
            members: Vec::new(),
            static_tier: None,
        },
        Cluster {
            representative: static_rep,
            members: Vec::new(),
            static_tier: None,
        },
    ];
    let mut kept_verified = outcome_verified(Verification::Confirmed, 95, "real defect", true);
    kept_verified.span_read = SpanReadOutcome::Read;
    let mut dropped_verified = outcome_verified(Verification::Refuted, 95, "not a defect", true);
    dropped_verified.span_read = SpanReadOutcome::Failed(SpanReadFailure::SecretDenied);
    let static_verified = VerifiedCluster {
        half: VerifierHalf::Outcome {
            verdict: Verification::Uncertain,
            confidence: 0,
            category_agrees: true,
        },
        outcome: None,
        attempts: 0,
        sends: 0,
        usage: Vec::new(),
        model_reported: None,
        span_read: SpanReadOutcome::NotAttempted,
        effort: None,
    };
    let verified = vec![kept_verified, dropped_verified, static_verified];
    let decisions = vec![
        decision_for(
            PreGate::Verifiable,
            Severity::Blocking,
            90,
            Some(verified[0].half),
            true,
            1,
            Category::Correctness,
        ),
        decision_for(
            PreGate::Verifiable,
            Severity::Warning,
            80,
            Some(verified[1].half),
            true,
            1,
            Category::Security,
        ),
        decision_for(
            PreGate::StaticExempt,
            Severity::Warning,
            95,
            None,
            true,
            1,
            Category::Correctness,
        ),
    ];
    let expected: Vec<(&str, SpanReadOutcome)> = clusters
        .iter()
        .zip(verified.iter())
        .map(|(c, v)| (c.representative.id.as_str(), v.span_read))
        .collect();
    let meta = meta();
    let finder = finder_outcome(Vec::new(), Vec::new());
    let record = assemble_capture(assembly(
        &meta,
        &finder,
        &clusters,
        &verified,
        &decisions,
        &no_truncation(),
    ));
    assert_eq!(record.clusters.len(), 2, "kept + static rows persist");
    assert_eq!(record.dropped.len(), 1, "refuted row drops");
    let persisted_row = &record.clusters[0].representative;
    assert_eq!(
        persisted_row.finding_id, expected[0].0,
        "persisted row identity"
    );
    assert_eq!(
        persisted_row.span_read, expected[0].1,
        "persisted row carries its cluster span_read"
    );
    assert_eq!(
        record.dropped[0].finding_id, expected[1].0,
        "dropped row identity"
    );
    assert_eq!(
        record.dropped[0].span_read, expected[1].1,
        "dropped row carries its cluster span_read"
    );
    let static_row = &record.clusters[1].representative;
    assert_eq!(static_row.finding_id, expected[2].0, "static row identity");
    assert_eq!(
        static_row.span_read, expected[2].1,
        "static row carries NotAttempted from its verifier row"
    );
    assert_eq!(
        static_row.span_read,
        SpanReadOutcome::NotAttempted,
        "static rows never record a span failure"
    );
}

/// Wire byte shape: every
/// outcome and failure leg serialises snake_case externally
/// tagged, the record stamps literal schema version 4
/// (v2 span_read shape, v3 lane strata, v4 loop stats) and
/// no error message text rides along (legs only, never
/// `Display`).
#[test]
fn span_read_wire_byte_shape_and_schema_version_4() {
    let variants: Vec<(SpanReadOutcome, bool)> = vec![
        (SpanReadOutcome::Read, true),
        (SpanReadOutcome::Empty, true),
        (SpanReadOutcome::Partial, true),
        (SpanReadOutcome::NotAttempted, true),
        (SpanReadOutcome::Failed(SpanReadFailure::InvalidPath), false),
        (
            SpanReadOutcome::Failed(SpanReadFailure::SecretDenied),
            false,
        ),
        (
            SpanReadOutcome::Failed(SpanReadFailure::InvalidRange),
            false,
        ),
        (SpanReadOutcome::Failed(SpanReadFailure::BlobError), false),
    ];
    let mut clusters = Vec::new();
    let mut verified = Vec::new();
    let mut decisions = Vec::new();
    for (index, (outcome, is_outcome_row)) in variants.iter().enumerate() {
        let rep = finding(
            &format!("f_shape_{index}"),
            Severity::Blocking,
            Category::Correctness,
            90,
            "span shape row",
            Some("src/a.rs"),
            Some(10),
            "core",
        );
        clusters.push(Cluster {
            representative: rep,
            members: Vec::new(),
            static_tier: None,
        });
        let mut row = if *is_outcome_row {
            outcome_verified(Verification::Confirmed, 90, "span shape rationale", true)
        } else {
            error_verified(GateErrorClass::DecodeFailed, 2, 2)
        };
        row.span_read = *outcome;
        let half = row.half;
        verified.push(row);
        decisions.push(decision_for(
            PreGate::Verifiable,
            Severity::Blocking,
            90,
            Some(half),
            true,
            1,
            Category::Correctness,
        ));
    }
    let meta = meta();
    let finder = finder_outcome(Vec::new(), Vec::new());
    let record = assemble_capture(assembly(
        &meta,
        &finder,
        &clusters,
        &verified,
        &decisions,
        &no_truncation(),
    ));
    assert_eq!(record.clusters.len(), 8, "every shape row persists");
    let bytes = serde_json::to_string(&record).expect("serialize capture");
    let version_needle = format!("\"capture_schema_version\":{CAPTURE_SCHEMA_VERSION}");
    for needle in [
        r#""span_read":"read""#,
        r#""span_read":"empty""#,
        r#""span_read":"partial""#,
        r#""span_read":"not_attempted""#,
        r#"{"failed":"invalid_path"}"#,
        r#"{"failed":"secret_denied"}"#,
        r#"{"failed":"invalid_range"}"#,
        r#"{"failed":"blob_error"}"#,
        version_needle.as_str(),
    ] {
        assert!(bytes.contains(needle), "wire shape carries {needle}");
    }
    for banned in ["no such file at head", "rejected path", "git "] {
        assert!(
            !bytes.contains(banned),
            "error message text never rides capture: {banned}"
        );
    }
}

fn empty_record() -> caduceus::review::engine::capture::CaptureRecord {
    let meta = meta();
    let finder = finder_outcome(Vec::new(), Vec::new());
    assemble_capture(assembly(&meta, &finder, &[], &[], &[], &no_truncation()))
}

fn stamp_path(dir: &std::path::Path) -> std::path::PathBuf {
    dir.join(CAPTURE_SCHEMA_FILE_NAME)
}

fn assert_stamp_is_current(dir: &std::path::Path) {
    let content = std::fs::read_to_string(stamp_path(dir)).expect("stamp readable");
    assert_eq!(
        content,
        CAPTURE_SCHEMA_VERSION.to_string(),
        "stamp content is the symbolic current version"
    );
    assert!(
        !content.is_empty() && content.bytes().all(|b| b.is_ascii_digit()),
        "stamp content matches ^[0-9]+$: {content:?}"
    );
}

/// SCHEMA stamp machine: future stamp skips
/// even with unparseable run files; absent+future refuses
/// without creating a stamp; absent+clean stamps current;
/// older stamp upserts to current on a clean scan;
/// malformed stamp falls back to scanning.
#[test]
fn schema_stamp_machine_cells() {
    // Pin 5: stamp "99" ⇒ skip, unparseable run files present.
    {
        let root = tempdir("capture-stamp5");
        let state = root.join("state");
        let dir = state.join(CAPTURE_DIR_NAME);
        std::fs::create_dir_all(&dir).expect("capture dir");
        std::fs::write(stamp_path(&dir), "99").expect("seed future stamp");
        std::fs::write(dir.join("run-GARBAGE.json"), b"not json").expect("plant garbage");
        let outcome = persist_capture(&state, &empty_record(), "claim-empty");
        assert!(
            matches!(outcome, CapturePersist::Skipped("future_capture_schema")),
            "future stamp refuses without scanning"
        );
        assert_eq!(
            std::fs::read_to_string(stamp_path(&dir)).expect("stamp intact"),
            "99",
            "future stamp untouched"
        );
    }

    // Pin 6: absent stamp + future run file ⇒ skip, no stamp created.
    {
        let root = tempdir("capture-stamp6");
        let state = root.join("state");
        let dir = state.join(CAPTURE_DIR_NAME);
        std::fs::create_dir_all(&dir).expect("capture dir");
        std::fs::write(
            dir.join("run-01FUTURE.json"),
            br#"{"capture_schema_version":99}"#,
        )
        .expect("plant future record");
        let outcome = persist_capture(&state, &empty_record(), "claim-empty");
        assert!(
            matches!(outcome, CapturePersist::Skipped("future_capture_schema")),
            "scan fallback finds the future record"
        );
        assert!(
            !stamp_path(&dir).exists(),
            "no stamp created on a future-found refusal"
        );
    }

    // Pin 7: absent stamp + clean ⇒ Written, stamp == current.
    {
        let root = tempdir("capture-stamp7");
        let state = root.join("state");
        let dir = state.join(CAPTURE_DIR_NAME);
        std::fs::create_dir_all(&dir).expect("capture dir");
        let outcome = persist_capture(&state, &empty_record(), "claim-empty");
        assert!(
            matches!(outcome, CapturePersist::Written(_)),
            "clean dir persists"
        );
        assert_stamp_is_current(&dir);
    }

    // Pin 8: stamp "0" + clean ⇒ Written, stamp rewritten (upsert).
    {
        let root = tempdir("capture-stamp8");
        let state = root.join("state");
        let dir = state.join(CAPTURE_DIR_NAME);
        std::fs::create_dir_all(&dir).expect("capture dir");
        std::fs::write(stamp_path(&dir), "0").expect("seed older stamp");
        let outcome = persist_capture(&state, &empty_record(), "claim-empty");
        assert!(
            matches!(outcome, CapturePersist::Written(_)),
            "older stamp scans clean and persists"
        );
        assert_stamp_is_current(&dir);
    }

    // Pin 9a: malformed stamp + clean ⇒ scan fallback, Written.
    {
        let root = tempdir("capture-stamp9");
        let state = root.join("state");
        let dir = state.join(CAPTURE_DIR_NAME);
        std::fs::create_dir_all(&dir).expect("capture dir");
        std::fs::write(stamp_path(&dir), "not-a-version").expect("seed malformed stamp");
        let outcome = persist_capture(&state, &empty_record(), "claim-empty");
        assert!(
            matches!(outcome, CapturePersist::Written(_)),
            "malformed stamp falls back to a clean scan"
        );
        assert_stamp_is_current(&dir);
    }

    // Pin 9b: malformed stamp + future record ⇒ scan runs and refuses,
    // stamp left untouched.
    {
        let root = tempdir("capture-stamp9b");
        let state = root.join("state");
        let dir = state.join(CAPTURE_DIR_NAME);
        std::fs::create_dir_all(&dir).expect("capture dir");
        std::fs::write(stamp_path(&dir), "not-a-version").expect("seed malformed stamp");
        std::fs::write(
            dir.join("run-01FUTURE.json"),
            br#"{"capture_schema_version":99}"#,
        )
        .expect("plant future record");
        let outcome = persist_capture(&state, &empty_record(), "claim-empty");
        assert!(
            matches!(outcome, CapturePersist::Skipped("future_capture_schema")),
            "malformed stamp still scans and refuses"
        );
        assert_eq!(
            std::fs::read_to_string(stamp_path(&dir)).expect("stamp intact"),
            "not-a-version",
            "no upsert on a future-found refusal"
        );
    }
}

/// Self-heal: a record stamped below the current
/// writer (schema 0, no `finder_lane_loop_stats` key) under
/// stamp "0" — the clean scan persists and upserts the stamp
/// to current; the historical row stays untouched generic JSON
/// for the sweep. (A record stamped above current is refused
/// instead — see `future_schema_dir_refuses_persist`.)
#[test]
fn v0_record_in_dir_self_heals_under_v1_writer() {
    let root = tempdir("capture-v0-selfheal");
    let state = root.join("state");
    let dir = state.join(CAPTURE_DIR_NAME);
    std::fs::create_dir_all(&dir).expect("capture dir");
    std::fs::write(stamp_path(&dir), "0").expect("seed v0 stamp");
    let v0 = br#"{"capture_schema_version":0,"run_id":"01V0ROW","finder_lane_usage_responses":[]}"#;
    std::fs::write(dir.join("run-01V0ROW.json"), v0).expect("plant v0 record");
    let outcome = persist_capture(&state, &empty_record(), "claim-empty");
    assert!(
        matches!(outcome, CapturePersist::Written(_)),
        "v0 dir persists under the v1 writer"
    );
    assert_stamp_is_current(&dir);
    let kept = std::fs::read(dir.join("run-01V0ROW.json")).expect("v0 row kept");
    assert_eq!(kept, v0, "historical v0 row untouched");
}

/// The serialised stats row carries
/// exactly the counts/enums key set — `lane` is the only
/// string field, so no args/pattern/pair-key/result text can
/// ride the stats surface.
#[test]
fn v12_loop_stats_serialise_counts_only_keys() {
    let row = CaptureLaneLoopStats::from_tap(
        "core/correctness",
        &caduceus::review::engine::finder::FinderLoopStats {
            pool_nudge_fired: true,
            ..caduceus::review::engine::finder::FinderLoopStats::default()
        },
    );
    assert!(row.pool_nudge_fired, "from_tap copies the pool nudge flag");
    let value = serde_json::to_value(&row).expect("serialise row");
    let object = value.as_object().expect("stats row object");
    let keys: Vec<&str> = object.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        vec![
            "break_reason",
            "cache_read_tokens",
            "coverage_token_nudge_35_fired",
            "coverage_token_nudge_65_fired",
            "diet_excuses_taken",
            "evidence_keys_distinct",
            "examined_priority_count",
            "executed_calls",
            "final_pass_completion_tokens",
            "final_pass_ran",
            "finder_tokens",
            "first_repeat_round",
            "first_strike_round",
            "input_leg_tokens",
            "lane",
            "max_pair_occurrences",
            "paths_read_distinct",
            "pool_nudge_fired",
            "repeat_events_total",
            "repeat_pairs_distinct",
            "results_empty_or_error",
            "results_truncated",
            "rounds_run",
            "saturation_guard_fired",
            "searches_with_hits_distinct",
            "stall_nudge_fired",
            "stall_nudge_outcome",
            "strikes_earned_total",
            "stubbed_calls",
            "token_nudge_50_fired",
            "token_nudge_80_fired",
        ],
        "stats wire keys are the pinned counts/enums set"
    );
    assert_eq!(value["break_reason"], "clean", "default break reason");
    assert_eq!(
        value["stall_nudge_outcome"], "not_fired",
        "default nudge outcome"
    );
    assert_eq!(
        value["first_repeat_round"],
        serde_json::Value::Null,
        "absent rounds serialise null, never a fabricated zero"
    );
    // The v7 bump exists for this wire value: pin the literal.
    let stagnation = CaptureLaneLoopStats::from_tap(
        "core/correctness",
        &caduceus::review::engine::finder::FinderLoopStats {
            break_reason: caduceus::review::engine::finder::LoopBreakReason::NoProgressStagnation,
            ..caduceus::review::engine::finder::FinderLoopStats::default()
        },
    );
    let stagnation_text = serde_json::to_string(&stagnation).expect("serialise stagnation row");
    assert!(
        stagnation_text.contains("\"break_reason\":\"no_progress_stagnation\""),
        "stagnation break reason serialises snake_case: {stagnation_text}"
    );
    // The v10 bump exists for this wire value: pin the literal.
    let pool_row = CaptureLaneLoopStats::from_tap(
        "core/correctness",
        &caduceus::review::engine::finder::FinderLoopStats {
            break_reason: caduceus::review::engine::finder::LoopBreakReason::Pool,
            ..caduceus::review::engine::finder::FinderLoopStats::default()
        },
    );
    let pool_text = serde_json::to_string(&pool_row).expect("serialise pool row");
    assert!(
        pool_text.contains("\"break_reason\":\"pool\""),
        "pool break reason serialises snake_case: {pool_text}"
    );
}

/// A planted symlink at the stamp path is
/// never followed: the read treats it as absent and the
/// upsert's atomic rename replaces the link itself, leaving
/// the link target byte-identical.
#[cfg(unix)]
#[test]
fn schema_stamp_symlink_is_replaced_never_followed() {
    let root = tempdir("capture-stamp-link");
    let state = root.join("state");
    let dir = state.join(CAPTURE_DIR_NAME);
    std::fs::create_dir_all(&dir).expect("capture dir");
    let victim = root.join("victim.txt");
    std::fs::write(&victim, "99").expect("plant victim");
    std::os::unix::fs::symlink(&victim, stamp_path(&dir)).expect("plant stamp symlink");

    let outcome = persist_capture(&state, &empty_record(), "claim-empty");
    assert!(
        matches!(outcome, CapturePersist::Written(_)),
        "symlink stamp treated as absent; clean scan persists"
    );
    assert_eq!(
        std::fs::read(&victim).expect("victim intact"),
        b"99",
        "symlink target never written through"
    );
    let metadata = std::fs::symlink_metadata(stamp_path(&dir)).expect("stamp metadata");
    assert!(
        !metadata.file_type().is_symlink(),
        "stamp path is a regular file after the upsert rename"
    );
    assert_stamp_is_current(&dir);
}

/// A non-regular stamp (FIFO) is never opened for
/// the read: the metadata guard requires a regular file,
/// so the FIFO stamp is treated as absent — clean scan,
/// persist proceeds, and the upsert rename replaces the
/// FIFO path itself. Regression pin: the guard once
/// rejected only symlinks, so `read_to_string` on a FIFO
/// stamp blocked the persist in `open`.
#[cfg(unix)]
#[test]
fn schema_stamp_fifo_is_scan_fallback_never_opened() {
    let root = tempdir("capture-stamp-fifo");
    let state = root.join("state");
    let dir = state.join(CAPTURE_DIR_NAME);
    std::fs::create_dir_all(&dir).expect("capture dir");
    let status = std::process::Command::new("mkfifo")
        .arg(stamp_path(&dir))
        .status()
        .expect("mkfifo runs");
    assert!(status.success(), "fifo stamp planted");

    let outcome = persist_capture(&state, &empty_record(), "claim-empty");
    assert!(
        matches!(outcome, CapturePersist::Written(_)),
        "fifo stamp treated as absent; clean scan persists"
    );
    assert_stamp_is_current(&dir);
}

/// Dir-reason split: an uncreatable capture dir
/// (read-only parent) reports `capture_dir_unavailable` —
/// the create branch only; serialize/write failures stay
/// `capture_write_failed` (H4) and symlink/not-dir stays
/// `capture_dir_refused` (H1).
#[cfg(unix)]
#[test]
fn uncreatable_capture_dir_is_unavailable() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempdir("capture-dir-unavailable");
    let state = root.join("state");
    std::fs::create_dir_all(&state).expect("state dir");
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o500))
        .expect("make parent read-only");

    let outcome = persist_capture(&state, &empty_record(), "claim-empty");
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700))
        .expect("restore parent mode");
    assert!(
        matches!(outcome, CapturePersist::Skipped("capture_dir_unavailable")),
        "create-branch failure is the unavailable reason"
    );
    assert!(
        !state.join(CAPTURE_DIR_NAME).exists(),
        "nothing created under a read-only parent"
    );
}

/// Effort × span_read cross-matrix: distinct
/// effort **and** distinct `span_read` outcomes per row,
/// paired by finding id through the assembly zip, so row
/// *i* cannot inherit cluster *i−1*'s effort or span
/// outcome. Success and sent-error rows record `"high"`;
/// zero-send error/budget rows and the static row record
/// `None`.
#[test]
fn verifier_effort_matrix_threads_per_row() {
    let cases: Vec<(&str, &str, Option<&'static str>, bool, SpanReadOutcome)> = vec![
        // (id, source, expected effort, is_static, span outcome)
        (
            "f_effort_ok",
            "core",
            Some("high"),
            false,
            SpanReadOutcome::Read,
        ),
        (
            "f_effort_err_sent",
            "core",
            Some("high"),
            false,
            SpanReadOutcome::Empty,
        ),
        (
            "f_effort_err_zero",
            "core",
            None,
            false,
            SpanReadOutcome::Partial,
        ),
        (
            "f_effort_budget",
            "core",
            None,
            false,
            SpanReadOutcome::Failed(SpanReadFailure::SecretDenied),
        ),
        (
            "f_effort_static",
            "static:core/cloud-credential",
            None,
            true,
            SpanReadOutcome::NotAttempted,
        ),
        (
            "f_effort_ok2",
            "core",
            Some("high"),
            false,
            SpanReadOutcome::Failed(SpanReadFailure::BlobError),
        ),
    ];
    let mut clusters = Vec::new();
    let mut verified = Vec::new();
    let mut decisions = Vec::new();
    for (id, source, _expected, is_static, span_outcome) in &cases {
        let rep = finding(
            id,
            Severity::Blocking,
            Category::Correctness,
            90,
            "effort row",
            Some("src/a.rs"),
            Some(10),
            source,
        );
        clusters.push(Cluster {
            representative: rep,
            members: Vec::new(),
            static_tier: None,
        });
        let (mut row, pre) = if *is_static {
            (
                error_verified(GateErrorClass::BudgetExhausted, 0, 0),
                PreGate::StaticExempt,
            )
        } else {
            match *id {
                "f_effort_ok" | "f_effort_ok2" => (
                    outcome_verified(Verification::Confirmed, 90, "effort rationale", true),
                    PreGate::Verifiable,
                ),
                "f_effort_err_sent" => (
                    error_verified(GateErrorClass::DecodeFailed, 2, 2),
                    PreGate::Verifiable,
                ),
                "f_effort_err_zero" => (
                    error_verified(GateErrorClass::TransportTransient, 0, 0),
                    PreGate::Verifiable,
                ),
                _ => (
                    error_verified(GateErrorClass::BudgetExhausted, 0, 0),
                    PreGate::Verifiable,
                ),
            }
        };
        row.span_read = *span_outcome;
        let half = row.half;
        verified.push(row);
        decisions.push(decision_for(
            pre,
            Severity::Blocking,
            90,
            if *is_static { None } else { Some(half) },
            true,
            1,
            Category::Correctness,
        ));
    }
    let meta = meta();
    let finder = finder_outcome(Vec::new(), Vec::new());
    let record = assemble_capture(assembly(
        &meta,
        &finder,
        &clusters,
        &verified,
        &decisions,
        &no_truncation(),
    ));
    let expected: Vec<(&str, Option<&'static str>, SpanReadOutcome)> = cases
        .iter()
        .map(|(id, _source, expected, _is_static, outcome)| (*id, *expected, *outcome))
        .collect();
    let mut by_id: std::collections::BTreeMap<&str, Option<String>> =
        std::collections::BTreeMap::new();
    let mut by_span: std::collections::BTreeMap<&str, SpanReadOutcome> =
        std::collections::BTreeMap::new();
    for cluster in &record.clusters {
        by_id.insert(
            cluster.representative.finding_id.as_str(),
            cluster.representative.verifier_effort.clone(),
        );
        by_span.insert(
            cluster.representative.finding_id.as_str(),
            cluster.representative.span_read,
        );
    }
    for cluster in &record.dropped {
        by_id.insert(cluster.finding_id.as_str(), cluster.verifier_effort.clone());
        by_span.insert(cluster.finding_id.as_str(), cluster.span_read);
    }
    assert_eq!(by_id.len(), cases.len(), "every matrix row recorded once");
    assert_eq!(
        by_span.len(),
        cases.len(),
        "every matrix row span recorded once"
    );
    for (id, expected_effort, expected_span) in expected {
        assert_eq!(
            by_id.get(id).map(|value| value.as_deref()),
            Some(expected_effort),
            "row {id} carries its own constructor's effort"
        );
        assert_eq!(
            by_span.get(id),
            Some(&expected_span),
            "row {id} carries its own cluster's span_read outcome"
        );
    }
    let bytes = serde_json::to_string(&record).expect("serialize capture");
    assert!(
        !bytes.contains("High") && !bytes.contains("ReasoningEffort"),
        "no CamelCase enum text in serialised capture"
    );
    assert!(
        bytes.contains(r#""verifier_effort":"high""#),
        "sent rows serialise the lowercase wire name"
    );
}

/// `union_n` sameness: a heavy cluster over
/// the evidence cap records the capped count identically
/// in the row, the cluster field, and the gate input built
/// from the same expression. Nothing about the quantity
/// changes.
#[test]
fn union_n_records_capped_count_everywhere() {
    let mut rep = finding(
        "f_heavy_rep",
        Severity::Blocking,
        Category::Correctness,
        90,
        "heavy rep",
        Some("src/a.rs"),
        Some(10),
        "core",
    );
    rep.evidence = vec![
        ev("src/a.rs", 10, "rep evidence one"),
        ev("src/a.rs", 11, "rep evidence two"),
        ev("src/a.rs", 12, "rep evidence three"),
    ];
    let mut member = finding(
        "f_heavy_member",
        Severity::Blocking,
        Category::Correctness,
        85,
        "heavy member",
        Some("src/a.rs"),
        Some(12),
        "core",
    );
    member.evidence = vec![
        ev("src/a.rs", 13, "member evidence four"),
        ev("src/a.rs", 14, "member evidence five"),
        ev("src/a.rs", 15, "member evidence six"),
    ];
    let out = dedupe_findings(vec![member, rep]);
    assert_eq!(out.clusters.len(), 1, "same-window findings cluster");
    let cluster = &out.clusters[0];
    assert_eq!(
        cluster.representative.evidence.len(),
        4,
        "dedupe caps the union at the evidence cap"
    );
    let verified = outcome_verified(Verification::Confirmed, 90, "heavy rationale", true);
    // The wiring gate input is built with this same expression.
    let decision = decision_for(
        PreGate::Verifiable,
        Severity::Blocking,
        90,
        Some(verified.half),
        true,
        cluster.representative.evidence.len(),
        Category::Correctness,
    );
    let meta = meta();
    let finder = finder_outcome(Vec::new(), Vec::new());
    let record = assemble_capture(assembly(
        &meta,
        &finder,
        &out.clusters,
        std::slice::from_ref(&verified),
        std::slice::from_ref(&decision),
        &no_truncation(),
    ));
    assert_eq!(record.clusters.len(), 1, "heavy row persists");
    let row = &record.clusters[0].representative;
    assert_eq!(row.union_n, 4, "row records the capped count");
    assert_eq!(
        record.clusters[0].evidence_union_n, 4,
        "cluster field records the same capped count"
    );
    assert_eq!(
        row.union_n, record.clusters[0].evidence_union_n,
        "both capture fields agree"
    );
}

/// O6 · Ok-path lane strata: per-lane usage splits on the
/// record concatenate to the whole-run finder usage, the
/// lane-failure echo copies the wire records verbatim, and
/// the serialised schema integer is the bumped constant.
#[test]
fn o6_ok_capture_carries_lane_strata_and_echo_verbatim() {
    let mut meta = meta();
    meta.lane_failures = vec![caduceus::review::LaneFailureRecord {
        lane: "security".to_string(),
        class: "infrastructure".to_string(),
        message: "lane security failed".to_string(),
    }];
    let finder = FinderOutcome {
        captures: Vec::new(),
        drops: Vec::new(),
        usage_responses: vec![usage(10), usage(20), None],
        model_used: "finder-model".to_string(),
        tool_calls: 0,
        degraded: None,
        suspect_decode_failures: 0,
        loop_stats: None,
    };
    let lane_usage = vec![
        CaptureLaneUsage {
            lane: "correctness".to_string(),
            model_used: "finder-model".to_string(),
            usage_responses: vec![usage(10)],
        },
        CaptureLaneUsage {
            lane: "performance".to_string(),
            model_used: "finder-model".to_string(),
            usage_responses: vec![usage(20), None],
        },
    ];
    let lane_skips = vec![CaptureLaneSkip {
        lane: "security".to_string(),
        reason: "skipped_deadline".to_string(),
    }];
    // One stats row per usage split, same lane order
    // (the skipped lane has neither split nor stats row).
    let lane_loop_stats = vec![
        CaptureLaneLoopStats::from_tap(
            "core/correctness",
            &caduceus::review::engine::finder::FinderLoopStats {
                rounds_run: 4,
                executed_calls: 3,
                break_reason: caduceus::review::engine::finder::LoopBreakReason::Clean,
                ..caduceus::review::engine::finder::FinderLoopStats::default()
            },
        ),
        CaptureLaneLoopStats::from_tap(
            "core/performance",
            &caduceus::review::engine::finder::FinderLoopStats {
                rounds_run: 6,
                executed_calls: 9,
                break_reason: caduceus::review::engine::finder::LoopBreakReason::NoProgressStrikes,
                stall_nudge_fired: true,
                stall_nudge_outcome:
                    caduceus::review::engine::finder::StallNudgeOutcome::RepeatedAgain,
                ..caduceus::review::engine::finder::FinderLoopStats::default()
            },
        ),
    ];
    let truncated = no_truncation();
    let record = assemble_capture(CaptureAssembly {
        run_id: ulid::Ulid::generate().to_string(),
        meta_stamp: &meta,
        degraded: false,
        degraded_reason: None,
        finder_outcome: &finder,
        clusters: &[],
        verified: &[],
        decisions: &[],
        truncated: &truncated,
        suspect_decode_failures: 0,
        secret: None,
        lane_usage: &lane_usage,
        lane_failures: &meta.lane_failures,
        lane_skips: &lane_skips,
        lane_loop_stats: &lane_loop_stats,
        review_token_ceiling: 0,
        bucket_token_wall: 0,
        synth_outcome: None,
        synth_attempts: 0,
        ceiling_pre_gate: false,
        review_usd_ceiling_micro: 0,
        pooled_judged_micro_usd: 0,
        usd_unavailable_n: 0,
        prep_facts: CapturePrepFacts::default(),
        leg_weight_stage: String::new(),
        leg_weight_stamp: caduceus::review::engine::capture::LegWeightStamp::default(),
        synth_usage_responses: Vec::new(),
        budget_preset: String::new(),
        pull_request: 0,
        head_sha: String::new(),
        merge_base_sha: String::new(),
        prep_timings: None,
        verifier_ms: None,
        synth_ms: None,
        route_class: String::new(),
        repository: String::new(),
        config_posture_sha256: String::new(),
        gate_signal: None,
        coverage: None,
    });
    let concat: Vec<Option<TokenUsage>> = record
        .finder_lane_usage_responses
        .iter()
        .flat_map(|entry| entry.usage_responses.iter().cloned())
        .collect();
    assert_eq!(
        concat, record.finder_usage_responses,
        "lane splits concatenate to the whole-run finder usage"
    );
    assert_eq!(
        record.finder_lane_usage_responses.len(),
        2,
        "one usage entry per contributing lane"
    );
    assert_eq!(
        record.lane_failures, meta.lane_failures,
        "lane failure echo copies the wire records verbatim"
    );
    assert_eq!(
        record.lane_skips.len(),
        1,
        "skip strata recorded beside the echo"
    );
    assert_eq!(
        record.lane_skips[0].reason, "skipped_deadline",
        "skip reason is the pinned lane-skip string"
    );
    assert_eq!(
        record.capture_schema_version, CAPTURE_SCHEMA_VERSION,
        "record stamps the schema constant symbolically"
    );
    assert_eq!(
        record.finder_lane_loop_stats.len(),
        record.finder_lane_usage_responses.len(),
        "loop stats align 1:1 with usage splits"
    );
    assert_eq!(
        record.finder_lane_loop_stats[1].lane, "core/performance",
        "stats rows carry the lane-order join key"
    );
    assert_eq!(
        record.finder_lane_loop_stats[1].executed_calls, 9,
        "stats counters copy verbatim"
    );
    let bytes = serde_json::to_vec(&record).expect("serialise record");
    let text = String::from_utf8(bytes).expect("utf8 record");
    assert!(
        text.contains(&format!(
            "\"capture_schema_version\":{CAPTURE_SCHEMA_VERSION}"
        )),
        "serialised schema integer is the current bump"
    );
    assert!(
        text.contains("\"break_reason\":\"no_progress_strikes\""),
        "break reason serialises snake_case"
    );
    assert!(
        text.contains("\"stall_nudge_outcome\":\"repeated_again\""),
        "nudge outcome serialises snake_case"
    );
}

/// O6 · A NoPublish Debug/Display rendering never leaks
/// record content: the failure record message rides inside
/// the carried capture, and neither surface may show it.
#[test]
fn o6_no_publish_rendering_never_shows_record_content() {
    const CANARY: &str = "sk-canary-record-marker-0000";
    let lane_failures = vec![caduceus::review::LaneFailureRecord {
        lane: "security".to_string(),
        class: "infrastructure".to_string(),
        message: CANARY.to_string(),
    }];
    let truncated = no_truncation();
    let record = {
        let meta = meta();
        let finder = finder_outcome(Vec::new(), Vec::new());
        let mut input = assembly(&meta, &finder, &[], &[], &[], &truncated);
        input.lane_usage = &[];
        input.lane_skips = &[];
        input.lane_failures = &lane_failures;
        input.lane_loop_stats = &[];
        input.suspect_decode_failures = 0;
        input.secret = None;
        input.review_token_ceiling = 0;
        input.bucket_token_wall = 0;
        input.review_usd_ceiling_micro = 0;
        input.pooled_judged_micro_usd = 0;
        input.leg_weight_stage = String::new();
        input.leg_weight_stamp = caduceus::review::engine::capture::LegWeightStamp::default();
        input.prep_timings = None;
        input.route_class = String::new();
        assemble_capture(input)
    };
    let err = caduceus::CaduceusError::NoPublish {
        capture: Some(Box::new(record)),
        source: Box::new(caduceus::CaduceusError::Other("boom".to_string())),
    };
    let debug = format!("{err:?}");
    assert!(
        !debug.contains(CANARY),
        "Debug rendering omits record content"
    );
    let display = err.to_string();
    assert!(
        !display.contains(CANARY),
        "Display rendering omits record content"
    );
}

/// Caduceus auto-review gen-1 follow-up: the lane-failure echo rides the
/// same egress-secret scrub as every other free-text field —
/// a message embedding the configured secret never lands in
/// the persisted record.
#[test]
fn o6_lane_failure_message_scrubs_configured_secret() {
    const SECRET: &str = "sk-secret-echo-marker-1111";
    let lane_failures = vec![caduceus::review::LaneFailureRecord {
        lane: "security".to_string(),
        class: "infrastructure".to_string(),
        message: format!("provider refused key {SECRET} at gateway"),
    }];
    let truncated = no_truncation();
    let record = {
        let meta = meta();
        let finder = finder_outcome(Vec::new(), Vec::new());
        let mut input = assembly(&meta, &finder, &[], &[], &[], &truncated);
        input.lane_usage = &[];
        input.lane_skips = &[];
        input.lane_failures = &lane_failures;
        input.lane_loop_stats = &[];
        input.suspect_decode_failures = 0;
        input.secret = Some(SECRET);
        input.review_token_ceiling = 0;
        input.bucket_token_wall = 0;
        input.review_usd_ceiling_micro = 0;
        input.pooled_judged_micro_usd = 0;
        input.leg_weight_stage = String::new();
        input.leg_weight_stamp = caduceus::review::engine::capture::LegWeightStamp::default();
        input.prep_timings = None;
        input.route_class = String::new();
        assemble_capture(input)
    };
    assert_eq!(record.lane_failures.len(), 1, "echo row survives scrub");
    assert!(
        !record.lane_failures[0].message.contains(SECRET),
        "configured secret scrubbed from the echoed message"
    );
    assert_eq!(record.lane_failures[0].lane, "security");
    assert_eq!(record.lane_failures[0].class, "infrastructure");
}

/// O6 · Assembled records persist through the same fail-soft
/// store, and a future-schema directory refuses them too.
#[test]
fn o6_record_persists_and_future_dir_refuses() {
    let root = tempdir("capture-o6-partial");
    let state = root.join("state");
    std::fs::create_dir_all(&state).expect("state dir");
    let truncated = no_truncation();
    let record = {
        let meta = meta();
        let finder = finder_outcome(Vec::new(), Vec::new());
        let mut input = assembly(&meta, &finder, &[], &[], &[], &truncated);
        input.lane_usage = &[];
        input.lane_skips = &[];
        input.lane_failures = &[];
        input.lane_loop_stats = &[];
        input.suspect_decode_failures = 0;
        input.secret = None;
        input.review_token_ceiling = 0;
        input.bucket_token_wall = 0;
        input.review_usd_ceiling_micro = 0;
        input.pooled_judged_micro_usd = 0;
        input.leg_weight_stage = String::new();
        input.leg_weight_stamp = caduceus::review::engine::capture::LegWeightStamp::default();
        input.prep_timings = None;
        input.route_class = String::new();
        assemble_capture(input)
    };
    let outcome = persist_capture(&state, &record, "claim-h1");
    let path = match outcome {
        CapturePersist::Written(path) => path,
        CapturePersist::Skipped(_) => panic!("record persist skipped"),
    };
    let bytes = std::fs::read(&path).expect("read assembled record");
    let text = String::from_utf8(bytes).expect("utf8 assembled record");
    assert!(
        text.contains(&format!(
            "\"capture_schema_version\":{CAPTURE_SCHEMA_VERSION}"
        )),
        "persisted record carries the bumped schema integer"
    );

    let state2 = root.join("state2");
    let dir2 = state2.join(CAPTURE_DIR_NAME);
    std::fs::create_dir_all(&dir2).expect("capture dir");
    std::fs::write(
        dir2.join("run-01FUTURE.json"),
        br#"{"capture_schema_version":99}"#,
    )
    .expect("plant future record");
    let outcome = persist_capture(&state2, &record, "claim-h1");
    assert!(
        matches!(outcome, CapturePersist::Skipped("future_capture_schema")),
        "future schema refuses the record persist"
    );
}

/// L4-S1 visibility: per-lane finder tokens tile from the
/// aligned usage rows, the pooled total sums them, the
/// dominant lane is the argmax, and the resolved ceiling /
/// bucket wall echo verbatim. Visibility only — no assembly
/// input here enforces anything.
#[test]
fn pooled_finder_attribution_from_lane_rows() {
    let meta = meta();
    let finder = finder_outcome(Vec::new(), Vec::new());
    let lane_usage = vec![
        CaptureLaneUsage {
            lane: "correctness".to_string(),
            model_used: "finder-model".to_string(),
            usage_responses: vec![usage(10)],
        },
        CaptureLaneUsage {
            lane: "security".to_string(),
            model_used: "finder-model".to_string(),
            usage_responses: vec![
                Some(TokenUsage {
                    prompt_tokens: Some(30),
                    completion_tokens: Some(20),
                    total_tokens: None,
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
                None,
            ],
        },
        CaptureLaneUsage {
            lane: "performance".to_string(),
            model_used: "finder-model".to_string(),
            usage_responses: vec![usage(20)],
        },
    ];
    let lane_loop_stats: Vec<CaptureLaneLoopStats> = ["correctness", "security", "performance"]
        .iter()
        .map(|lane| {
            CaptureLaneLoopStats::from_tap(
                lane,
                &caduceus::review::engine::finder::FinderLoopStats::default(),
            )
        })
        .collect();
    let truncated = no_truncation();
    let record = assemble_capture(CaptureAssembly {
        run_id: ulid::Ulid::generate().to_string(),
        meta_stamp: &meta,
        degraded: true,
        degraded_reason: Some("verifier gate incomplete: usd_ceiling_pre_gate".to_string()),
        finder_outcome: &finder,
        clusters: &[],
        verified: &[],
        decisions: &[],
        truncated: &truncated,
        suspect_decode_failures: 0,
        secret: None,
        lane_usage: &lane_usage,
        lane_failures: &[],
        lane_skips: &[],
        lane_loop_stats: &lane_loop_stats,
        review_token_ceiling: 6_000_000,
        bucket_token_wall: 3_100_000,
        synth_outcome: Some("synth_final".to_string()),
        synth_attempts: 2,
        ceiling_pre_gate: true,
        review_usd_ceiling_micro: 750_000,
        pooled_judged_micro_usd: 301_200,
        usd_unavailable_n: 0,
        prep_facts: CapturePrepFacts::default(),
        leg_weight_stage: String::new(),
        leg_weight_stamp: caduceus::review::engine::capture::LegWeightStamp::default(),
        synth_usage_responses: Vec::new(),
        budget_preset: String::new(),
        pull_request: 0,
        head_sha: String::new(),
        merge_base_sha: String::new(),
        prep_timings: None,
        verifier_ms: None,
        synth_ms: None,
        route_class: String::new(),
        repository: String::new(),
        config_posture_sha256: String::new(),
        gate_signal: None,
        coverage: None,
    });
    assert_eq!(
        record.capture_schema_version, CAPTURE_SCHEMA_VERSION,
        "current schema stamps the pooled-attribution, synth-outcome, USD echo, pool-nudge, pool-break, leg-weight-stamp, prep-facts, T5 telemetry, #682 stage-leg and H0-ECHO timing/retry echo shape"
    );
    assert_eq!(
        record.pooled_finder_tokens, 90,
        "pooled sums countable lane tokens (15 + 50 + 25)"
    );
    assert_eq!(
        record.dominant_finder_lane.as_deref(),
        Some("security"),
        "dominant lane is the argmax"
    );
    let per_lane: Vec<u64> = record
        .finder_lane_loop_stats
        .iter()
        .map(|row| row.finder_tokens)
        .collect();
    assert_eq!(
        per_lane,
        vec![15, 50, 25],
        "per-lane tokens tile from aligned usage rows"
    );
    assert_eq!(record.review_token_ceiling, 6_000_000);
    assert_eq!(record.bucket_token_wall, 3_100_000);
    assert!(record.degraded, "v8 test run reads degraded");
    assert_eq!(
        record.degraded_reason.as_deref(),
        Some("verifier gate incomplete: usd_ceiling_pre_gate"),
        "v8 echoes the scrubbed degraded-driver reason (CP4 P2)"
    );
    assert_eq!(
        record.review_run_id, "",
        "assembled records carry no claim stamp until persist (GT2)"
    );
    assert_eq!(
        record.synth_outcome.as_deref(),
        Some("synth_final"),
        "v7 echoes the synth outcome string"
    );
    assert_eq!(
        record.synth_attempts, 2,
        "v7 echoes the synth attempt count"
    );
    assert!(
        record.ceiling_pre_gate,
        "v7 echoes the pre-gate ceiling flag"
    );
    assert_eq!(
        record.review_usd_ceiling_micro, 750_000,
        "v7 echoes the configured USD ceiling (micro, 0 = unset)"
    );
    assert_eq!(
        record.pooled_judged_micro_usd, 301_200,
        "v7 echoes pooled judged USD spend (visibility only)"
    );
    let json = serde_json::to_string(&record).expect("record serialises");
    for key in [
        "\"synth_outcome\":\"synth_final\"",
        "\"synth_attempts\":2",
        "\"ceiling_pre_gate\":true",
        "\"review_usd_ceiling_micro\":750000",
        "\"pooled_judged_micro_usd\":301200",
        "\"degraded_reason\":\"verifier gate incomplete: usd_ceiling_pre_gate\"",
    ] {
        assert!(json.contains(key), "capture JSON carries {key}");
    }
}

#[test]
fn capture_schema_version_is_1_and_unavailable_counter_round_trips() {
    assert_eq!(
        CAPTURE_SCHEMA_VERSION, 1,
        "clean-slate capture schema is v1"
    );
    let meta = meta();
    let finder = finder_outcome(vec![], vec![]);
    let truncated = no_truncation();
    let mut input = assembly(&meta, &finder, &[], &[], &[], &truncated);
    input.usd_unavailable_n = 3;
    let record = assemble_capture(input);
    assert_eq!(record.capture_schema_version, CAPTURE_SCHEMA_VERSION);
    assert_eq!(record.usd_unavailable_n, 3);
    let json = serde_json::to_string(&record).expect("record serialises");
    assert!(
        json.contains("\"usd_unavailable_n\":3"),
        "counter rides the wire: {json}"
    );
    // Payload without the key reads as zero.
    let mut value: serde_json::Value = serde_json::from_str(&json).expect("record json");
    value
        .as_object_mut()
        .expect("object")
        .remove("usd_unavailable_n");
    let old: CaptureRecord = serde_json::from_value(value).expect("keyless payload parses");
    assert_eq!(old.usd_unavailable_n, 0);
    // Zero counts stay off the wire.
    let zero = assemble_capture(assembly(&meta, &finder, &[], &[], &[], &truncated));
    let zero_json = serde_json::to_string(&zero).expect("record serialises");
    assert!(
        !zero_json.contains("usd_unavailable_n"),
        "zero absent from wire: {zero_json}"
    );
}

#[test]
fn meta_unavailable_counter_defaults_zero_and_skips_at_zero() {
    let mut m = meta();
    let value = serde_json::to_value(&m).expect("meta serialises");
    assert!(
        value.get("usd_unavailable_n").is_none(),
        "zero skipped: {value}"
    );
    m.usd_unavailable_n = 2;
    let value = serde_json::to_value(&m).expect("meta serialises");
    assert_eq!(value["usd_unavailable_n"], serde_json::json!(2));
    let mut stripped = value;
    stripped
        .as_object_mut()
        .expect("object")
        .remove("usd_unavailable_n");
    let back: RunMeta = serde_json::from_value(stripped).expect("v3 blob without the key parses");
    assert_eq!(back.usd_unavailable_n, 0);
}

/// L4-S1 visibility: one completed lane
/// attributes normally; no rows attribute zero/None (and
/// zero ceiling/wall echo as the uncapped sentinels).
#[test]
fn pooled_finder_attribution_single_lane_rows() {
    let truncated = no_truncation();
    let lane_usage = vec![CaptureLaneUsage {
        lane: "security".to_string(),
        model_used: "finder-model".to_string(),
        usage_responses: vec![usage(37)],
    }];
    let lane_loop_stats = vec![CaptureLaneLoopStats::from_tap(
        "security",
        &caduceus::review::engine::finder::FinderLoopStats::default(),
    )];
    let record = {
        let meta = meta();
        let finder = finder_outcome(Vec::new(), Vec::new());
        let mut input = assembly(&meta, &finder, &[], &[], &[], &truncated);
        input.lane_usage = &lane_usage;
        input.lane_skips = &[];
        input.lane_failures = &[];
        input.lane_loop_stats = &lane_loop_stats;
        input.suspect_decode_failures = 0;
        input.secret = None;
        input.review_token_ceiling = 6_000_000;
        input.bucket_token_wall = 5_300_000;
        input.review_usd_ceiling_micro = 0;
        input.pooled_judged_micro_usd = 0;
        input.leg_weight_stage = String::new();
        input.leg_weight_stamp = caduceus::review::engine::capture::LegWeightStamp::default();
        input.prep_timings = None;
        input.route_class = String::new();
        assemble_capture(input)
    };
    assert_eq!(record.pooled_finder_tokens, 42);
    assert_eq!(record.dominant_finder_lane.as_deref(), Some("security"));
    assert_eq!(record.finder_lane_loop_stats[0].finder_tokens, 42);
    assert_eq!(record.review_token_ceiling, 6_000_000);
    assert_eq!(record.bucket_token_wall, 5_300_000);
    assert_eq!(
        record.synth_outcome, None,
        "single-lane rows carry no synth outcome (synth never ran)"
    );
    assert_eq!(
        record.synth_attempts, 0,
        "single-lane rows carry zero synth attempts"
    );
    assert!(
        !record.ceiling_pre_gate,
        "single-lane rows carry a false pre-gate ceiling flag"
    );
    assert_eq!(
        record.review_usd_ceiling_micro, 0,
        "single-lane rows echo the unset USD ceiling sentinel"
    );
    assert_eq!(
        record.degraded_reason, None,
        "single-lane rows carry no degraded-driver reason (CP4 P2)"
    );

    let empty = {
        let meta = meta();
        let finder = finder_outcome(Vec::new(), Vec::new());
        let mut input = assembly(&meta, &finder, &[], &[], &[], &truncated);
        input.lane_usage = &[];
        input.lane_skips = &[];
        input.lane_failures = &[];
        input.lane_loop_stats = &[];
        input.suspect_decode_failures = 0;
        input.secret = None;
        input.review_token_ceiling = 0;
        input.bucket_token_wall = 0;
        input.review_usd_ceiling_micro = 0;
        input.pooled_judged_micro_usd = 0;
        input.leg_weight_stage = String::new();
        input.leg_weight_stamp = caduceus::review::engine::capture::LegWeightStamp::default();
        input.prep_timings = None;
        input.route_class = String::new();
        assemble_capture(input)
    };
    assert_eq!(empty.pooled_finder_tokens, 0);
    assert_eq!(empty.dominant_finder_lane, None);
}

/// L4-S1 visibility tie/zero rules: first lane in lane
/// order wins an argmax tie; all-zero spend names no
/// dominant lane.
#[test]
fn dominant_lane_tie_breaks_first_and_zero_is_none() {
    let truncated = no_truncation();
    let row = |lane: &str, responses: Vec<Option<TokenUsage>>| CaptureLaneUsage {
        lane: lane.to_string(),
        model_used: "finder-model".to_string(),
        usage_responses: responses,
    };
    let stats = |lane: &str| {
        CaptureLaneLoopStats::from_tap(
            lane,
            &caduceus::review::engine::finder::FinderLoopStats::default(),
        )
    };
    let assemble = |lane_usage: &[CaptureLaneUsage], lane_loop_stats: &[CaptureLaneLoopStats]| {
        let meta = meta();
        let finder = finder_outcome(Vec::new(), Vec::new());
        let mut input = assembly(&meta, &finder, &[], &[], &[], &truncated);
        input.lane_usage = lane_usage;
        input.lane_skips = &[];
        input.lane_failures = &[];
        input.lane_loop_stats = lane_loop_stats;
        input.suspect_decode_failures = 0;
        input.secret = None;
        input.review_token_ceiling = 0;
        input.bucket_token_wall = 0;
        input.review_usd_ceiling_micro = 0;
        input.pooled_judged_micro_usd = 0;
        input.leg_weight_stage = String::new();
        input.leg_weight_stamp = caduceus::review::engine::capture::LegWeightStamp::default();
        input.prep_timings = None;
        input.route_class = String::new();
        assemble_capture(input)
    };

    let lane_usage = vec![
        row("correctness", vec![usage(5)]),
        row("security", vec![usage(5)]),
    ];
    let lane_loop_stats = vec![stats("correctness"), stats("security")];
    let tied = assemble(&lane_usage, &lane_loop_stats);
    assert_eq!(tied.pooled_finder_tokens, 20);
    assert_eq!(
        tied.dominant_finder_lane.as_deref(),
        Some("correctness"),
        "first lane wins ties"
    );

    let lane_usage = vec![row("correctness", vec![None]), row("security", vec![None])];
    let lane_loop_stats = vec![stats("correctness"), stats("security")];
    let zero = assemble(&lane_usage, &lane_loop_stats);
    assert_eq!(zero.pooled_finder_tokens, 0);
    assert_eq!(zero.dominant_finder_lane, None);
    assert!(
        zero.finder_lane_loop_stats
            .iter()
            .all(|stats| stats.finder_tokens == 0),
        "blind responses count zero per lane"
    );
}

/// L4-S1 pairing is by lane id, never position: reordered
/// stats rows fill their own lane's tokens (a positional
/// zip would swap them), and pooled/dominant still tile
/// from the usage rows.
#[test]
fn pooled_attribution_pairs_by_lane_id_not_position() {
    let truncated = no_truncation();
    let lane_usage = vec![
        CaptureLaneUsage {
            lane: "correctness".to_string(),
            model_used: "finder-model".to_string(),
            usage_responses: vec![usage(10)],
        },
        CaptureLaneUsage {
            lane: "security".to_string(),
            model_used: "finder-model".to_string(),
            usage_responses: vec![usage(45)],
        },
    ];
    // Stats rows deliberately reversed relative to usage.
    let lane_loop_stats = vec![
        CaptureLaneLoopStats::from_tap(
            "security",
            &caduceus::review::engine::finder::FinderLoopStats::default(),
        ),
        CaptureLaneLoopStats::from_tap(
            "correctness",
            &caduceus::review::engine::finder::FinderLoopStats::default(),
        ),
    ];
    let record = {
        let meta = meta();
        let finder = finder_outcome(Vec::new(), Vec::new());
        let mut input = assembly(&meta, &finder, &[], &[], &[], &truncated);
        input.lane_usage = &lane_usage;
        input.lane_skips = &[];
        input.lane_failures = &[];
        input.lane_loop_stats = &lane_loop_stats;
        input.suspect_decode_failures = 0;
        input.secret = None;
        input.review_token_ceiling = 0;
        input.bucket_token_wall = 0;
        input.review_usd_ceiling_micro = 0;
        input.pooled_judged_micro_usd = 0;
        input.leg_weight_stage = String::new();
        input.leg_weight_stamp = caduceus::review::engine::capture::LegWeightStamp::default();
        input.prep_timings = None;
        input.route_class = String::new();
        assemble_capture(input)
    };
    assert_eq!(record.pooled_finder_tokens, 65);
    assert_eq!(record.dominant_finder_lane.as_deref(), Some("security"));
    let by_lane: Vec<(&str, u64)> = record
        .finder_lane_loop_stats
        .iter()
        .map(|row| (row.lane.as_str(), row.finder_tokens))
        .collect();
    assert_eq!(
        by_lane,
        vec![("security", 50), ("correctness", 15)],
        "each stats row carries its own lane's tokens"
    );
}

/// Read-compat: a pre-legs TokenUsage payload (the
/// prompt/completion/total trio only, as persisted by
/// capture schemas up to v6) deserialises with every
/// disjoint leg and cost witness absent and
/// `legs_complete` false — None is preserved, never read
/// as an observed zero.
#[test]
fn token_usage_old_shape_deserialises_with_absent_legs() {
    let usage: TokenUsage =
        serde_json::from_str(r#"{"prompt_tokens":11,"completion_tokens":7,"total_tokens":18}"#)
            .expect("old trio shape deserialises");
    assert_eq!(usage.prompt_tokens, Some(11));
    assert_eq!(usage.completion_tokens, Some(7));
    assert_eq!(usage.total_tokens, Some(18));
    assert_eq!(usage.input_uncached, None);
    assert_eq!(usage.cache_read, None);
    assert_eq!(usage.cache_write, None);
    assert_eq!(usage.output_visible, None);
    assert_eq!(usage.reasoning, None);
    assert_eq!(usage.reported_charged_micro_usd, None);
    assert_eq!(usage.upstream_micro_usd, None);
    assert_eq!(usage.is_byok, None);
    assert!(!usage.legs_complete);

    let empty: TokenUsage = serde_json::from_str("{}").expect("empty object deserialises");
    assert_eq!(empty.prompt_tokens, None);
    assert_eq!(empty.input_uncached, None);
    assert!(!empty.legs_complete);
}

#[test]
fn prep_facts_map_onto_record_fields() {
    // Assembly threads prep facts onto the
    // v12 record fields verbatim.
    let rep = finding(
        "f_s5",
        Severity::Warning,
        Category::Correctness,
        50,
        "s5 row",
        Some("src/a.rs"),
        Some(1),
        "core",
    );
    let cluster = Cluster {
        representative: rep,
        members: Vec::new(),
        static_tier: None,
    };
    let verified = error_verified(GateErrorClass::DecodeFailed, 1, 1);
    let decision = decision_for(
        PreGate::Verifiable,
        Severity::Warning,
        50,
        Some(VerifierHalf::Error(GateErrorClass::DecodeFailed)),
        true,
        1,
        Category::Correctness,
    );
    let meta = meta();
    let finder = finder_outcome(Vec::new(), Vec::new());
    let truncated = no_truncation();
    let mut input = assembly(
        &meta,
        &finder,
        std::slice::from_ref(&cluster),
        std::slice::from_ref(&verified),
        std::slice::from_ref(&decision),
        &truncated,
    );
    input.prep_facts = CapturePrepFacts {
        changed_files: 187,
        reviewable_files: 172,
        total_churn: 4811,
        priority_set_size: 154,
        sampled: true,
    };
    let record = assemble_capture(input);
    assert_eq!(record.changed_files, 187, "raw changed count echoes");
    assert_eq!(record.reviewable_files, 172, "reviewable count echoes");
    assert_eq!(record.total_churn, 4811, "churn echoes");
    assert_eq!(record.priority_set_size, 154, "priority-set size echoes");
    assert!(record.sampled, "sampled flag echoes");
    assert_eq!(
        record.capture_schema_version, CAPTURE_SCHEMA_VERSION,
        "current schema carries the prep facts alongside the leg-weight stamp, T5 echoes, #682 stage legs and H0-ECHO echoes"
    );
}

#[test]
fn examined_priority_count_counts_priority_intersection() {
    // L2-S5: per-lane examined-priority counting over the
    // tap's distinct read set.
    let priority: std::collections::HashSet<&str> =
        ["src/a.rs", "src/b.rs", "src/c.rs"].into_iter().collect();
    let read = vec![
        "src/b.rs".to_string(),
        "src/z.rs".to_string(),
        "src/a.rs".to_string(),
    ];
    assert_eq!(examined_priority_count(&read, &priority), 2);
    assert_eq!(examined_priority_count(&[], &priority), 0);
    assert_eq!(
        examined_priority_count(&read, &std::collections::HashSet::new()),
        0
    );
}

#[test]
fn from_tap_leaves_examined_priority_count_zero() {
    // L2-S5: taps carry no priority order, so the mapped
    // row starts at zero and the engine reap fills it.
    let stats = caduceus::review::engine::finder::FinderLoopStats {
        paths_read: vec!["src/a.rs".to_string()],
        paths_read_distinct: 1,
        ..Default::default()
    };
    let row = CaptureLaneLoopStats::from_tap("core", &stats);
    assert_eq!(row.examined_priority_count, 0);
}

#[test]
fn v12_prep_fields_deserialise_when_absent() {
    // Wire compat: pre-v12 captures lack the
    // prep-fact keys; serde defaults read them as zero/false
    // on both saved types, while current serialisation
    // carries every key.
    let truncated = no_truncation();
    let record = {
        let meta = meta();
        let finder = finder_outcome(Vec::new(), Vec::new());
        let mut input = assembly(&meta, &finder, &[], &[], &[], &truncated);
        input.lane_usage = &[];
        input.lane_skips = &[];
        input.lane_failures = &[];
        input.lane_loop_stats = &[];
        input.suspect_decode_failures = 0;
        input.secret = None;
        input.review_token_ceiling = 0;
        input.bucket_token_wall = 0;
        input.review_usd_ceiling_micro = 0;
        input.pooled_judged_micro_usd = 0;
        input.leg_weight_stage = String::new();
        input.leg_weight_stamp = caduceus::review::engine::capture::LegWeightStamp::default();
        input.prep_timings = None;
        input.route_class = String::new();
        assemble_capture(input)
    };
    let mut value = serde_json::to_value(&record).expect("serialise record");
    let object = value.as_object_mut().expect("record object");
    for key in [
        "changed_files",
        "reviewable_files",
        "total_churn",
        "priority_set_size",
        "sampled",
    ] {
        assert!(object.contains_key(key), "current wire carries {key}");
        object.remove(key);
    }
    let stripped: caduceus::review::engine::capture::CaptureRecord =
        serde_json::from_value(value).expect("pre-v12 record deserialises");
    assert_eq!(stripped.changed_files, 0);
    assert_eq!(stripped.reviewable_files, 0);
    assert_eq!(stripped.total_churn, 0);
    assert_eq!(stripped.priority_set_size, 0);
    assert!(!stripped.sampled);

    let row = CaptureLaneLoopStats::from_tap(
        "core",
        &caduceus::review::engine::finder::FinderLoopStats::default(),
    );
    let mut row_value = serde_json::to_value(&row).expect("serialise row");
    let row_object = row_value.as_object_mut().expect("row object");
    assert!(
        row_object.contains_key("examined_priority_count"),
        "current stats wire carries examined_priority_count"
    );
    row_object.remove("examined_priority_count");
    let stripped_row: CaptureLaneLoopStats =
        serde_json::from_value(row_value).expect("pre-v12 stats row deserialises");
    assert_eq!(stripped_row.examined_priority_count, 0);
}

#[test]
fn leg_weight_stamp_echoes_into_record() {
    let meta = meta();
    let finder = finder_outcome(Vec::new(), Vec::new());
    let truncated = no_truncation();
    let mut a = assembly(&meta, &finder, &[], &[], &[], &truncated);
    a.leg_weight_stage = caduceus::review::engine::capture::LEG_WEIGHT_STAGE_REPORTING.to_string();
    a.leg_weight_stamp = caduceus::review::engine::capture::LegWeightStamp {
        finder_cache_read_milli: Some(20),
        finder_cache_write_milli: Some(1000),
        verifier_cache_read_milli: Some(100),
        verifier_cache_write_milli: Some(1250),
    };
    let record = assemble_capture(a);
    assert_eq!(record.leg_weight_stage, "reporting");
    assert_eq!(record.leg_weight_stamp.finder_cache_read_milli, Some(20));
    assert_eq!(record.leg_weight_stamp.finder_cache_write_milli, Some(1000));
    assert_eq!(record.leg_weight_stamp.verifier_cache_read_milli, Some(100));
    assert_eq!(
        record.leg_weight_stamp.verifier_cache_write_milli,
        Some(1250)
    );
    assert_eq!(record.capture_schema_version, CAPTURE_SCHEMA_VERSION);
}

#[test]
fn leg_weight_stamp_derives_milli_from_rate_cards() {
    let finder = caduceus::infra::config::UsdRates {
        input_nano: 300_000_000,
        cache_read_nano: 6_000_000,
        cache_write_nano: None,
        output_nano: 1_200_000_000,
        reasoning_nano: None,
        long_context: None,
        context_tiers: Vec::new(),
    };
    let stamp = caduceus::review::engine::capture::leg_weight_stamp(Some(&finder), None);
    assert_eq!(stamp.finder_cache_read_milli, Some(20));
    assert_eq!(
        stamp.finder_cache_write_milli,
        Some(1000),
        "absent write leg prices at par"
    );
    assert_eq!(stamp.verifier_cache_read_milli, None);
    assert_eq!(stamp.verifier_cache_write_milli, None);

    let free = caduceus::infra::config::UsdRates {
        input_nano: 0,
        ..finder
    };
    let stamp = caduceus::review::engine::capture::leg_weight_stamp(Some(&free), None);
    assert_eq!(
        stamp.finder_cache_read_milli, None,
        "declared-free card stamps no ratio"
    );
}

/// T5 echoes: the synth usage list, budget preset, and
/// denormalised PR/head/merge-base trio record verbatim (the
/// prep diff size rides the prep-facts fields), and the
/// per-lane cache-leg aggregates tile from
/// the lane usage rows (the lane hit-rate inputs). Visibility
/// only — assembly enforces nothing here.
#[test]
fn t5_echoes_and_lane_cache_aggregates() {
    let meta = meta();
    let finder = finder_outcome(Vec::new(), Vec::new());
    let lane_usage = vec![CaptureLaneUsage {
        lane: "correctness".to_string(),
        model_used: "finder-model".to_string(),
        usage_responses: vec![Some(TokenUsage {
            prompt_tokens: Some(1000),
            completion_tokens: Some(50),
            total_tokens: Some(1050),
            input_uncached: Some(800),
            cache_read: Some(200),
            cache_write: Some(0),
            output_visible: Some(40),
            reasoning: Some(10),
            tool_calls: 3,
            legs_complete: true,
            ..Default::default()
        })],
    }];
    let lane_loop_stats: Vec<CaptureLaneLoopStats> = vec![CaptureLaneLoopStats::from_tap(
        "correctness",
        &caduceus::review::engine::finder::FinderLoopStats::default(),
    )];
    let truncated = no_truncation();
    let mut a = assembly(&meta, &finder, &[], &[], &[], &truncated);
    a.lane_usage = &lane_usage;
    a.lane_loop_stats = &lane_loop_stats;
    a.synth_attempts = 1;
    a.synth_usage_responses = vec![usage(5)];
    a.budget_preset = "frugal".to_string();
    a.pull_request = 42;
    a.head_sha = "headsha".to_string();
    a.merge_base_sha = "base".to_string();
    let record = assemble_capture(a);
    assert_eq!(
        record.capture_schema_version, CAPTURE_SCHEMA_VERSION,
        "current schema stamps the T5 telemetry shape"
    );
    assert_eq!(record.synth_usage_responses, vec![usage(5)]);
    assert_eq!(record.budget_preset, "frugal");
    assert_eq!(record.pull_request, 42);
    assert_eq!(record.head_sha, "headsha");
    assert_eq!(record.merge_base_sha, "base");
    let row = &record.finder_lane_loop_stats[0];
    assert_eq!(row.cache_read_tokens, 200, "lane cache-read sum");
    assert_eq!(
        row.input_leg_tokens, 1000,
        "lane input-leg sum (800 uncached + 200 read + 0 write)"
    );
}

/// Stripped payloads — current serialisation minus newer keys —
/// still deserialise, with the newer fields at their defaults
/// (deny_unknown_fields tolerates the missing keys only because
/// each newer field is defaulted).
#[test]
fn stripped_payload_reads_with_defaults() {
    let meta = meta();
    let finder = finder_outcome(Vec::new(), Vec::new());
    let truncated = no_truncation();
    let lane_loop_stats: Vec<CaptureLaneLoopStats> = vec![CaptureLaneLoopStats::from_tap(
        "correctness",
        &caduceus::review::engine::finder::FinderLoopStats::default(),
    )];
    let lane_usage = vec![CaptureLaneUsage {
        lane: "correctness".to_string(),
        model_used: "finder-model".to_string(),
        usage_responses: vec![usage(5)],
    }];
    let mut a = assembly(&meta, &finder, &[], &[], &[], &truncated);
    a.lane_usage = &lane_usage;
    a.lane_loop_stats = &lane_loop_stats;
    a.synth_usage_responses = vec![usage(5)];
    a.budget_preset = "expert".to_string();
    a.pull_request = 9;
    a.head_sha = "h".to_string();
    a.merge_base_sha = "b".to_string();
    let record = assemble_capture(a);
    let mut value = serde_json::to_value(&record).expect("serialise record");
    let obj = value.as_object_mut().expect("record object");
    for key in [
        "synth_usage_responses",
        "budget_preset",
        "pull_request",
        "head_sha",
        "merge_base_sha",
    ] {
        obj.remove(key);
    }
    let finder0 = obj
        .get_mut("finder_usage_responses")
        .and_then(serde_json::Value::as_array_mut)
        .expect("finder rows")
        .first_mut()
        .expect("one finder row")
        .as_object_mut()
        .expect("usage object");
    for key in [
        "tool_calls",
        "legs_incomplete_reasons",
        "prompt_prime_bytes",
        "prompt_history_bytes",
        "prompt_schema_bytes",
        "diet_rewrote_before_send",
    ] {
        finder0.remove(key);
    }
    let read_back: caduceus::review::engine::capture::CaptureRecord =
        serde_json::from_value(value).expect("stripped payload reads");
    assert_eq!(read_back.capture_schema_version, CAPTURE_SCHEMA_VERSION);
    assert!(read_back.synth_usage_responses.is_empty());
    assert_eq!(read_back.budget_preset, "");
    assert_eq!(read_back.pull_request, 0);
    assert_eq!(read_back.head_sha, "");
    assert_eq!(read_back.merge_base_sha, "");
    let usage0 = read_back.finder_usage_responses[0]
        .as_ref()
        .expect("finder usage present");
    assert_eq!(usage0.tool_calls, 0);
    assert!(usage0.legs_incomplete_reasons.is_empty());
    assert_eq!(usage0.prompt_prime_bytes, None);
    assert_eq!(usage0.prompt_history_bytes, None);
    assert_eq!(usage0.prompt_schema_bytes, None);
    assert!(!usage0.diet_rewrote_before_send);

    // Lane stats rows predating the cache aggregates likewise.
    let stats = CaptureLaneLoopStats::from_tap(
        "correctness",
        &caduceus::review::engine::finder::FinderLoopStats::default(),
    );
    let mut stats_value = serde_json::to_value(&stats).expect("serialise stats");
    let stats_obj = stats_value.as_object_mut().expect("stats object");
    stats_obj.remove("cache_read_tokens");
    stats_obj.remove("input_leg_tokens");
    let stats_back: CaptureLaneLoopStats =
        serde_json::from_value(stats_value).expect("stripped stats row reads");
    assert_eq!(stats_back.cache_read_tokens, 0);
    assert_eq!(stats_back.input_leg_tokens, 0);

    // Deeper-stripped shape alongside: also strip the prep-facts
    // keys (record + embedded stats row) — prep facts, T5 echoes,
    // and cache aggregates all default.
    let mut value11 = serde_json::to_value(&record).expect("serialise record");
    let obj11 = value11.as_object_mut().expect("record object");
    for key in [
        "synth_usage_responses",
        "budget_preset",
        "pull_request",
        "head_sha",
        "merge_base_sha",
        "changed_files",
        "reviewable_files",
        "total_churn",
        "priority_set_size",
        "sampled",
    ] {
        obj11.remove(key);
    }
    let finder0 = obj11
        .get_mut("finder_usage_responses")
        .and_then(serde_json::Value::as_array_mut)
        .expect("finder rows")
        .first_mut()
        .expect("one finder row")
        .as_object_mut()
        .expect("usage object");
    for key in [
        "tool_calls",
        "legs_incomplete_reasons",
        "prompt_prime_bytes",
        "prompt_history_bytes",
        "prompt_schema_bytes",
        "diet_rewrote_before_send",
    ] {
        finder0.remove(key);
    }
    let stats0 = obj11
        .get_mut("finder_lane_loop_stats")
        .and_then(serde_json::Value::as_array_mut)
        .expect("stats rows")
        .first_mut()
        .expect("one stats row")
        .as_object_mut()
        .expect("stats object");
    for key in [
        "cache_read_tokens",
        "input_leg_tokens",
        "examined_priority_count",
    ] {
        stats0.remove(key);
    }
    let read11: caduceus::review::engine::capture::CaptureRecord =
        serde_json::from_value(value11).expect("deeper-stripped payload reads");
    assert_eq!(read11.capture_schema_version, CAPTURE_SCHEMA_VERSION);
    assert_eq!(read11.changed_files, 0);
    assert_eq!(read11.reviewable_files, 0);
    assert_eq!(read11.total_churn, 0);
    assert_eq!(read11.priority_set_size, 0);
    assert!(!read11.sampled);
    assert!(read11.synth_usage_responses.is_empty());
    assert_eq!(read11.budget_preset, "");
    let stats_row = &read11.finder_lane_loop_stats[0];
    assert_eq!(stats_row.cache_read_tokens, 0);
    assert_eq!(stats_row.input_leg_tokens, 0);
    assert_eq!(stats_row.examined_priority_count, 0);
}

// H0-ECHO pins

/// Strip every echo key from a serialised record value (E1
/// fixture builder): models an unstamped row.
fn strip_echo_keys(value: &mut serde_json::Value) {
    let obj = value.as_object_mut().expect("record object");
    for key in [
        "prep_ms",
        "prep_listing_ms",
        "prep_fetch_ms",
        "verifier_ms",
        "synth_ms",
        "route_class",
        "system_template_sha256",
        "worker_binary_sha256",
        "image_digest",
    ] {
        obj.remove(key);
    }
    let strip_usage = |usage: &mut serde_json::Value| {
        if let Some(uobj) = usage.as_object_mut() {
            uobj.remove("http_attempts");
            uobj.remove("retry_sleep_ms");
        }
    };
    if let Some(rows) = obj
        .get_mut("finder_usage_responses")
        .and_then(serde_json::Value::as_array_mut)
    {
        for row in rows.iter_mut() {
            strip_usage(row);
        }
    }
    if let Some(stats) = obj
        .get_mut("finder_lane_loop_stats")
        .and_then(serde_json::Value::as_array_mut)
    {
        for row in stats.iter_mut() {
            if let Some(sobj) = row.as_object_mut() {
                for key in [
                    "tool_exec_ms",
                    "model_send_ms",
                    "batch_saving_ms",
                    "tool_rounds",
                    "max_batch_width",
                    "system_message_sha256",
                ] {
                    sobj.remove(key);
                }
            }
        }
    }
}

/// E1: stripped rows (echo keys absent, and a deeper strip)
/// decode under the current types with every echo at its
/// unstamped default, and re-encode faithfully.
#[test]
fn e1_stripped_rows_decode_with_echo_defaults() {
    let record = empty_record();
    // Inject one stamped stats row (the empty assembly carries
    // none) so the strip paths exercise real echo keys.
    let stamped_stats = CaptureLaneLoopStats::from_tap(
        "core/correctness",
        &caduceus::review::engine::finder::FinderLoopStats {
            tool_exec_ms: Some(11),
            model_send_ms: Some(22),
            batch_saving_ms: Some(3),
            tool_rounds: 2,
            ..caduceus::review::engine::finder::FinderLoopStats::default()
        },
    );
    let mut record = record;
    record.finder_lane_loop_stats = vec![stamped_stats];
    // Echo-stripped shape: strip only the echo keys.
    let mut value_echo = serde_json::to_value(&record).expect("serialise record");
    strip_echo_keys(&mut value_echo);
    // Deeper shape: additionally strip the later additions (all
    // serde-defaulted, so the stripped payload still reads).
    let mut value_deep = value_echo.clone();
    {
        let obj = value_deep.as_object_mut().expect("record object");
        for key in [
            "synth_usage_responses",
            "budget_preset",
            "pull_request",
            "head_sha",
            "merge_base_sha",
            "changed_files",
            "reviewable_files",
            "total_churn",
            "priority_set_size",
            "sampled",
            "leg_weight_stage",
            "leg_weight_stamp",
        ] {
            obj.remove(key);
        }
        let stats0 = obj
            .get_mut("finder_lane_loop_stats")
            .and_then(serde_json::Value::as_array_mut)
            .expect("stats rows")
            .first_mut()
            .expect("one stats row")
            .as_object_mut()
            .expect("stats object");
        for key in [
            "examined_priority_count",
            "cache_read_tokens",
            "input_leg_tokens",
            "pool_nudge_fired",
        ] {
            stats0.remove(key);
        }
        let finder0 = obj
            .get_mut("finder_usage_responses")
            .and_then(serde_json::Value::as_array_mut)
            .expect("finder rows")
            .first_mut()
            .expect("one finder row")
            .as_object_mut()
            .expect("usage object");
        for key in [
            "tool_calls",
            "legs_incomplete_reasons",
            "prompt_prime_bytes",
            "prompt_history_bytes",
            "prompt_schema_bytes",
            "diet_rewrote_before_send",
        ] {
            finder0.remove(key);
        }
    }
    for (label, fixture) in [("echo-stripped", value_echo), ("deep-stripped", value_deep)] {
        let version = fixture["capture_schema_version"].as_u64().expect("version");
        let decoded: caduceus::review::engine::capture::CaptureRecord =
            serde_json::from_value(fixture.clone()).expect("pre-bump payload reads");
        assert_eq!(decoded.capture_schema_version as u64, version, "{label}");
        assert_eq!(decoded.prep_ms, None, "{label} prep unstamped");
        assert_eq!(decoded.prep_listing_ms, None, "{label}");
        assert_eq!(decoded.prep_fetch_ms, None, "{label}");
        assert_eq!(decoded.verifier_ms, None, "{label}");
        assert_eq!(decoded.synth_ms, None, "{label}");
        assert_eq!(decoded.route_class, "", "{label}");
        assert_eq!(
            decoded.system_template_sha256, "",
            "{label} template hash unstamped (hash_unavailable cohort)"
        );
        assert_eq!(
            decoded.worker_binary_sha256, None,
            "{label} worker binary unstamped (pre-stamp cohort)"
        );
        assert_eq!(
            decoded.image_digest, None,
            "{label} image digest unstamped (pre-stamp cohort)"
        );
        for row in &decoded.finder_lane_loop_stats {
            assert_eq!(row.tool_exec_ms, None, "{label} lane ms unstamped");
            assert_eq!(row.model_send_ms, None, "{label}");
            assert_eq!(row.batch_saving_ms, None, "{label}");
            assert_eq!(row.tool_rounds, 0, "{label}");
            assert_eq!(
                row.system_message_sha256, "",
                "{label} message hash unstamped (hash_unavailable cohort)"
            );
        }
        for row in decoded.finder_usage_responses.iter().flatten() {
            assert_eq!(row.http_attempts, 0, "{label} attempts unstamped");
            assert_eq!(row.retry_sleep_ms, 0, "{label}");
        }
        // Re-encode: identical for the echo-stripped fixture.
        let reencoded = serde_json::to_value(&decoded).expect("re-serialise");
        if label == "echo-stripped" {
            // The echo-stripped fixture differs from current only
            // in skip-at-default echo keys: re-encode is identical.
            assert_eq!(
                serde_json::to_string(&reencoded).expect("reserialise fixture"),
                serde_json::to_string(&fixture).expect("serialise fixture"),
                "{label} re-encode is byte-identical after version patch"
            );
        } else {
            // The deep-stripped fixture also lacks plain-defaulted
            // later keys, which legitimately reappear at their
            // defaults on re-encode: every fixture value must
            // survive verbatim (deep subset, nested rows included).
            fn assert_deep_subset(
                label: &str,
                fixture: &serde_json::Value,
                reencoded: &serde_json::Value,
            ) {
                match (fixture, reencoded) {
                    (serde_json::Value::Object(fobj), serde_json::Value::Object(robj)) => {
                        for (key, value) in fobj {
                            assert_deep_subset(label, value, robj.get(key).expect("key survives"));
                        }
                    }
                    (serde_json::Value::Array(farr), serde_json::Value::Array(rarr)) => {
                        assert_eq!(farr.len(), rarr.len(), "{label} array len");
                        for (fval, rval) in farr.iter().zip(rarr.iter()) {
                            assert_deep_subset(label, fval, rval);
                        }
                    }
                    _ => assert_eq!(fixture, reencoded, "{label} scalar"),
                }
            }
            assert_deep_subset(label, &fixture, &reencoded);
        }
    }
}

/// E2/E3: skip-at-default wire shape — zero-echo rows carry no
/// new keys; stamped rows carry exactly the stamped keys
/// (documents the backward-decode loss window).
#[test]
fn e2_e3_skip_at_default_and_stamped_keys() {
    let zero_usage = TokenUsage::default();
    let zero_text = serde_json::to_string(&zero_usage).expect("serialise zero usage");
    assert!(!zero_text.contains("http_attempts"), "{zero_text}");
    assert!(!zero_text.contains("retry_sleep_ms"), "{zero_text}");

    let stamped = TokenUsage {
        http_attempts: 3,
        retry_sleep_ms: 0,
        ..Default::default()
    };
    let stamped_text = serde_json::to_string(&stamped).expect("serialise stamped usage");
    assert!(
        stamped_text.contains("\"http_attempts\":3"),
        "{stamped_text}"
    );
    assert!(
        !stamped_text.contains("retry_sleep_ms"),
        "zero sleep stays absent: {stamped_text}"
    );

    let slept = TokenUsage {
        http_attempts: 1,
        retry_sleep_ms: 42,
        ..Default::default()
    };
    let slept_text = serde_json::to_string(&slept).expect("serialise slept usage");
    assert!(slept_text.contains("\"retry_sleep_ms\":42"), "{slept_text}");

    // Zero-echo stats row (tap defaults): no echo keys at all.
    let row = CaptureLaneLoopStats::from_tap(
        "core/correctness",
        &caduceus::review::engine::finder::FinderLoopStats::default(),
    );
    let row_text = serde_json::to_string(&row).expect("serialise stats row");
    for key in [
        "tool_exec_ms",
        "model_send_ms",
        "batch_saving_ms",
        "tool_rounds",
        "system_message_sha256",
    ] {
        assert!(!row_text.contains(key), "zero row omits {key}: {row_text}");
    }
    // Untouched record: no stage/route keys.
    let record_text = serde_json::to_string(&empty_record()).expect("serialise empty record");
    for key in [
        "prep_ms",
        "prep_listing_ms",
        "prep_fetch_ms",
        "verifier_ms",
        "synth_ms",
        "route_class",
    ] {
        assert!(
            !record_text.contains(&format!("\"{key}\"")),
            "unstamped record omits {key}: {record_text}"
        );
    }
}

/// E8: partial assembly threads prep echoes + route; verifier
/// and synth walls stay absent by construction.
#[test]
fn e8_partial_assembly_prep_echoes() {
    let truncated = no_truncation();
    let record = {
        let meta = meta();
        let finder = finder_outcome(Vec::new(), Vec::new());
        let mut input = assembly(&meta, &finder, &[], &[], &[], &truncated);
        input.lane_usage = &[];
        input.lane_skips = &[];
        input.lane_failures = &[];
        input.lane_loop_stats = &[];
        input.suspect_decode_failures = 0;
        input.secret = None;
        input.review_token_ceiling = 0;
        input.bucket_token_wall = 0;
        input.review_usd_ceiling_micro = 0;
        input.pooled_judged_micro_usd = 0;
        input.leg_weight_stage = String::new();
        input.leg_weight_stamp = caduceus::review::engine::capture::LegWeightStamp::default();
        input.prep_timings = Some(caduceus::review::engine::prep::PrepTimings {
            prep_ms: 90,
            prep_listing_ms: 10,
            prep_fetch_ms: 70,
        });
        input.route_class = "private".to_string();
        assemble_capture(input)
    };
    assert_eq!(record.prep_ms, Some(90));
    assert_eq!(record.prep_listing_ms, Some(10));
    assert_eq!(record.prep_fetch_ms, Some(70));
    assert_eq!(record.verifier_ms, None);
    assert_eq!(record.synth_ms, None);
    assert_eq!(record.route_class, "private");
    let text = serde_json::to_string(&record).expect("serialise partial");
    assert!(text.contains("\"prep_ms\":90"), "{text}");
    assert!(text.contains("\"route_class\":\"private\""), "{text}");
    assert!(!text.contains("verifier_ms"), "{text}");
    assert!(!text.contains("synth_ms"), "{text}");
}

/// E10: pooled/meta aggregates never carry transport echoes
/// (the T5-hook precedent: hooks do not aggregate).
#[test]
fn e10_aggregates_carry_no_transport_echoes() {
    let stamped = TokenUsage {
        prompt_tokens: Some(10),
        completion_tokens: Some(5),
        total_tokens: Some(15),
        http_attempts: 4,
        retry_sleep_ms: 30,
        ..Default::default()
    };
    let (aggregate, _counts) =
        caduceus::review::engine::synth::aggregate_usage_and_counts(&[Some(stamped)]);
    let aggregate = aggregate.expect("one reporting call aggregates");
    assert_eq!(aggregate.http_attempts, 0);
    assert_eq!(aggregate.retry_sleep_ms, 0);
    let text = serde_json::to_string(&aggregate).expect("serialise aggregate");
    assert!(!text.contains("http_attempts"), "{text}");
    assert!(!text.contains("retry_sleep_ms"), "{text}");
}

/// E13: route classifier table — closed set only, raw host
/// never in the output.
#[test]
fn e13_route_class_table() {
    use caduceus::llm::client::route_class;
    let cases: &[(Option<&str>, &str)] = &[
        (None, ""),
        (Some(""), ""),
        (Some("   "), ""),
        (Some("not a url"), ""),
        (Some("http://127.0.0.1:11434/v1"), "local"),
        (Some("http://localhost:8080"), "local"),
        (Some("http://[::1]:8080/v1"), "local"),
        (Some("http://myhost:1234"), "local"),
        (Some("https://gw.home:8443"), "local"),
        (Some("http://printer.lan/"), "local"),
        (Some("http://svc.internal:9000"), "local"),
        (Some("http://box.local"), "local"),
        (Some("http://192.168.1.5:8080"), "private"),
        (Some("http://10.0.0.3"), "private"),
        (Some("http://172.16.0.9"), "private"),
        (Some("http://169.254.1.1"), "private"),
        (Some("https://api.example.com/v1"), "public"),
        (Some("http://8.8.8.8:8080"), "public"),
    ];
    for (input, expected) in cases {
        assert_eq!(route_class(*input), *expected, "route_class({input:?})");
    }
    let stamped = route_class(Some("https://secret-host.example.com:8443/v1"));
    assert_eq!(stamped, "public");
    assert!(
        !stamped.contains("secret-host"),
        "host never persists: {stamped}"
    );
    assert!(
        !stamped.contains("example"),
        "host never persists: {stamped}"
    );
}

/// E14: a current-version SCHEMA stamp with zero record files
/// does not block persists; a future stamp still skips.
#[test]
fn e14_current_stamp_zero_records_persists() {
    let root = tempdir("capture-e14-stamp");
    let state = root.join("state");
    let dir = state.join(CAPTURE_DIR_NAME);
    std::fs::create_dir_all(&dir).expect("capture dir");
    std::fs::write(stamp_path(&dir), CAPTURE_SCHEMA_VERSION.to_string())
        .expect("seed current stamp");
    match persist_capture(&state, &empty_record(), "claim-e14") {
        CapturePersist::Written(_) => {}
        other => panic!("current stamp with zero records must persist, got {other:?}"),
    }
    // Future stamp (one past current) with zero records skips.
    let state2 = root.join("state2");
    let dir2 = state2.join(CAPTURE_DIR_NAME);
    std::fs::create_dir_all(&dir2).expect("capture dir2");
    std::fs::write(stamp_path(&dir2), (CAPTURE_SCHEMA_VERSION + 1).to_string())
        .expect("seed future stamp");
    match persist_capture(&state2, &empty_record(), "claim-e14-future") {
        CapturePersist::Skipped("future_capture_schema") => {}
        other => panic!("future stamp must skip, got {other:?}"),
    }
}

/// E17 (wire half) + E19 (wire half): an echoed-zero lane
/// (`Some(0)` batch saving, zero timer sums) serialises its
/// keys with value 0 — presence is the measured signal — while
/// a not-echoed row omits them entirely.
#[test]
fn e17_e19_lane_presence_wire_semantics() {
    let echoed = CaptureLaneLoopStats::from_tap(
        "core/correctness",
        &caduceus::review::engine::finder::FinderLoopStats {
            rounds_run: 3,
            executed_calls: 3,
            tool_exec_ms: Some(0),
            model_send_ms: Some(0),
            batch_saving_ms: Some(0),
            tool_rounds: 3,
            ..caduceus::review::engine::finder::FinderLoopStats::default()
        },
    );
    let text = serde_json::to_string(&echoed).expect("serialise echoed row");
    assert!(text.contains("\"batch_saving_ms\":0"), "{text}");
    assert!(text.contains("\"tool_exec_ms\":0"), "{text}");
    assert!(text.contains("\"model_send_ms\":0"), "{text}");
    assert!(text.contains("\"tool_rounds\":3"), "{text}");
    // Reconcile arithmetic on the same row (E19 values half).
    assert!(echoed.batch_saving_ms <= echoed.tool_exec_ms);
    assert!(echoed.tool_rounds <= echoed.rounds_run);
    assert!(echoed.tool_rounds <= echoed.executed_calls);
}

#[test]
fn max_batch_width_omitted_when_zero_and_echoed_when_set() {
    let zero = CaptureLaneLoopStats::from_tap(
        "core/correctness",
        &caduceus::review::engine::finder::FinderLoopStats::default(),
    );
    let zero_text = serde_json::to_string(&zero).expect("serialise zero row");
    assert!(
        !zero_text.contains("max_batch_width"),
        "zero width must omit the key: {zero_text}"
    );
    let set = CaptureLaneLoopStats::from_tap(
        "core/correctness",
        &caduceus::review::engine::finder::FinderLoopStats {
            max_batch_width: 4,
            ..caduceus::review::engine::finder::FinderLoopStats::default()
        },
    );
    let set_text = serde_json::to_string(&set).expect("serialise set row");
    assert!(
        set_text.contains("\"max_batch_width\":4"),
        "non-zero width must ride the wire: {set_text}"
    );
}

#[test]
fn duplicate_reads_stubbed_omitted_when_zero_and_echoed_when_set() {
    let zero = CaptureLaneLoopStats::from_tap(
        "core/correctness",
        &caduceus::review::engine::finder::FinderLoopStats::default(),
    );
    let zero_text = serde_json::to_string(&zero).expect("serialise zero row");
    assert!(
        !zero_text.contains("duplicate_reads_stubbed"),
        "zero count must omit the key: {zero_text}"
    );
    let parsed_legacy: CaptureLaneLoopStats =
        serde_json::from_str(&zero_text).expect("legacy row without key deserialises");
    assert_eq!(parsed_legacy.duplicate_reads_stubbed, 0);

    let set = CaptureLaneLoopStats::from_tap(
        "core/correctness",
        &caduceus::review::engine::finder::FinderLoopStats {
            duplicate_reads_stubbed: 3,
            ..caduceus::review::engine::finder::FinderLoopStats::default()
        },
    );
    let set_text = serde_json::to_string(&set).expect("serialise set row");
    assert!(
        set_text.contains("\"duplicate_reads_stubbed\":3"),
        "non-zero count must ride the wire: {set_text}"
    );
}

/// E20 (J-7d): both hash stamps populate on stamped captures —
/// the run-level template stamp from assembly (completed and
/// partial paths alike), the per-lane message stamp via the
/// tapped twin — as 64-char lowercase hex, lane-distinct for
/// the message hash and lane-invariant for the template hash.
#[test]
fn e20_hash_stamps_populated_on_assembled_captures() {
    use caduceus::review::engine::finder::{system_message_sha256, system_template_sha256};
    use caduceus::review::engine::lanes::{CORRECTNESS_LANE, LANES, SECURITY_LANE};

    fn assert_sha256_hex(value: &str, label: &str) {
        assert_eq!(value.len(), 64, "{label} is sha256 hex: {value:?}");
        assert!(
            value
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
            "{label} is lowercase hex: {value:?}"
        );
    }

    let template = system_template_sha256();
    assert_sha256_hex(&template, "template stamp");

    // Completed assembly stamps the template hash.
    let record = empty_record();
    assert_eq!(record.system_template_sha256, template);
    let text = serde_json::to_string(&record).expect("serialise record");
    assert!(
        text.contains(&format!("\"system_template_sha256\":\"{template}\"")),
        "template stamp rides the wire: {text}"
    );

    // Per-lane message stamps: tapped twin -> stats row, one
    // distinct hash per lane, never equal to the template hash.
    let mut seen: Vec<String> = Vec::new();
    for lane in LANES {
        let expected = system_message_sha256(lane);
        assert_sha256_hex(&expected, "message stamp");
        assert_ne!(expected, template, "message hash differs from template");
        assert!(
            !seen.contains(&expected),
            "message hashes are lane-distinct"
        );
        seen.push(expected.clone());
        let row = CaptureLaneLoopStats::from_tap(
            lane.id,
            &caduceus::review::engine::finder::FinderLoopStats {
                system_message_sha256: expected.clone(),
                ..caduceus::review::engine::finder::FinderLoopStats::default()
            },
        );
        assert_eq!(row.system_message_sha256, expected);
        let row_text = serde_json::to_string(&row).expect("serialise stats row");
        assert!(
            row_text.contains(&format!("\"system_message_sha256\":\"{expected}\"")),
            "message stamp rides the stats wire: {row_text}"
        );
    }
    assert_eq!(
        system_message_sha256(&CORRECTNESS_LANE),
        seen[0],
        "correctness lane hash is the first lane stamp"
    );
    assert_eq!(system_message_sha256(&SECURITY_LANE), seen[1]);
}

/// E21 (J-7d pre-stamp cohorts): rows without hash keys decode
/// to empty stamps (the value the aggregator segments as
/// `hash_unavailable`, never pooled with stamped rows) and
/// re-encode key-absent at default (skip-at-empty).
#[test]
fn e21_pre_stamp_cohorts_decode_empty_and_stay_absent() {
    use caduceus::review::engine::finder::system_template_sha256;

    // A stamped record with both hash keys stripped is the
    // pre-stamp cohort shape: empty on decode, absent on wire.
    let mut value = serde_json::to_value(empty_record()).expect("serialise record");
    strip_echo_keys(&mut value);
    let decoded: caduceus::review::engine::capture::CaptureRecord =
        serde_json::from_value(value).expect("pre-stamp payload reads");
    assert_eq!(decoded.system_template_sha256, "");
    let text = serde_json::to_string(&decoded).expect("serialise decoded");
    assert!(
        !text.contains("system_template_sha256"),
        "unstamped template stays absent: {text}"
    );
    assert!(
        !system_template_sha256().is_empty(),
        "stamped cohort hash is non-empty (distinct from pre-stamp)"
    );

    // Unstamped tap twin -> empty stats stamp, key absent.
    let row = CaptureLaneLoopStats::from_tap(
        "core/correctness",
        &caduceus::review::engine::finder::FinderLoopStats::default(),
    );
    assert_eq!(row.system_message_sha256, "");
    let row_text = serde_json::to_string(&row).expect("serialise stats row");
    assert!(
        !row_text.contains("system_message_sha256"),
        "unstamped message hash stays absent: {row_text}"
    );
}

/// E23 (PR-H5a minimal): assembled captures stamp the
/// assembling process's own binary digest (recomputed
/// independently here from `current_exe`) on both the
/// completed and partial paths; `image_digest` stays
/// `None` at assembly (host-stamped under OCI only, never
/// guessed). Pre-stamp rows decode `None` (E1 half above).
#[test]
fn e23_worker_binary_stamped_at_assembly() {
    use sha2::{Digest, Sha256};
    use std::io::Read;

    fn current_exe_sha256() -> String {
        let exe = std::env::current_exe().expect("current exe");
        let mut file = std::fs::File::open(&exe).expect("open current exe");
        let mut hasher = Sha256::new();
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let read = file.read(&mut buffer).expect("read current exe");
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        hex::encode(hasher.finalize())
    }

    let expected = current_exe_sha256();
    let record = empty_record();
    assert_eq!(
        record.worker_binary_sha256.as_deref(),
        Some(expected.as_str()),
        "completed assembly stamps the assembling binary"
    );
    assert_eq!(
        record.image_digest, None,
        "image digest is never guessed at assembly"
    );
    let text = serde_json::to_string(&record).expect("serialise record");
    assert!(
        text.contains(&format!("\"worker_binary_sha256\":\"{expected}\"")),
        "worker binary stamp rides the wire: {text}"
    );
    assert!(
        !text.contains("image_digest"),
        "unstamped image digest stays absent: {text}"
    );
}

/// A current record with provenance fields set round-trips
/// them; the same record with those keys stripped decodes with
/// the fields `None` (serde defaults, no version assumption).
#[test]
fn current_rows_decode_provenance_fields_absent_when_stripped() {
    let mut record = empty_record();
    record.image_repo_digest = Some(format!("registry.example/worker@sha256:{}", "c".repeat(64)));
    record.image_pin_digest = Some(format!("sha256:{}", "c".repeat(64)));
    record.execution_regime = Some("oci_binary".to_string());
    let text = serde_json::to_string(&record).expect("serialise record");
    assert!(
        text.contains(&format!(
            "\"capture_schema_version\":{CAPTURE_SCHEMA_VERSION}"
        )),
        "current stamp: {text}"
    );
    assert!(
        text.contains("\"image_repo_digest\""),
        "wire carries repo digest: {text}"
    );
    assert!(
        text.contains("\"image_pin_digest\""),
        "wire carries pin digest: {text}"
    );
    assert!(
        text.contains("\"execution_regime\":\"oci_binary\""),
        "wire carries regime: {text}"
    );
    let round: caduceus::review::engine::capture::CaptureRecord =
        serde_json::from_str(&text).expect("round trip");
    assert_eq!(round.image_repo_digest, record.image_repo_digest);
    assert_eq!(round.image_pin_digest, record.image_pin_digest);
    assert_eq!(round.execution_regime, record.execution_regime);

    let mut value = serde_json::to_value(&record).expect("serialise record");
    let object = value.as_object_mut().expect("record object");
    for key in ["image_repo_digest", "image_pin_digest", "execution_regime"] {
        assert!(object.remove(key).is_some(), "wire carries {key}");
    }
    let stripped: caduceus::review::engine::capture::CaptureRecord =
        serde_json::from_value(value).expect("stripped row decodes");
    assert_eq!(stripped.capture_schema_version, CAPTURE_SCHEMA_VERSION);
    assert_eq!(stripped.image_repo_digest, None);
    assert_eq!(stripped.image_pin_digest, None);
    assert_eq!(stripped.execution_regime, None);
}

/// A capture dir holding a future-schema record (and stamp)
/// refuses persists: `future_capture_schema`, stamp intact,
/// record retained byte-identical.
#[test]
fn future_schema_dir_refuses_persist() {
    let root = tempdir("capture-future-dir");
    let state = root.join("state");
    let dir = state.join(CAPTURE_DIR_NAME);
    std::fs::create_dir_all(&dir).expect("capture dir");
    let mut future = empty_record();
    future.capture_schema_version = CAPTURE_SCHEMA_VERSION + 1;
    let future_bytes = serde_json::to_vec(&future).expect("serialise future record");
    let future_path = dir.join(format!("run-{}.json", future.run_id));
    std::fs::write(&future_path, &future_bytes).expect("plant future record");
    std::fs::write(stamp_path(&dir), (CAPTURE_SCHEMA_VERSION + 1).to_string())
        .expect("seed future stamp");

    let outcome = persist_capture(&state, &empty_record(), "claim-future");
    assert!(
        matches!(outcome, CapturePersist::Skipped("future_capture_schema")),
        "future dir refuses the persist: {outcome:?}"
    );
    assert_eq!(
        std::fs::read_to_string(stamp_path(&dir)).expect("stamp readable"),
        (CAPTURE_SCHEMA_VERSION + 1).to_string(),
        "stamp intact after refusal"
    );
    assert_eq!(
        std::fs::read(&future_path).expect("future record retained"),
        future_bytes,
        "future record retained byte-identical (never deleted by code)"
    );
}

/// E29 (PR-H5a full): assembly leaves the host
/// provenance fields (repo/pin/regime) absent — a
/// capture carries only the assembling process's
/// stamps.
#[test]
fn e29_assemblies_leave_host_provenance_absent() {
    let record = empty_record();
    assert_eq!(record.image_repo_digest, None);
    assert_eq!(record.image_pin_digest, None);
    assert_eq!(record.execution_regime, None);
    let text = serde_json::to_string(&record).expect("serialise record");
    assert!(
        !text.contains("image_repo_digest"),
        "unstamped repo digest stays absent: {text}"
    );
    assert!(
        !text.contains("image_pin_digest"),
        "unstamped pin digest stays absent: {text}"
    );
    assert!(
        !text.contains("execution_regime"),
        "assembly never attests regime: {text}"
    );
}

#[test]
fn capture_join_uses_representative_identity_on_fingerprint_collision() {
    // Two captures from different lanes share the same fingerprint id
    // with different confidence and proposed severity; dedupe selected
    // the higher-confidence lane-B finding as representative. Capture
    // join must pick lane B's metadata, not first-in-lane-order lane A.
    let mut lane_a = finding(
        "f-collide",
        Severity::Warning,
        Category::Correctness,
        62,
        "lane A title",
        Some("src/a.rs"),
        Some(10),
        "core/correctness",
    );
    lane_a.evidence = vec![ev("src/a.rs", 10, "shared line")];
    let mut lane_b = finding(
        "f-collide",
        Severity::Blocking,
        Category::Correctness,
        93,
        "lane B title",
        Some("src/a.rs"),
        Some(10),
        "core/security",
    );
    lane_b.evidence = vec![ev("src/a.rs", 10, "shared line")];
    let cap_a = CandidateCapture {
        finding: lane_a.clone(),
        proposed_severity: Severity::Suggestion,
        finder_confidence: 62,
        evidence_resolved: false,
        downgraded: false,
    };
    let cap_b = CandidateCapture {
        finding: lane_b.clone(),
        proposed_severity: Severity::Blocking,
        finder_confidence: 93,
        evidence_resolved: true,
        downgraded: false,
    };
    let cluster = Cluster {
        representative: lane_b.clone(),
        members: vec![lane_a],
        static_tier: None,
    };
    let verified = outcome_verified(Verification::Confirmed, 95, "confirmed", true);
    let decision = decision_for(
        PreGate::Verifiable,
        Severity::Blocking,
        93,
        Some(verified.half),
        true,
        1,
        Category::Correctness,
    );
    let meta = meta();
    // Lane A appears first in `captures`, before representative Lane B.
    let finder = finder_outcome(vec![cap_a, cap_b], Vec::new());
    let record = assemble_capture(assembly(
        &meta,
        &finder,
        std::slice::from_ref(&cluster),
        std::slice::from_ref(&verified),
        std::slice::from_ref(&decision),
        &no_truncation(),
    ));
    let row = &record.clusters[0].representative;
    assert_eq!(row.source_finder, "core/security");
    assert_eq!(
        row.finder_confidence, 93,
        "must join lane B's confidence, not lane A's 62"
    );
    assert_eq!(
        row.proposed_severity,
        Severity::Blocking,
        "must join lane B's proposed severity, not lane A's Suggestion"
    );
    assert!(
        row.evidence_resolved,
        "must join lane B's evidence_resolved flag"
    );
}

#[test]
fn context_window_nudge_fired_omits_when_false_and_defaults_on_decode() {
    let stats = caduceus::review::engine::finder::FinderLoopStats::default();
    let row = CaptureLaneLoopStats::from_tap("core", &stats);
    let json = serde_json::to_value(&row).expect("serialize");
    assert!(
        json.get("context_window_nudge_fired").is_none(),
        "false must be omitted for wire compat"
    );
    let decoded: CaptureLaneLoopStats = serde_json::from_value(json).expect("decode legacy");
    assert!(!decoded.context_window_nudge_fired);

    let fired_stats = caduceus::review::engine::finder::FinderLoopStats {
        context_window_nudge_fired: true,
        ..Default::default()
    };
    let fired_row = CaptureLaneLoopStats::from_tap("core", &fired_stats);
    let fired_json = serde_json::to_value(&fired_row).expect("serialize fired");
    assert_eq!(
        fired_json.get("context_window_nudge_fired"),
        Some(&serde_json::json!(true))
    );
    let decoded_fired: CaptureLaneLoopStats =
        serde_json::from_value(fired_json).expect("decode fired");
    assert!(decoded_fired.context_window_nudge_fired);
}
