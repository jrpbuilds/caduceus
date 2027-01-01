//! Capture completeness, OCI coherence, and read-only
//! `caduceus review captures` query tests.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use chrono::Utc;

use caduceus::executor::oci_tail::{
    parse_worker_output_envelope_file, validate_capture_coherence, EnvelopeExpectation,
    WorkerOutputEnvelope,
};
use caduceus::review::engine::capture::{
    assemble_capture, compute_config_posture_sha256, confidence_band, persist_capture,
    query_captures, reconstruct_run_candidates, BandFilter, CaptureAssembly, CaptureCluster,
    CaptureFinderDrop, CaptureLaneLoopStats, CaptureLaneUsage, CaptureMember, CapturePersist,
    CapturePrepFacts, CaptureQueryFilter, CaptureRecord, CaptureRow, CaptureTruncated,
    ConfigPosture, DispositionFilter, LegWeightStamp, CAPTURE_DIR_NAME, CAPTURE_SCHEMA_VERSION,
    GATE_SIGNAL_CONFIDENCE_BANDS,
};
use caduceus::review::engine::dedupe::{Cluster, TruncatedClusters};
use caduceus::review::engine::finder::{
    CandidateCapture, CapturedDrop, FinderLoopStats, FinderOutcome, DROP_OFF_LANE, DROP_UNRESOLVED,
};
use caduceus::review::engine::prep::{AddedLine, ChangedFile, PrepBundle};
use caduceus::review::engine::static_analysis::{run_static, DROP_TEST_FIXTURE_SECRET};
use caduceus::review::engine::verifier::{SpanReadOutcome, VerifiedCluster};
use caduceus::review::gate::{
    gate, GateDecision, GateEvidence, GateInput, PreGate, VerifierHalf, PRODUCTION_BANDS,
};
use caduceus::review::{
    Category, Evidence, ExecutionStatus, Finding, GateStratum, Review, ReviewResult, RunMeta,
    Severity, TokenUsage, Verdict, Verification, VerifierOutcome, MAX_FINDING_BODY_BYTES,
};
use caduceus::review::{RepositoryId, ReviewTarget};

#[path = "../fixtures/mod.rs"]
mod fixtures;
use fixtures::tempdir;

const HOST_RUN_ID: &str = "01J00000000000000000000010";
const CAPTURE_RUN_ID_A: &str = "01J00000000000000000000020";
const CAPTURE_RUN_ID_B: &str = "01J00000000000000000000030";
const HEAD_SHA_A: &str = "abcdef0123456789abcdef0123456789abcdef01";
const HEAD_SHA_B: &str = "9876543210fedcba9876543210fedcba98765432";

fn sample_evidence(path: &str, line: u32) -> Evidence {
    Evidence {
        path: path.to_string(),
        line_start: line,
        line_end: line,
        snippet: "let x = 1;".to_string(),
    }
}

#[allow(clippy::too_many_arguments)]
fn sample_finding(
    id: &str,
    severity: Severity,
    category: Category,
    confidence: u8,
    title: &str,
    body: &str,
    path: &str,
    line: u32,
    source_finder: &str,
) -> Finding {
    Finding {
        id: id.to_string(),
        severity,
        category,
        confidence,
        title: title.to_string(),
        body: body.to_string(),
        path: Some(path.to_string()),
        line: Some(line),
        line_end: Some(line),
        symbol: None,
        evidence: vec![sample_evidence(path, line)],
        repro: None,
        remediation: None,
        source_finder: source_finder.to_string(),
        verifier: None,
        legacy: false,
        finder_confidence: Some(confidence),
        proposed_severity: None,
        gate: None,
    }
}

fn sample_meta() -> RunMeta {
    RunMeta {
        engine_version: "caduceus-engine-3".to_string(),
        finder_model: Some("finder-model".to_string()),
        verifier_model: Some("verifier-model".to_string()),
        synth_model: None,
        usage: Some(TokenUsage {
            prompt_tokens: Some(10),
            completion_tokens: Some(5),
            total_tokens: Some(15),
            ..Default::default()
        }),
        tool_calls: 1,
        degraded_reason: None,
        rubric_version: Some(3),
        gate_ran: true,
        migrated_from_schema_version: None,
        usage_calls_total: 1,
        usage_prompt_n: 1,
        usage_completion_n: 1,
        usage_total_n: 1,
        started_at: Some(Utc::now()),
        finished_at: Some(Utc::now()),
        lane_failures: Vec::new(),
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

fn verified_outcome(verdict: Verification, confidence: u8, rationale: &str) -> VerifiedCluster {
    VerifiedCluster {
        half: VerifierHalf::Outcome {
            verdict,
            confidence,
            category_agrees: true,
        },
        outcome: Some(VerifierOutcome {
            verdict,
            confidence,
            rationale: rationale.to_string(),
            category_agrees: true,
        }),
        attempts: 1,
        sends: 1,
        usage: Vec::new(),
        model_reported: Some("verifier-model".to_string()),
        span_read: SpanReadOutcome::Read,
        effort: None,
    }
}

fn sample_posture() -> ConfigPosture<'static> {
    ConfigPosture {
        budget_preset: "recommended",
        coverage_token_nudge: false,
        engine: "in_process",
        finder_model: "finder-model",
        gate_signal: GATE_SIGNAL_CONFIDENCE_BANDS,
        max_changed_files: 60,
        min_display_confidence: Some(40),
        saturation_clean_exit_guard: false,
        token_ceiling: 1_500_000,
        tool_batching: false,
        usd_ceiling_micro: None,
        verifier_model: "verifier-model",
    }
}

fn build_rich_capture(
    run_id: &str,
    repo: &str,
    pr: u64,
    head_sha: &str,
    secret: Option<&str>,
) -> CaptureRecord {
    let kept_rep = sample_finding(
        "f_kept_high",
        Severity::Blocking,
        Category::Correctness,
        85,
        "Nil dereference on empty queue",
        "Dereferences front element without checking empty. secret=TOPSECRET_VALUE_99",
        "src/queue.rs",
        42,
        "core/correctness",
    );
    let kept_member = sample_finding(
        "f_kept_absorbed",
        Severity::Warning,
        Category::Correctness,
        75,
        "Duplicate nil dereference",
        "absorbed duplicate body",
        "src/queue.rs",
        42,
        "core/security",
    );
    let low_rep = sample_finding(
        "f_drop_low",
        Severity::Suggestion,
        Category::Correctness,
        30,
        "Low-confidence style hint",
        "Maybe rename helper. sk-TESTLEAKTOKEN1234567890",
        "src/util.rs",
        12,
        "core/correctness",
    );
    let low_member = sample_finding(
        "f_drop_low_absorbed",
        Severity::Suggestion,
        Category::Correctness,
        25,
        "Absorbed low-confidence hint",
        "absorbed low body",
        "src/util.rs",
        12,
        "core/security",
    );
    let refuted_rep = sample_finding(
        "f_drop_refuted",
        Severity::Warning,
        Category::Security,
        65,
        "False positive SQLi",
        "Query uses bind parameters; refuted by verifier.",
        "src/db.rs",
        99,
        "core/security",
    );

    let clusters = vec![
        Cluster {
            representative: kept_rep.clone(),
            members: vec![kept_member],
            static_tier: None,
        },
        Cluster {
            representative: low_rep.clone(),
            members: vec![low_member],
            static_tier: None,
        },
        Cluster {
            representative: refuted_rep.clone(),
            members: Vec::new(),
            static_tier: None,
        },
    ];
    let verified = vec![
        verified_outcome(Verification::Confirmed, 90, "Confirmed bug"),
        verified_outcome(Verification::Uncertain, 35, "Weak signal"),
        verified_outcome(Verification::Refuted, 88, "Bound parameter"),
    ];
    let decisions: Vec<GateDecision> = clusters
        .iter()
        .zip(verified.iter())
        .map(|(cluster, ver)| {
            gate(
                &GateInput {
                    pre: PreGate::Verifiable,
                    effective_severity: cluster.representative.severity,
                    finder_confidence: cluster.representative.confidence,
                    verifier: Some(ver.half),
                    evidence: GateEvidence {
                        representative_resolved: true,
                        union_n: 1,
                    },
                    category: cluster.representative.category,
                },
                PRODUCTION_BANDS,
            )
        })
        .collect();

    let finder = FinderOutcome {
        captures: vec![
            CandidateCapture {
                finding: kept_rep,
                proposed_severity: Severity::Blocking,
                finder_confidence: 85,
                evidence_resolved: true,
                downgraded: false,
            },
            CandidateCapture {
                finding: low_rep,
                proposed_severity: Severity::Suggestion,
                finder_confidence: 30,
                evidence_resolved: true,
                downgraded: false,
            },
            CandidateCapture {
                finding: refuted_rep,
                proposed_severity: Severity::Warning,
                finder_confidence: 65,
                evidence_resolved: true,
                downgraded: false,
            },
        ],
        drops: vec![
            CapturedDrop {
                reason: DROP_UNRESOLVED,
                label: "Missing diff citation".to_string(),
                count: 1,
                source_finder: Some("core/correctness".to_string()),
                severity: Some(Severity::Warning),
                category: Some("correctness".to_string()),
                confidence: Some(55),
                path: Some("src/missing.rs".to_string()),
                line: Some(18),
            },
            CapturedDrop {
                reason: DROP_OFF_LANE,
                label: "Unsafe path and over-100 confidence".to_string(),
                count: 1,
                source_finder: Some("core/security".to_string()),
                severity: Some(Severity::Suggestion),
                category: Some("docs".to_string()),
                confidence: Some(150),
                path: Some("../etc/passwd".to_string()),
                line: Some(0),
            },
        ],
        usage_responses: vec![Some(TokenUsage {
            prompt_tokens: Some(10),
            completion_tokens: Some(5),
            total_tokens: Some(15),
            ..Default::default()
        })],
        model_used: "finder-model".to_string(),
        tool_calls: 1,
        degraded: None,
        suspect_decode_failures: 0,
        loop_stats: None,
    };
    let meta = sample_meta();
    let truncated = TruncatedClusters {
        count: 0,
        reason: "dedupe_cap_100",
    };
    let lane_usage = vec![CaptureLaneUsage {
        lane: "core/correctness".to_string(),
        model_used: "finder-model".to_string(),
        usage_responses: finder.usage_responses.clone(),
    }];
    let lane_loop_stats = vec![CaptureLaneLoopStats::from_tap(
        "core/correctness",
        &FinderLoopStats::default(),
    )];
    let posture_hash = compute_config_posture_sha256(&sample_posture());

    assemble_capture(CaptureAssembly {
        run_id: run_id.to_string(),
        meta_stamp: &meta,
        degraded: false,
        degraded_reason: None,
        finder_outcome: &finder,
        clusters: &clusters,
        verified: &verified,
        decisions: &decisions,
        truncated: &truncated,
        suspect_decode_failures: 0,
        secret,
        lane_usage: &lane_usage,
        lane_failures: &[],
        lane_skips: &[],
        lane_loop_stats: &lane_loop_stats,
        review_token_ceiling: 1_500_000,
        bucket_token_wall: 0,
        synth_outcome: Some("accepted".to_string()),
        synth_attempts: 1,
        ceiling_pre_gate: false,
        review_usd_ceiling_micro: 0,
        pooled_judged_micro_usd: 0,
        usd_unavailable_n: 0,
        prep_facts: CapturePrepFacts::default(),
        leg_weight_stage: "reporting".to_string(),
        leg_weight_stamp: LegWeightStamp::default(),
        synth_usage_responses: Vec::new(),
        budget_preset: "recommended".to_string(),
        pull_request: pr,
        head_sha: head_sha.to_string(),
        merge_base_sha: "0".repeat(40),
        prep_timings: None,
        verifier_ms: Some(12),
        synth_ms: Some(5),
        route_class: "https_public".to_string(),
        repository: repo.to_string(),
        config_posture_sha256: posture_hash,
        gate_signal: Some(GATE_SIGNAL_CONFIDENCE_BANDS.to_string()),
        coverage: None,
    })
}

fn write_config(state_dir: &Path) -> PathBuf {
    let yaml = format!(
        "state_dir: \"{}\"\npoll_interval_seconds: 3600\n\
         watched_repos:\n  - \"acme/widget\"\nsandbox:\n  image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n",
        state_dir.display()
    );
    let path = state_dir.join("config.yaml");
    fs::write(&path, yaml).expect("write config");
    path
}

fn run_cli(config: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_caduceus"))
        .env("CADUCEUS_CONFIG", config)
        .env_remove("RUST_LOG")
        .env_remove("CADUCEUS_GITHUB_TOKEN")
        .env_remove("GITHUB_TOKEN")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("spawn caduceus")
}

#[test]
fn full_scan_reconstruction_preserves_bodies_absorbed_members_and_enriched_drops() {
    let record = build_rich_capture(
        CAPTURE_RUN_ID_A,
        "acme/widget",
        42,
        HEAD_SHA_A,
        Some("TOPSECRET_VALUE_99"),
    );

    assert_eq!(record.capture_schema_version, CAPTURE_SCHEMA_VERSION);
    assert_eq!(record.repository, "acme/widget");
    assert_eq!(record.config_posture_sha256.len(), 64);
    assert_eq!(
        record.gate_signal.as_deref(),
        Some(GATE_SIGNAL_CONFIDENCE_BANDS)
    );
    assert_eq!(record.clusters.len(), 1);
    assert_eq!(record.dropped.len(), 2);
    assert_eq!(record.finder_drops.len(), 2);

    // Scrubbed body retained on both persisted and dropped rows.
    let kept_body = record.clusters[0]
        .representative
        .body
        .as_deref()
        .expect("kept body retained");
    assert!(kept_body.contains("Dereferences front element"));
    assert!(
        !kept_body.contains("TOPSECRET_VALUE_99"),
        "egress secret scrubbed from persisted body"
    );

    let low_row = record
        .dropped
        .iter()
        .find(|row| row.finding_id == "f_drop_low")
        .expect("<40 row captured in dropped");
    assert_eq!(low_row.gate_reason, "below_drop_band");
    assert_eq!(low_row.absorbed_members.len(), 1);
    assert_eq!(
        low_row.absorbed_members[0].finding_id,
        "f_drop_low_absorbed"
    );
    let low_body = low_row.body.as_deref().expect("dropped body retained");
    assert!(low_body.contains("Maybe rename helper"));
    assert!(
        !low_body.contains("sk-TESTLEAKTOKEN"),
        "credential pattern scrubbed from dropped body"
    );

    // Enriched finder_drops: safe path kept, unsafe path & >100 confidence & 0 line omitted.
    let unresolved = &record.finder_drops[0];
    assert_eq!(unresolved.reason, DROP_UNRESOLVED);
    assert_eq!(
        unresolved.source_finder.as_deref(),
        Some("core/correctness")
    );
    assert_eq!(unresolved.severity, Some(Severity::Warning));
    assert_eq!(unresolved.category.as_deref(), Some("correctness"));
    assert_eq!(unresolved.confidence, Some(55));
    assert_eq!(unresolved.path.as_deref(), Some("src/missing.rs"));
    assert_eq!(unresolved.line, Some(18));
    assert_eq!(unresolved.count, Some(1));

    let unsafe_drop = &record.finder_drops[1];
    assert_eq!(unsafe_drop.reason, DROP_OFF_LANE);
    assert_eq!(
        unsafe_drop.path, None,
        "traversal path omitted for OCI safety"
    );
    assert_eq!(unsafe_drop.confidence, None, ">100 confidence omitted");
    assert_eq!(unsafe_drop.line, None, "0-based line omitted");

    // Reconstruct every candidate in the run.
    let candidates = reconstruct_run_candidates(&record);
    assert_eq!(candidates.len(), 5);

    let persisted = candidates
        .iter()
        .find(|c| c.finding_id.as_deref() == Some("f_kept_high"))
        .expect("persisted candidate");
    assert_eq!(persisted.disposition, "persisted");
    assert_eq!(persisted.band.as_deref(), Some("high"));
    assert_eq!(persisted.verifier_verdict, Some(Verification::Confirmed));
    assert_eq!(persisted.absorbed_members.len(), 1);
    assert_eq!(persisted.absorbed_members[0].finding_id, "f_kept_absorbed");
    assert_eq!(persisted.finder_model.as_deref(), Some("finder-model"));
    assert_eq!(persisted.verifier_model.as_deref(), Some("verifier-model"));
    assert!(!persisted.system_template_sha256.is_empty());
    assert_eq!(
        persisted.config_posture_sha256,
        record.config_posture_sha256
    );
    assert_eq!(
        persisted.gate_signal.as_deref(),
        Some(GATE_SIGNAL_CONFIDENCE_BANDS)
    );

    let low = candidates
        .iter()
        .find(|c| c.finding_id.as_deref() == Some("f_drop_low"))
        .expect("low dropped candidate");
    assert_eq!(low.disposition, "dropped");
    assert_eq!(low.reason, "below_drop_band");
    assert_eq!(low.band.as_deref(), Some("low"));
    assert_eq!(low.absorbed_members.len(), 1);

    let refuted = candidates
        .iter()
        .find(|c| c.finding_id.as_deref() == Some("f_drop_refuted"))
        .expect("refuted candidate");
    assert_eq!(refuted.disposition, "dropped");
    assert_eq!(refuted.reason, "refuted");
    assert_eq!(refuted.verifier_verdict, Some(Verification::Refuted));

    // Posture hash determinism & sensitivity.
    let mut changed_posture = sample_posture();
    changed_posture.token_ceiling = 2_000_000;
    assert_eq!(
        compute_config_posture_sha256(&sample_posture()),
        record.config_posture_sha256
    );
    assert_ne!(
        compute_config_posture_sha256(&changed_posture),
        record.config_posture_sha256
    );
    assert_eq!(confidence_band(39), "low");
    assert_eq!(confidence_band(40), "mid");
    assert_eq!(confidence_band(69), "mid");
    assert_eq!(confidence_band(70), "high");
}

#[test]
fn legacy_schema_v1_capture_without_new_fields_decodes_and_queries_cleanly() {
    let dir = tempdir("capture-legacy-v1");
    let capture_dir = dir.join(CAPTURE_DIR_NAME);
    fs::create_dir_all(&capture_dir).expect("capture dir");

    // Minimal schema-1 payload omitting every optional additive field.
    let legacy_raw = format!(
        r#"{{
        "capture_schema_version": 1,
        "run_id": "{CAPTURE_RUN_ID_A}",
        "engine_version": "caduceus-engine-3",
        "rubric_version": 3,
        "gate_ran": true,
        "degraded": false,
        "started_at": null,
        "finished_at": null,
        "finder_usage_responses": [],
        "verifier_usage_responses": [],
        "suspect_decode_failures": 0,
        "truncated_clusters": {{ "count": 0, "reason": "dedupe_cap_100" }},
        "clusters": [],
        "dropped": [{{
            "finding_id": "legacy_drop",
            "source_finder": "core/correctness",
            "category": "correctness",
            "title": "Legacy low row",
            "path": "src/lib.rs",
            "line": 10,
            "line_end": 10,
            "symbol": null,
            "evidence": [],
            "proposed_severity": "suggestion",
            "effective_severity": "suggestion",
            "finder_confidence": 35,
            "evidence_resolved": true,
            "union_n": 0,
            "verifier": null,
            "verifier_error": null,
            "span_read": "not_attempted",
            "verify_attempts": 0,
            "verify_sends": 0,
            "verifier_model_reported": null,
            "verifier_effort": null,
            "gate_action": "drop",
            "gate_reason": "below_drop_band",
            "gate_secondary_reason": null,
            "gate_stratum": "gated",
            "persisted_severity": null,
            "persisted_confidence": null,
            "final_confidence": 35
        }}],
        "finder_drops": [{{
            "reason": "unresolved_evidence",
            "label": "legacy drop label"
        }}],
        "finder_lane_usage_responses": [],
        "finder_lane_loop_stats": [],
        "lane_failures": [],
        "lane_skips": [],
        "pooled_finder_tokens": 0,
        "dominant_finder_lane": null,
        "review_token_ceiling": 0,
        "bucket_token_wall": 0,
        "synth_outcome": null,
        "synth_attempts": 0,
        "ceiling_pre_gate": false,
        "review_usd_ceiling_micro": 0,
        "pooled_judged_micro_usd": 0,
        "pull_request": 17,
        "head_sha": "{HEAD_SHA_A}"
    }}"#
    );
    let legacy: serde_json::Value = serde_json::from_str(&legacy_raw).expect("valid legacy JSON");

    let decoded: CaptureRecord =
        serde_json::from_value(legacy.clone()).expect("legacy v1 payload decodes");
    assert!(decoded.repository.is_empty());
    assert!(decoded.config_posture_sha256.is_empty());
    assert_eq!(decoded.gate_signal, None);
    assert_eq!(decoded.dropped[0].body, None);
    assert!(decoded.dropped[0].absorbed_members.is_empty());
    assert_eq!(decoded.finder_drops[0].confidence, None);

    fs::write(
        capture_dir.join(format!("run-{CAPTURE_RUN_ID_A}.json")),
        serde_json::to_vec(&legacy).expect("serialize legacy"),
    )
    .expect("write legacy capture");
    fs::write(capture_dir.join("run-CORRUPT.json"), b"{not valid json")
        .expect("write corrupt capture");

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(
            capture_dir.join(format!("run-{CAPTURE_RUN_ID_A}.json")),
            capture_dir.join("run-01JSYMLINK0000000000000000.json"),
        )
        .expect("create symlinked capture");
    }

    let queried = query_captures(&dir, &CaptureQueryFilter::default());
    assert_eq!(queried.runs_scanned, 1);
    assert_eq!(queried.runs_matched, 1);
    #[cfg(unix)]
    assert_eq!(queried.unreadable_files, 2);
    #[cfg(not(unix))]
    assert_eq!(queried.unreadable_files, 1);
    assert_eq!(queried.total_matched, 2);
    assert_eq!(queried.counts.dropped, 1);
    assert_eq!(queried.counts.finder_drop, 1);
    assert_eq!(queried.candidates[0].band.as_deref(), Some("low"));
    assert_eq!(queried.candidates[1].band, None);
}

fn oci_fixture_pair() -> (ReviewResult, CaptureRecord) {
    let finding = sample_finding(
        "f_00000000000000000000000000000001",
        Severity::Warning,
        Category::Correctness,
        80,
        "OCI warning",
        "Container body with HOST_SECRET_TOKEN_XYZ",
        "src/main.rs",
        3,
        "core/correctness",
    );
    let result = ReviewResult {
        schema_version: 3,
        status: ExecutionStatus::Success,
        review: Some(Review {
            verdict: Verdict::Pass,
            summary: "ok".to_string(),
            findings: vec![finding.clone()],
        }),
        meta: sample_meta(),
    };
    let usage = TokenUsage {
        prompt_tokens: Some(10),
        completion_tokens: Some(5),
        total_tokens: Some(15),
        ..Default::default()
    };
    let mut stats = CaptureLaneLoopStats::from_tap("core/correctness", &FinderLoopStats::default());
    stats.finder_tokens = 15;
    let capture = CaptureRecord {
        capture_schema_version: CAPTURE_SCHEMA_VERSION,
        run_id: CAPTURE_RUN_ID_A.to_string(),
        review_run_id: String::new(),
        engine_version: result.meta.engine_version.clone(),
        rubric_version: result.meta.rubric_version,
        gate_ran: result.meta.gate_ran,
        degraded: false,
        degraded_reason: None,
        started_at: result.meta.started_at,
        finished_at: result.meta.finished_at,
        finder_usage_responses: vec![Some(usage.clone())],
        verifier_usage_responses: Vec::new(),
        suspect_decode_failures: 0,
        truncated_clusters: CaptureTruncated {
            count: 0,
            reason: "dedupe_cap_100".to_string(),
        },
        clusters: vec![CaptureCluster {
            representative: CaptureRow {
                finding_id: finding.id.clone(),
                source_finder: "core/correctness".to_string(),
                category: "correctness".to_string(),
                title: finding.title.clone(),
                body: Some(finding.body.clone()),
                path: finding.path.clone(),
                line: finding.line,
                line_end: finding.line_end,
                symbol: None,
                evidence: finding.evidence.clone(),
                proposed_severity: Severity::Warning,
                effective_severity: Severity::Warning,
                finder_confidence: 80,
                evidence_resolved: true,
                union_n: 1,
                verifier: None,
                verifier_error: None,
                span_read: SpanReadOutcome::NotAttempted,
                verify_attempts: 0,
                verify_sends: 0,
                verifier_model_reported: None,
                verifier_effort: None,
                gate_action: "persist".to_string(),
                gate_reason: "persist".to_string(),
                gate_secondary_reason: None,
                gate_stratum: Some(GateStratum::Gated),
                persisted_severity: Some(Severity::Warning),
                persisted_confidence: Some(80),
                final_confidence: Some(80),
                absorbed_members: Vec::new(),
            },
            members: Vec::new(),
            static_tier: None,
            representative_evidence_resolved: true,
            evidence_union_n: 1,
        }],
        dropped: vec![CaptureRow {
            finding_id: "f_00000000000000000000000000000002".to_string(),
            source_finder: "core/correctness".to_string(),
            category: "correctness".to_string(),
            title: "Dropped row".to_string(),
            body: Some("Dropped body HOST_SECRET_TOKEN_XYZ".to_string()),
            path: Some("src/drop.rs".to_string()),
            line: Some(7),
            line_end: Some(7),
            symbol: None,
            evidence: vec![sample_evidence("src/drop.rs", 7)],
            proposed_severity: Severity::Suggestion,
            effective_severity: Severity::Suggestion,
            finder_confidence: 30,
            evidence_resolved: true,
            union_n: 1,
            verifier: None,
            verifier_error: None,
            span_read: SpanReadOutcome::NotAttempted,
            verify_attempts: 0,
            verify_sends: 0,
            verifier_model_reported: None,
            verifier_effort: None,
            gate_action: "drop".to_string(),
            gate_reason: "below_drop_band".to_string(),
            gate_secondary_reason: None,
            gate_stratum: Some(GateStratum::Gated),
            persisted_severity: None,
            persisted_confidence: None,
            final_confidence: Some(30),
            absorbed_members: vec![CaptureMember {
                finding_id: "f_00000000000000000000000000000003".to_string(),
                source_finder: "core/security".to_string(),
                category: "correctness".to_string(),
                severity: Severity::Suggestion,
                confidence: 25,
                static_tier: None,
            }],
        }],
        finder_drops: vec![CaptureFinderDrop {
            reason: DROP_UNRESOLVED.to_string(),
            label: "Unresolved HOST_SECRET_TOKEN_XYZ".to_string(),
            source_finder: Some("core/correctness".to_string()),
            severity: Some(Severity::Warning),
            category: Some("correctness".to_string()),
            confidence: Some(60),
            path: Some("src/HOST_SECRET_TOKEN_XYZ.rs".to_string()),
            line: Some(5),
            count: Some(1),
        }],
        finder_lane_usage_responses: vec![CaptureLaneUsage {
            lane: "core/correctness".to_string(),
            model_used: "finder-model".to_string(),
            usage_responses: vec![Some(usage)],
        }],
        finder_lane_loop_stats: vec![stats],
        lane_failures: Vec::new(),
        lane_skips: Vec::new(),
        pooled_finder_tokens: 15,
        dominant_finder_lane: Some("core/correctness".to_string()),
        review_token_ceiling: 0,
        bucket_token_wall: 0,
        synth_outcome: Some("accepted".to_string()),
        synth_attempts: 1,
        ceiling_pre_gate: false,
        review_usd_ceiling_micro: 0,
        pooled_judged_micro_usd: 0,
        usd_unavailable_n: 0,
        changed_files: 1,
        reviewable_files: 1,
        total_churn: 10,
        priority_set_size: 1,
        sampled: false,
        leg_weight_stage: String::new(),
        leg_weight_stamp: LegWeightStamp::default(),
        synth_usage_responses: Vec::new(),
        budget_preset: "recommended".to_string(),
        pull_request: 42,
        head_sha: HEAD_SHA_A.to_string(),
        merge_base_sha: String::new(),
        prep_ms: None,
        prep_listing_ms: None,
        prep_fetch_ms: None,
        verifier_ms: None,
        synth_ms: None,
        route_class: String::new(),
        system_template_sha256: String::new(),
        worker_binary_sha256: None,
        image_digest: None,
        image_repo_digest: None,
        image_pin_digest: None,
        execution_regime: None,
        repository: "acme/widget".to_string(),
        config_posture_sha256: "a".repeat(64),
        gate_signal: Some(GATE_SIGNAL_CONFIDENCE_BANDS.to_string()),
        coverage: None,
    };
    (result, capture)
}

#[test]
fn oci_coherence_validates_new_fields_and_host_scrubs_row_bodies() {
    let (result, base_capture) = oci_fixture_pair();
    validate_capture_coherence(&result, &base_capture).expect("valid capture passes coherence");

    // Over-cap body rejects.
    let mut bad_body = base_capture.clone();
    bad_body.dropped[0].body = Some("x".repeat(MAX_FINDING_BODY_BYTES + 1));
    assert!(validate_capture_coherence(&result, &bad_body).is_err());

    // Duplicate finding_id in dropped.absorbed_members rejects.
    let mut dup_member = base_capture.clone();
    dup_member.dropped[0].absorbed_members[0].finding_id =
        "f_00000000000000000000000000000001".to_string();
    assert!(validate_capture_coherence(&result, &dup_member).is_err());

    // Non-empty representative.absorbed_members on a persisted cluster rejects.
    let mut persisted_absorbed = base_capture.clone();
    persisted_absorbed.clusters[0]
        .representative
        .absorbed_members
        .push(CaptureMember {
            finding_id: "f_00000000000000000000000000000004".to_string(),
            source_finder: "core/security".to_string(),
            category: "correctness".to_string(),
            severity: Severity::Warning,
            confidence: 70,
            static_tier: None,
        });
    assert!(validate_capture_coherence(&result, &persisted_absorbed).is_err());

    // Invalid finder_drop confidence > 100 rejects.
    let mut bad_conf = base_capture.clone();
    bad_conf.finder_drops[0].confidence = Some(101);
    assert!(validate_capture_coherence(&result, &bad_conf).is_err());

    // Invalid finder_drop path traversal rejects.
    let mut bad_path = base_capture.clone();
    bad_path.finder_drops[0].path = Some("../etc/passwd".to_string());
    assert!(validate_capture_coherence(&result, &bad_path).is_err());

    // Invalid config_posture_sha256 rejects.
    let mut bad_hash = base_capture.clone();
    bad_hash.config_posture_sha256 = "not-a-sha256".to_string();
    assert!(validate_capture_coherence(&result, &bad_hash).is_err());

    // Invalid gate_signal (empty) rejects.
    let mut bad_signal = base_capture.clone();
    bad_signal.gate_signal = Some(String::new());
    assert!(validate_capture_coherence(&result, &bad_signal).is_err());

    // Host-side intake scrubs host secret from persisted body, dropped body, and drop path/label.
    let dir = tempdir("oci-host-scrub-body");
    let envelope_path = dir.join("worker-result.json");
    let envelope = WorkerOutputEnvelope {
        schema_version: 3,
        run_id: HOST_RUN_ID.to_string(),
        head_sha: HEAD_SHA_A.to_string(),
        result,
        capture: serde_json::to_value(&base_capture).expect("serialize capture"),
    };
    fs::write(
        &envelope_path,
        serde_json::to_vec(&envelope).expect("serialize envelope"),
    )
    .expect("write envelope");

    let validated = parse_worker_output_envelope_file(
        &envelope_path,
        &EnvelopeExpectation {
            run_id: HOST_RUN_ID,
            head_sha: HEAD_SHA_A,
            secret: Some("HOST_SECRET_TOKEN_XYZ"),
        },
    )
    .expect("envelope validates");
    let persisted_body = validated.capture.clusters[0]
        .representative
        .body
        .as_deref()
        .expect("persisted body present");
    assert!(!persisted_body.contains("HOST_SECRET_TOKEN_XYZ"));
    let dropped_body = validated.capture.dropped[0]
        .body
        .as_deref()
        .expect("dropped body present");
    assert!(!dropped_body.contains("HOST_SECRET_TOKEN_XYZ"));
    let drop_path = validated.capture.finder_drops[0]
        .path
        .as_deref()
        .expect("safe scrubbed drop path preserved");
    assert!(!drop_path.contains("HOST_SECRET_TOKEN_XYZ"));
}

#[test]
fn cli_review_captures_filters_renders_and_is_read_only() {
    let dir = tempdir("cli-review-captures");
    let config = write_config(&dir);

    let rec_a = build_rich_capture(CAPTURE_RUN_ID_A, "Acme/Widget", 42, HEAD_SHA_A, None);
    let rec_b = build_rich_capture(CAPTURE_RUN_ID_B, "Other/Repo", 7, HEAD_SHA_B, None);
    assert!(matches!(
        persist_capture(&dir, &rec_a, "01JREVIEWCLAIM00000000000A"),
        CapturePersist::Written(_)
    ));
    assert!(matches!(
        persist_capture(&dir, &rec_b, "01JREVIEWCLAIM00000000000B"),
        CapturePersist::Written(_)
    ));

    // Hold daemon.lock to prove `review captures` is read-only and lock-free.
    let _lock = caduceus::DaemonLock::try_acquire(&dir)
        .expect("acquire daemon lock")
        .expect("lock available");

    // 1. JSON query filtered by repo (case-insensitive) + pr + sha prefix.
    let out = run_cli(
        &config,
        &[
            "review",
            "captures",
            "--repo",
            "acme/widget",
            "--pr",
            "42",
            "--sha",
            "abcdef01",
            "--json",
        ],
    );
    assert!(
        out.status.success(),
        "cli failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let env: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid JSON envelope");
    assert_eq!(env["schema"], "review/1.0");
    assert_eq!(env["payload"]["runs_scanned"], 2);
    assert_eq!(env["payload"]["runs_matched"], 1);
    assert_eq!(env["payload"]["total_matched"], 5);
    assert_eq!(env["payload"]["counts"]["persisted"], 1);
    assert_eq!(env["payload"]["counts"]["dropped"], 2);
    assert_eq!(env["payload"]["counts"]["finder_drop"], 2);
    assert_eq!(env["payload"]["counts"]["absorbed_members"], 2);

    // 2. Filter by queue claim review_run_id + disposition=dropped + band=low + reason=below_drop_band.
    let out = run_cli(
        &config,
        &[
            "review",
            "captures",
            "--run-id",
            "01JREVIEWCLAIM00000000000A",
            "--disposition",
            "dropped",
            "--band",
            "low",
            "--reason",
            "below_drop_band",
            "--json",
        ],
    );
    assert!(out.status.success());
    let env: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    let cands = env["payload"]["candidates"].as_array().expect("candidates");
    assert_eq!(cands.len(), 1);
    assert_eq!(cands[0]["finding_id"], "f_drop_low");
    assert_eq!(cands[0]["band"], "low");
    assert_eq!(
        cands[0]["absorbed_members"][0]["finding_id"],
        "f_drop_low_absorbed"
    );

    // 3. Filter disposition=finder_drop + band=mid.
    let out = run_cli(
        &config,
        &[
            "review",
            "captures",
            "--run-id",
            CAPTURE_RUN_ID_B,
            "--disposition",
            "finder_drop",
            "--band",
            "mid",
            "--json",
        ],
    );
    assert!(out.status.success());
    let env: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    let cands = env["payload"]["candidates"].as_array().expect("candidates");
    assert_eq!(cands.len(), 1);
    assert_eq!(cands[0]["reason"], "unresolved_evidence");
    assert_eq!(cands[0]["confidence"], 55);

    // 4. --limit truncates candidates while reporting total_matched.
    let out = run_cli(&config, &["review", "captures", "--limit", "2", "--json"]);
    assert!(out.status.success());
    let env: serde_json::Value = serde_json::from_slice(&out.stdout).expect("valid JSON");
    assert_eq!(env["payload"]["total_matched"], 10);
    assert_eq!(env["payload"]["truncated"], true);
    assert_eq!(
        env["payload"]["candidates"]
            .as_array()
            .expect("array")
            .len(),
        2
    );

    // 5. Human output renders header, counts, and table rows cleanly.
    let out = run_cli(
        &config,
        &[
            "review",
            "captures",
            "--repo",
            "acme/widget",
            "--limit",
            "3",
        ],
    );
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("caduceus review captures"));
    assert!(stdout.contains("runs: 1/2 matched"));
    assert!(stdout.contains("showing 3 of 5"));
    assert!(stdout.contains("f_kept_high") || stdout.contains("Nil dereference"));
    assert!(stdout.contains("below_drop_band"));

    // 6. Programmatic query API filters match CLI filters.
    let api_res = query_captures(
        &dir,
        &CaptureQueryFilter {
            repo: Some("other/repo".to_string()),
            disposition: DispositionFilter::Persisted,
            band: BandFilter::High,
            ..CaptureQueryFilter::default()
        },
    );
    assert_eq!(api_res.total_matched, 1);
    assert_eq!(api_res.candidates[0].run_id, CAPTURE_RUN_ID_B);
}

/// End-to-end: a static-lane security hit on a test/fixture path
/// flows from `run_static`'s `suppressed_drops` through the
/// engine's drop merge into `CaptureRecord.finder_drops`, then is
/// queryable via `query_captures` with
/// `DispositionFilter::FinderDrop` + reason filter.
#[test]
fn test_fixture_secret_suppression_flows_to_capture_query() {
    let dir = tempdir("test-fixture-secret-capture-query");

    // Build a prep bundle with a dummy credential on a test path.
    let bundle = PrepBundle {
        schema_version: 1,
        target: ReviewTarget {
            repository: RepositoryId {
                owner: "acme".to_string(),
                repo: "widget".to_string(),
            },
            pull_request: 42,
            head_sha: HEAD_SHA_A.to_string(),
            base_sha: "b".repeat(40),
            base_ref: "main".to_string(),
            merge_base: "c".repeat(40),
        },
        pr_title: String::new(),
        pr_body: String::new(),
        discussion: String::new(),
        changed_files: vec![ChangedFile {
            path: "tests/creds_test.rs".to_string(),
            orig_path: None,
            status: 'M',
            diff: String::new(),
            added_lines: vec![AddedLine {
                line: 7,
                text: "let password = \"hunter2hunter2\";".to_string(),
            }],
        }],
        skipped_files: vec![],
        prior_findings: vec![],
    };

    // Run the static lane: the test-path secret is suppressed.
    let static_report = run_static(&bundle);
    assert!(
        static_report.findings.is_empty(),
        "test-path secret must not produce findings"
    );
    assert_eq!(static_report.suppressed_drops.len(), 1);
    let suppressed = &static_report.suppressed_drops[0];
    assert_eq!(suppressed.reason, DROP_TEST_FIXTURE_SECRET);

    // Simulate the engine wiring: merge suppressed_drops into the
    // finder outcome's drops (this is what mod.rs does).
    let finder = FinderOutcome {
        captures: Vec::new(),
        drops: static_report.suppressed_drops.clone(),
        usage_responses: Vec::new(),
        model_used: "finder-model".to_string(),
        tool_calls: 0,
        degraded: None,
        suspect_decode_failures: 0,
        loop_stats: None,
    };

    // Assemble a minimal capture record around the finder outcome.
    let meta = sample_meta();
    let clusters: Vec<Cluster> = Vec::new();
    let verified: Vec<VerifiedCluster> = Vec::new();
    let decisions: Vec<GateDecision> = Vec::new();
    let truncated = TruncatedClusters {
        count: 0,
        reason: "dedupe_cap_100",
    };
    let posture_hash = compute_config_posture_sha256(&sample_posture());

    let record = assemble_capture(CaptureAssembly {
        run_id: CAPTURE_RUN_ID_A.to_string(),
        meta_stamp: &meta,
        degraded: false,
        degraded_reason: None,
        finder_outcome: &finder,
        clusters: &clusters,
        verified: &verified,
        decisions: &decisions,
        truncated: &truncated,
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
        leg_weight_stage: "reporting".to_string(),
        leg_weight_stamp: LegWeightStamp::default(),
        synth_usage_responses: Vec::new(),
        budget_preset: "recommended".to_string(),
        pull_request: 42,
        head_sha: HEAD_SHA_A.to_string(),
        merge_base_sha: "c".repeat(40),
        prep_timings: None,
        verifier_ms: None,
        synth_ms: None,
        route_class: "https_public".to_string(),
        repository: "acme/widget".to_string(),
        config_posture_sha256: posture_hash,
        gate_signal: Some(GATE_SIGNAL_CONFIDENCE_BANDS.to_string()),
        coverage: None,
    });

    // The suppressed drop must be in finder_drops.
    assert_eq!(record.finder_drops.len(), 1);
    let drop = &record.finder_drops[0];
    assert_eq!(drop.reason, DROP_TEST_FIXTURE_SECRET);
    assert_eq!(
        drop.source_finder.as_deref(),
        Some("static:core/credential-assignment")
    );
    assert_eq!(drop.path.as_deref(), Some("tests/creds_test.rs"));
    assert_eq!(drop.line, Some(7));

    // Persist and query back through the read path.
    assert!(matches!(
        persist_capture(&dir, &record, "01JREVIEWCLAIM00000000000A"),
        CapturePersist::Written(_)
    ));

    let result = query_captures(
        &dir,
        &CaptureQueryFilter {
            disposition: DispositionFilter::FinderDrop,
            reason: Some(DROP_TEST_FIXTURE_SECRET.to_string()),
            ..CaptureQueryFilter::default()
        },
    );
    assert_eq!(result.runs_scanned, 1);
    assert_eq!(result.runs_matched, 1);
    assert_eq!(result.total_matched, 1);
    assert_eq!(result.counts.finder_drop, 1);
    assert_eq!(result.candidates.len(), 1);

    let candidate = &result.candidates[0];
    assert_eq!(candidate.disposition, "finder_drop");
    assert_eq!(candidate.reason, DROP_TEST_FIXTURE_SECRET);
    assert_eq!(
        candidate.source_finder.as_deref(),
        Some("static:core/credential-assignment")
    );
    assert_eq!(candidate.path.as_deref(), Some("tests/creds_test.rs"));
    assert_eq!(candidate.line, Some(7));
    assert_eq!(candidate.category.as_deref(), Some("security"));
    assert_eq!(candidate.severity, Some(Severity::Warning));
    assert_eq!(candidate.confidence, Some(85));
}
