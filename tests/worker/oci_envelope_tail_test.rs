//! Host-tail intake pins (BH-E / BH-CAP / BH-F /
//! BH-P / BH-PREP): the
//! container-written result envelope is untrusted input.
//! Every hostile mutation rejects before anything
//! persists; the valid base envelope intakes, re-scrubs,
//! and persists exactly one capture.
//!
//! Universal rejection assertion: typed `Err` (no panic),
//! and the state capture dir gains no `run-*.json`.

use std::path::{Path, PathBuf};

use caduceus::executor::oci_tail::{
    check_gate_signal_skew, parse_worker_output_envelope_file, persist_envelope_capture,
    validate_capture_coherence, write_prep_input_envelope, EnvelopeExpectation, ValidatedEnvelope,
    WorkerBudgetsWire, WorkerInputEnvelope, WorkerOutputEnvelope, WorkerVoiceWire,
    MAX_ENVELOPE_FILE_BYTES, PREP_INPUT_FILE_NAME,
};
use caduceus::infra::error::CaduceusError;
use caduceus::orchestration::{classify_error, FailureClass};
use caduceus::review::engine::capture::{
    CaptureCluster, CaptureLaneLoopStats, CaptureLaneUsage, CapturePersist, CaptureRecord,
    CaptureRow, CaptureTruncated, CAPTURE_DIR_NAME, CAPTURE_SCHEMA_VERSION,
};
use caduceus::review::engine::capture::{CaptureLoopBreakReason, CaptureStallNudgeOutcome};
use caduceus::review::engine::prep::{PrepBundle, PREP_BUNDLE_SCHEMA_VERSION};
use caduceus::review::engine::verifier::SpanReadOutcome;
use caduceus::review::{
    Category, CoverageMeta, Evidence, ExecutionStatus, Finding, GateStratum, LaneFailureRecord,
    RepositoryId, Review, ReviewResult, ReviewTarget, RunMeta, Severity, TokenUsage, Verdict,
    MAX_FINDING_PATH_BYTES,
};

use crate::fixtures;

use fixtures::tempdir;

const HOST_RUN_ID: &str = "run-host-1";
const HEAD_SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const FINDING_ID: &str = "f_0123456789abcdef0123456789abcdef";
const CAPTURE_RUN_ID: &str = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
const HOST_SECRET: &str = "HOSTSECRET-SENTINEL";

fn ts(seconds: i64) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::from_timestamp(seconds, 0).expect("timestamp")
}

fn usage() -> TokenUsage {
    TokenUsage {
        prompt_tokens: Some(10),
        completion_tokens: Some(5),
        total_tokens: Some(15),
        ..Default::default()
    }
}

fn lane_failure() -> LaneFailureRecord {
    LaneFailureRecord {
        lane: "core/correctness".to_string(),
        class: "worker".to_string(),
        message: "lane blew up".to_string(),
    }
}

fn meta() -> RunMeta {
    RunMeta {
        engine_version: "test-engine-1".to_string(),
        finder_model: Some("finder-model".to_string()),
        verifier_model: Some("verifier-model".to_string()),
        synth_model: None,
        usage: None,
        tool_calls: 1,
        started_at: Some(ts(1_700_000_000)),
        finished_at: Some(ts(1_700_000_060)),
        migrated_from_schema_version: None,
        rubric_version: Some(2),
        gate_ran: true,
        lane_failures: vec![lane_failure()],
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

fn evidence() -> Evidence {
    Evidence {
        path: "src/main.rs".to_string(),
        line_start: 3,
        line_end: 3,
        snippet: "let x = 1;".to_string(),
    }
}

fn finding() -> Finding {
    Finding {
        id: FINDING_ID.to_string(),
        severity: Severity::Warning,
        category: Category::Correctness,
        confidence: 80,
        title: "A warning".to_string(),
        body: "body".to_string(),
        path: Some("src/main.rs".to_string()),
        line: Some(3),
        line_end: Some(3),
        symbol: None,
        evidence: vec![evidence()],
        repro: None,
        remediation: None,
        source_finder: "core/correctness".to_string(),
        verifier: None,
        legacy: false,
        finder_confidence: None,
        proposed_severity: None,
        gate: None,
    }
}

fn result() -> ReviewResult {
    ReviewResult {
        schema_version: 3,
        status: ExecutionStatus::Success,
        review: Some(Review {
            verdict: Verdict::Pass,
            summary: "looks fine".to_string(),
            findings: vec![finding()],
        }),
        meta: meta(),
    }
}

fn capture_row() -> CaptureRow {
    CaptureRow {
        finding_id: FINDING_ID.to_string(),
        source_finder: "core/correctness".to_string(),
        category: "correctness".to_string(),
        title: "A warning".to_string(),
        body: None,
        path: Some("src/main.rs".to_string()),
        line: Some(3),
        line_end: Some(3),
        symbol: None,
        evidence: vec![evidence()],
        proposed_severity: Severity::Warning,
        effective_severity: Severity::Warning,
        finder_confidence: 80,
        evidence_resolved: false,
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
    }
}

fn loop_stats() -> CaptureLaneLoopStats {
    CaptureLaneLoopStats {
        lane: "core/correctness".to_string(),
        rounds_run: 1,
        executed_calls: 1,
        stubbed_calls: 0,
        break_reason: CaptureLoopBreakReason::Clean,
        first_repeat_round: None,
        first_strike_round: None,
        repeat_pairs_distinct: 0,
        repeat_events_total: 0,
        max_pair_occurrences: 0,
        strikes_earned_total: 0,
        stall_nudge_fired: false,
        stall_nudge_outcome: CaptureStallNudgeOutcome::NotFired,
        diet_excuses_taken: 0,
        evidence_keys_distinct: 0,
        paths_read_distinct: 0,
        searches_with_hits_distinct: 0,
        results_empty_or_error: 0,
        results_truncated: 0,
        token_nudge_50_fired: false,
        token_nudge_80_fired: false,
        context_window_nudge_fired: false,
        pool_nudge_fired: false,
        coverage_token_nudge_35_fired: false,
        coverage_token_nudge_65_fired: false,
        saturation_guard_fired: false,
        final_pass_ran: false,
        forced_final_fallback_used: false,
        final_pass_completion_tokens: None,
        // countable(usage()) == total_tokens == 15.
        finder_tokens: 15,
        examined_priority_count: 0,
        cache_read_tokens: 0,
        input_leg_tokens: 0,
        tool_exec_ms: None,
        model_send_ms: None,
        batch_saving_ms: None,
        tool_rounds: 0,
        max_batch_width: 0,
        duplicate_reads_stubbed: 0,
        peak_prompt_tokens: 0,
        system_message_sha256: String::new(),
    }
}

fn capture() -> CaptureRecord {
    let meta = meta();
    CaptureRecord {
        capture_schema_version: CAPTURE_SCHEMA_VERSION,
        run_id: CAPTURE_RUN_ID.to_string(),
        review_run_id: String::new(),
        engine_version: meta.engine_version.clone(),
        rubric_version: meta.rubric_version,
        gate_ran: meta.gate_ran,
        degraded: false,
        degraded_reason: meta.degraded_reason.clone(),
        started_at: meta.started_at,
        finished_at: meta.finished_at,
        finder_usage_responses: vec![Some(usage())],
        verifier_usage_responses: Vec::new(),
        suspect_decode_failures: 0,
        truncated_clusters: CaptureTruncated {
            count: 0,
            reason: "dedupe_cap_100".to_string(),
        },
        clusters: vec![CaptureCluster {
            representative: capture_row(),
            members: Vec::new(),
            static_tier: None,
            representative_evidence_resolved: false,
            evidence_union_n: 1,
        }],
        dropped: Vec::new(),
        finder_drops: Vec::new(),
        finder_lane_usage_responses: vec![CaptureLaneUsage {
            lane: "core/correctness".to_string(),
            model_used: "finder-model".to_string(),
            usage_responses: vec![Some(usage())],
        }],
        finder_lane_loop_stats: vec![loop_stats()],
        lane_failures: meta.lane_failures.clone(),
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
        changed_files: 0,
        reviewable_files: 0,
        total_churn: 0,
        priority_set_size: 0,
        sampled: false,
        leg_weight_stage: String::new(),
        leg_weight_stamp: caduceus::review::engine::capture::LegWeightStamp::default(),
        synth_usage_responses: Vec::new(),
        budget_preset: String::new(),
        pull_request: 0,
        head_sha: String::new(),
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
        repository: String::new(),
        config_posture_sha256: String::new(),
        gate_signal: None,
        coverage: None,
    }
}

fn envelope_value() -> serde_json::Value {
    serde_json::to_value(WorkerOutputEnvelope {
        schema_version: 3,
        run_id: HOST_RUN_ID.to_string(),
        head_sha: HEAD_SHA.to_string(),
        result: result(),
        capture: serde_json::to_value(capture()).expect("serialize capture"),
    })
    .expect("serialize base envelope")
}

fn expectation(secret: Option<&str>) -> EnvelopeExpectation<'_> {
    EnvelopeExpectation {
        run_id: HOST_RUN_ID,
        head_sha: HEAD_SHA,
        secret,
    }
}

fn write_envelope(dir: &Path, value: &serde_json::Value) -> PathBuf {
    std::fs::create_dir_all(dir).expect("mkdir envelope dir");
    let path = dir.join("worker-result.json");
    std::fs::write(&path, serde_json::to_string(value).expect("serialize"))
        .expect("write envelope");
    path
}

fn write_bytes(dir: &Path, bytes: &[u8]) -> PathBuf {
    std::fs::create_dir_all(dir).expect("mkdir envelope dir");
    let path = dir.join("worker-result.json");
    std::fs::write(&path, bytes).expect("write envelope bytes");
    path
}

/// The production seam per_review uses: intake, then persist.
fn intake_and_persist(
    state_dir: &Path,
    envelope_path: &Path,
    secret: Option<&str>,
) -> Result<PathBuf, CaduceusError> {
    let validated: ValidatedEnvelope =
        parse_worker_output_envelope_file(envelope_path, &expectation(secret))?;
    match persist_envelope_capture(
        state_dir,
        &validated.capture,
        HOST_RUN_ID,
        "",
        None,
        None,
        None,
        None,
        None,
        None,
    ) {
        CapturePersist::Written(path) => Ok(path),
        CapturePersist::Skipped(reason) => Err(CaduceusError::Config(format!(
            "capture persist skipped: {reason}"
        ))),
    }
}

fn capture_files(state_dir: &Path) -> Vec<PathBuf> {
    let dir = state_dir.join(CAPTURE_DIR_NAME);
    match std::fs::read_dir(&dir) {
        Ok(entries) => entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("run-") && n.ends_with(".json"))
            })
            .collect(),
        Err(_) => Vec::new(),
    }
}

fn assert_rejected(dir: &Path, value: &serde_json::Value) {
    std::fs::create_dir_all(dir).expect("mkdir");
    let path = write_envelope(dir, value);
    let state = dir.join("state");
    std::fs::create_dir_all(&state).expect("mkdir state");
    let outcome = intake_and_persist(&state, &path, None);
    assert!(
        outcome.is_err(),
        "hostile envelope must reject, got {outcome:?}"
    );
    assert!(
        capture_files(&state).is_empty(),
        "rejection must persist no capture"
    );
}

#[test]
fn valid_base_envelope_intakes_and_persists_one_capture() {
    let dir = tempdir("oci-tail-valid");
    let path = write_envelope(&dir, &envelope_value());
    let state = dir.join("state");
    std::fs::create_dir_all(&state).expect("mkdir state");
    let persisted = intake_and_persist(&state, &path, None).expect("valid base intakes");
    let expected_name = format!("run-{CAPTURE_RUN_ID}.json");
    assert_eq!(
        persisted.file_name().and_then(|n| n.to_str()),
        Some(expected_name.as_str())
    );
    assert_eq!(capture_files(&state), vec![persisted.clone()]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&persisted)
            .expect("stat capture")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "capture persists 0600");
    }
    // Persisted bytes re-parse to the stamped capture.
    let mut expected = capture();
    expected.review_run_id = HOST_RUN_ID.to_string();
    // PR-H5a full (E26): the envelope seam stamps the regime.
    expected.execution_regime = Some("oci_binary".to_string());
    let stored: CaptureRecord =
        serde_json::from_slice(&std::fs::read(&persisted).expect("read capture"))
            .expect("capture re-parses");
    assert_eq!(
        serde_json::to_value(&stored).expect("stored value"),
        serde_json::to_value(&expected).expect("expected value")
    );
}

#[test]
fn replay_of_same_envelope_is_idempotent() {
    let dir = tempdir("oci-tail-replay");
    let path = write_envelope(&dir, &envelope_value());
    let state = dir.join("state");
    std::fs::create_dir_all(&state).expect("mkdir state");
    let first = intake_and_persist(&state, &path, None).expect("first intake");
    let first_bytes = std::fs::read(&first).expect("read first");
    let second = intake_and_persist(&state, &path, None).expect("replay intake");
    assert_eq!(first, second);
    assert_eq!(std::fs::read(&second).expect("read second"), first_bytes);
    assert_eq!(capture_files(&state).len(), 1);
}

#[test]
fn colliding_capture_run_id_never_overwrites_prior_record() {
    let dir = tempdir("oci-tail-collision");
    let state = dir.join("state");
    std::fs::create_dir_all(&state).expect("mkdir state");
    let path = write_envelope(&dir, &envelope_value());
    let persisted = intake_and_persist(&state, &path, None).expect("first intake");
    let prior_bytes = std::fs::read(&persisted).expect("read prior");

    let mut impostor = capture();
    impostor.synth_attempts = 99;
    match persist_envelope_capture(
        &state,
        &impostor,
        HOST_RUN_ID,
        "",
        None,
        None,
        None,
        None,
        None,
        None,
    ) {
        CapturePersist::Skipped("capture_run_id_collision") => {}
        other => panic!("expected collision skip, got {other:?}"),
    }
    assert_eq!(
        std::fs::read(&persisted).expect("read after collision"),
        prior_bytes,
        "prior capture bytes unchanged"
    );
}

#[test]
fn envelope_version_layer_rejections() {
    let dir = tempdir("oci-tail-version");
    // BH-E1: outer schema_version missing.
    let mut value = envelope_value();
    value
        .as_object_mut()
        .expect("object")
        .remove("schema_version");
    assert_rejected(&dir.join("e1"), &value);
    // BH-E2: future version rejects as unsupported (typed).
    let mut future = envelope_value();
    future["schema_version"] = serde_json::json!(99);
    let path = write_envelope(&dir.join("e2"), &future);
    match parse_worker_output_envelope_file(&path, &expectation(None)) {
        Err(CaduceusError::ReviewSchemaVersion {
            found: 99,
            supported: 3,
        }) => {}
        other => panic!("future version must be typed unsupported, got {other:?}"),
    }
    // BH-E2: string and float versions reject.
    let mut stringy = envelope_value();
    stringy["schema_version"] = serde_json::json!("3");
    assert_rejected(&dir.join("e2s"), &stringy);
    let mut floaty = envelope_value();
    floaty["schema_version"] = serde_json::json!(3.0);
    assert_rejected(&dir.join("e2f"), &floaty);
    // BH-E4: inner v2 substituted for v3 rejects.
    let mut inner2 = envelope_value();
    inner2["result"]["schema_version"] = serde_json::json!(2);
    assert_rejected(&dir.join("e4"), &inner2);
    // BH-E5: inner result missing rejects.
    let mut no_inner = envelope_value();
    no_inner.as_object_mut().expect("object").remove("result");
    assert_rejected(&dir.join("e5"), &no_inner);
}

#[test]
fn unknown_fields_and_nulls_reject() {
    let dir = tempdir("oci-tail-shape");
    // BH-E6: unknown fields at every layer.
    let mut top = envelope_value();
    top["admin"] = serde_json::json!(true);
    assert_rejected(&dir.join("top"), &top);
    let mut in_result = envelope_value();
    in_result["result"]["admin"] = serde_json::json!(true);
    assert_rejected(&dir.join("result"), &in_result);
    let mut in_capture = envelope_value();
    in_capture["capture"]["admin"] = serde_json::json!(true);
    assert_rejected(&dir.join("capture"), &in_capture);
    // Unknown field smuggled into a CaptureRow rejects under deny_unknown_fields.
    let mut smuggled = envelope_value();
    smuggled["capture"]["clusters"][0]["representative"]["smuggled_extra"] =
        serde_json::json!("smuggled value");
    assert_rejected(&dir.join("row_unknown"), &smuggled);
    // BH-E7: missing/null capture rejects.
    let mut no_capture = envelope_value();
    no_capture
        .as_object_mut()
        .expect("object")
        .remove("capture");
    assert_rejected(&dir.join("nocap"), &no_capture);
    let mut null_capture = envelope_value();
    null_capture["capture"] = serde_json::Value::Null;
    assert_rejected(&dir.join("nullcap"), &null_capture);
}

#[test]
fn malformed_documents_reject() {
    let dir = tempdir("oci-tail-malformed");
    std::fs::create_dir_all(&dir).expect("mkdir");
    // BH-E9: empty file.
    let empty = write_bytes(&dir.join("empty"), b"");
    assert!(parse_worker_output_envelope_file(&empty, &expectation(None)).is_err());
    // BH-E10: trailing garbage after valid JSON.
    let mut bytes = serde_json::to_string(&envelope_value())
        .expect("serialize")
        .into_bytes();
    bytes.extend_from_slice(b" garbage");
    let trailing = write_bytes(&dir.join("trailing"), &bytes);
    assert!(parse_worker_output_envelope_file(&trailing, &expectation(None)).is_err());
    // BH-E10: top-level array.
    let array = write_bytes(&dir.join("array"), b"[]");
    assert!(parse_worker_output_envelope_file(&array, &expectation(None)).is_err());
    // BH-E11: non-UTF8 bytes.
    let non_utf8 = write_bytes(&dir.join("nonutf8"), &[0xff, 0xfe, 0x00, 0x41]);
    assert!(parse_worker_output_envelope_file(&non_utf8, &expectation(None)).is_err());
    // BH-E12: deeply nested JSON errors as parse failure, no abort.
    let depth = 10_000;
    let mut nested = vec![b'['; depth];
    nested.resize(depth * 2, b']');
    let deep = write_bytes(&dir.join("deep"), &nested);
    assert!(parse_worker_output_envelope_file(&deep, &expectation(None)).is_err());
    // BH-E13: duplicate keys reject (never last-wins into persist).
    let valid = serde_json::to_string(&envelope_value()).expect("serialize");
    let duplicated = valid.replacen(
        "\"run_id\":\"run-host-1\"",
        "\"run_id\":\"run-host-1\",\"run_id\":\"evil-second\"",
        1,
    );
    assert_ne!(duplicated, valid, "duplicate injection applied");
    let dup_path = write_bytes(&dir.join("dup"), duplicated.as_bytes());
    assert!(parse_worker_output_envelope_file(&dup_path, &expectation(None)).is_err());
}

#[test]
fn oversize_envelope_rejects_pre_parse_and_at_cap_accepts() {
    let dir = tempdir("oci-tail-size");
    std::fs::create_dir_all(&dir).expect("mkdir");
    let valid = serde_json::to_string(&envelope_value()).expect("serialize");
    // BH-E14 over cap: trailing padding pushes past the cap; the
    // read layer rejects on length before any parse.
    let over_len = (MAX_ENVELOPE_FILE_BYTES as usize) + 1;
    let over = format!("{}{}", valid, " ".repeat(over_len - valid.len()));
    let over_path = write_bytes(&dir.join("over"), over.as_bytes());
    let err = parse_worker_output_envelope_file(&over_path, &expectation(None))
        .expect_err("over-cap must reject");
    assert!(
        err.to_string().contains("exceeds cap"),
        "read-layer cap error, got: {err}"
    );
    // BH-E14 at cap: exactly-at-cap valid envelope accepts
    // (boundary inclusive, matching the 4 MiB precedent).
    let at_len = MAX_ENVELOPE_FILE_BYTES as usize;
    let at = format!("{}{}", valid, " ".repeat(at_len - valid.len()));
    assert_eq!(at.len(), at_len);
    let at_path = write_bytes(&dir.join("at"), at.as_bytes());
    assert!(
        parse_worker_output_envelope_file(&at_path, &expectation(None)).is_ok(),
        "exactly-at-cap valid envelope accepts"
    );
}

#[test]
fn run_binding_mismatch_rejects() {
    let dir = tempdir("oci-tail-binding");
    let mut wrong_run = envelope_value();
    wrong_run["run_id"] = serde_json::json!("some-other-run");
    let path = write_envelope(&dir.join("run"), &wrong_run);
    let err = parse_worker_output_envelope_file(&path, &expectation(None))
        .expect_err("run mismatch must reject");
    assert!(
        err.to_string().contains("run_id"),
        "names run binding: {err}"
    );

    let mut wrong_head = envelope_value();
    wrong_head["head_sha"] = serde_json::json!("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
    let path = write_envelope(&dir.join("head"), &wrong_head);
    let err = parse_worker_output_envelope_file(&path, &expectation(None))
        .expect_err("head mismatch must reject");
    assert!(
        err.to_string().contains("head_sha"),
        "names head binding: {err}"
    );
}

#[test]
fn inner_v3_validator_rules_repin_at_envelope_ingress() {
    let dir = tempdir("oci-tail-inner");
    // BH-E15: bad path shapes reject via the shipped validator.
    for (label, mutate) in [("dotdot", "../etc/passwd"), ("absolute", "/etc/passwd")] {
        let mut value = envelope_value();
        value["result"]["review"]["findings"][0]["path"] = serde_json::json!(mutate);
        assert_rejected(&dir.join(label), &value);
    }
    let mut line0 = envelope_value();
    line0["result"]["review"]["findings"][0]["line"] = serde_json::json!(0);
    assert_rejected(&dir.join("line0"), &line0);
    let mut conf = envelope_value();
    conf["result"]["review"]["findings"][0]["confidence"] = serde_json::json!(101);
    assert_rejected(&dir.join("conf"), &conf);
}

#[cfg(unix)]
#[test]
fn hostile_filesystem_layer_rejects_and_ignores() {
    let dir = tempdir("oci-tail-fs");
    std::fs::create_dir_all(&dir).expect("mkdir");
    // BH-F1: result path is a symlink to a valid envelope elsewhere.
    let elsewhere = dir.join("elsewhere.json");
    std::fs::write(
        &elsewhere,
        serde_json::to_string(&envelope_value()).expect("s"),
    )
    .expect("write elsewhere");
    let link_dir = dir.join("link");
    std::fs::create_dir_all(&link_dir).expect("mkdir link");
    let link_path = link_dir.join("worker-result.json");
    std::os::unix::fs::symlink(&elsewhere, &link_path).expect("symlink");
    assert!(
        parse_worker_output_envelope_file(&link_path, &expectation(None)).is_err(),
        "symlinked result path rejects at read layer"
    );
    // BH-F2: result path is a directory.
    let dir_path = dir.join("adir");
    std::fs::create_dir_all(&dir_path).expect("mkdir adir as result");
    assert!(parse_worker_output_envelope_file(&dir_path, &expectation(None)).is_err());
    // BH-F4: result path is a FIFO. `open(O_RDONLY)` on a FIFO
    // blocks until a writer appears, so the read must open
    // non-blocking, reject the non-regular file, and never
    // wedge the daemon tick. Bounded by timeout so a
    // regression fails fast instead of hanging the suite.
    let fifo_dir = dir.join("fifo");
    std::fs::create_dir_all(&fifo_dir).expect("mkdir fifo");
    let fifo_path = fifo_dir.join("worker-result.json");
    let fifo_c =
        std::ffi::CString::new(fifo_path.as_os_str().as_encoded_bytes()).expect("fifo path");
    let mkfifo_ret = unsafe { libc::mkfifo(fifo_c.as_ptr(), 0o644) };
    assert_eq!(mkfifo_ret, 0, "mkfifo planted");
    let (tx, rx) = std::sync::mpsc::channel();
    let thread_path = fifo_path.clone();
    std::thread::spawn(move || {
        let outcome = parse_worker_output_envelope_file(&thread_path, &expectation(None));
        let _ = tx.send(outcome.map(|_| ()).map_err(|err| err.to_string()));
    });
    match rx.recv_timeout(std::time::Duration::from_secs(10)) {
        Ok(Err(_)) => {}
        Ok(Ok(())) => panic!("FIFO result path must reject, not intake"),
        Err(_) => panic!("FIFO result path wedged the read (no rejection within 10s)"),
    }
    // BH-F3: extra files in /output are ignored; only the
    // configured result path is consumed.
    let busy = dir.join("busy");
    std::fs::create_dir_all(busy.join("subdir")).expect("mkdir subdir");
    let path = write_envelope(&busy, &envelope_value());
    let hostile = envelope_value();
    std::fs::write(
        busy.join("second.json"),
        serde_json::to_string(&hostile).expect("s"),
    )
    .expect("write second");
    std::fs::write(busy.join("evil.sh"), b"#!/bin/sh\n").expect("write evil");
    let validated = parse_worker_output_envelope_file(&path, &expectation(None))
        .expect("configured result path intakes despite neighbours");
    assert_eq!(validated.result.meta.engine_version, "test-engine-1");
}

#[test]
fn capture_coherence_echo_rejections() {
    let dir = tempdir("oci-tail-coherence");
    // BH-CAP1: stale (one behind current) and future capture
    // schema stamps reject.
    let mut stale = envelope_value();
    stale["capture"]["capture_schema_version"] = serde_json::json!(CAPTURE_SCHEMA_VERSION - 1);
    assert_rejected(&dir.join("stale"), &stale);
    let mut future = envelope_value();
    future["capture"]["capture_schema_version"] = serde_json::json!(CAPTURE_SCHEMA_VERSION + 1);
    assert_rejected(&dir.join("future"), &future);
    // BH-CAP2/3/4: echo mismatches reject.
    let mut engine = envelope_value();
    engine["capture"]["engine_version"] = serde_json::json!("other-engine");
    assert_rejected(&dir.join("engine"), &engine);
    let mut rubric = envelope_value();
    rubric["capture"]["rubric_version"] = serde_json::Value::Null;
    assert_rejected(&dir.join("rubric"), &rubric);
    let mut gate = envelope_value();
    gate["capture"]["gate_ran"] = serde_json::json!(false);
    assert_rejected(&dir.join("gate"), &gate);
    // BH-CAP5: lane-failure echo mutations reject (message, removal).
    let mut msg = envelope_value();
    msg["capture"]["lane_failures"][0]["message"] = serde_json::json!("different");
    assert_rejected(&dir.join("msg"), &msg);
    let mut removed = envelope_value();
    removed["capture"]["lane_failures"] = serde_json::json!([]);
    assert_rejected(&dir.join("removed"), &removed);
    // BH-CAP12 (capture twin): timestamp echo mismatch rejects.
    let mut ts_mut = envelope_value();
    ts_mut["capture"]["finished_at"] = serde_json::json!("2020-01-01T00:00:00Z");
    assert_rejected(&dir.join("ts"), &ts_mut);
}

#[test]
fn duplicate_lane_rows_are_rejected() {
    let dir = tempdir("oci-tail-dup-lane");
    let mut value = envelope_value();
    let lanes = value["capture"]["finder_lane_usage_responses"]
        .as_array()
        .cloned()
        .expect("lane usage rows");
    let stats = value["capture"]["finder_lane_loop_stats"]
        .as_array()
        .cloned()
        .expect("lane stats rows");
    assert!(!lanes.is_empty());
    // Keep concatenation, stats alignment, and pooled tokens
    // consistent so the duplicate-lane check is the failing gate.
    value["capture"]["finder_usage_responses"] = serde_json::json!([
        lanes[0]["usage_responses"][0].clone(),
        lanes[0]["usage_responses"][0].clone()
    ]);
    value["capture"]["finder_lane_usage_responses"] =
        serde_json::json!([lanes[0].clone(), lanes[0].clone()]);
    value["capture"]["finder_lane_loop_stats"] =
        serde_json::json!([stats[0].clone(), stats[0].clone()]);
    value["capture"]["pooled_finder_tokens"] = serde_json::json!(30);
    std::fs::create_dir_all(dir.join("dup-lane")).expect("mkdir");
    let path = write_envelope(&dir.join("dup-lane"), &value);
    let state = dir.join("dup-lane").join("state");
    std::fs::create_dir_all(&state).expect("mkdir state");
    let err = intake_and_persist(&state, &path, None).expect_err("duplicate lane rejects");
    assert!(
        err.to_string().contains("duplicate lane"),
        "error names the duplicate lane: {err}"
    );
    assert!(
        err.to_string().contains("core/correctness"),
        "error names the duplicated lane id: {err}"
    );
    assert!(
        capture_files(&state).is_empty(),
        "rejection must persist no capture"
    );
}

#[test]
fn capture_head_sha_binding_rejects_mismatch() {
    let dir = tempdir("oci-tail-cap-head");
    // Non-empty capture head_sha that disagrees with the
    // dispatched head rejects: the capture is persisted joined
    // to history by it, so a stale/replayed capture must not
    // relabel the run.
    let mut wrong = envelope_value();
    wrong["capture"]["head_sha"] = serde_json::json!("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
    let err = {
        let path = write_envelope(&dir.join("wrong"), &wrong);
        parse_worker_output_envelope_file(&path, &expectation(None))
            .expect_err("capture head_sha mismatch must reject")
    };
    assert!(
        err.to_string().contains("capture head_sha"),
        "names capture head binding: {err}"
    );

    // Matching stamp intakes; the fixture's unstamped (empty)
    // capture head_sha intakes too (partial captures stamp "").
    let mut right = envelope_value();
    right["capture"]["head_sha"] = serde_json::json!(HEAD_SHA);
    let path = write_envelope(&dir.join("right"), &right);
    parse_worker_output_envelope_file(&path, &expectation(None))
        .expect("matching capture head_sha intakes");
}

#[test]
fn capture_pooled_usd_cross_checks_reject() {
    let dir = tempdir("oci-tail-cap-usd");
    // capture.pooled_judged_micro_usd is derived by the same
    // producer sum as meta.usd_pooled_micro; disagreement on
    // either side is a tampered/one-sided figure.
    let mut meta_only = envelope_value();
    meta_only["result"]["meta"]["usd_pooled_micro"] = serde_json::json!(5);
    assert_rejected(&dir.join("meta-only"), &meta_only);

    // Pooled must equal the rung-split sum (upstream +
    // computed + estimated) the producer stamped.
    let mut both = envelope_value();
    both["capture"]["pooled_judged_micro_usd"] = serde_json::json!(7);
    both["result"]["meta"]["usd_pooled_micro"] = serde_json::json!(7);
    assert_rejected(&dir.join("split-sum"), &both);

    // Upstream-reported spend is rate-independent: the meta
    // upstream split must equal the sum over retained rows
    // (finder whole-run + lane-split copies move together).
    let mut upstream = envelope_value();
    upstream["capture"]["finder_usage_responses"][0]["upstream_micro_usd"] = serde_json::json!(42);
    upstream["capture"]["finder_lane_usage_responses"][0]["usage_responses"][0]
        ["upstream_micro_usd"] = serde_json::json!(42);
    assert_rejected(&dir.join("upstream"), &upstream);

    // Consistent upstream figure across rows, meta splits and
    // capture pooled total intakes.
    let mut consistent = upstream.clone();
    consistent["capture"]["pooled_judged_micro_usd"] = serde_json::json!(42);
    consistent["result"]["meta"]["usd_pooled_micro"] = serde_json::json!(42);
    consistent["result"]["meta"]["usd_upstream_micro"] = serde_json::json!(42);
    let path = write_envelope(&dir.join("consistent"), &consistent);
    parse_worker_output_envelope_file(&path, &expectation(None))
        .expect("consistent pooled USD intakes");
}

#[test]
fn capture_usage_vec_caps_reject() {
    let dir = tempdir("oci-tail-cap-vecs");
    // Finder lane splits are cardinality-capped at intake;
    // verifier and synth usage vecs get the same treatment so
    // a hostile envelope cannot force unbounded row volume
    // under the byte cap.
    let nulls = |n: usize| serde_json::Value::Array(vec![serde_json::Value::Null; n]);
    let mut verifier = envelope_value();
    verifier["capture"]["verifier_usage_responses"] = nulls(100_001);
    assert_rejected(&dir.join("verifier"), &verifier);

    let mut synth = envelope_value();
    synth["capture"]["synth_usage_responses"] = nulls(257);
    assert_rejected(&dir.join("synth"), &synth);
}

#[test]
fn capture_row_title_host_side_rescrubbed() {
    let dir = tempdir("oci-tail-title-scrub");
    // The container ran with secret: None, so capture text
    // fields are re-scrubbed host-side at intake — row titles
    // included. A title carrying the egress secret value must
    // not persist into the capture JSON.
    let mut value = envelope_value();
    value["capture"]["clusters"][0]["representative"]["title"] =
        serde_json::json!(format!("leak {HOST_SECRET} end"));
    let path = write_envelope(&dir.join("title"), &value);
    let validated = parse_worker_output_envelope_file(&path, &expectation(Some(HOST_SECRET)))
        .expect("envelope intakes");
    let title = &validated.capture.clusters[0].representative.title;
    assert!(
        !title.contains(HOST_SECRET),
        "host secret scrubbed from capture row title: {title:?}"
    );
}

#[test]
fn capture_run_id_hostile_shapes_reject_before_path_join() {
    let dir = tempdir("oci-tail-runid");
    for (label, hostile) in [
        ("escape", "../escape"),
        ("slash", "a/b"),
        ("dotdot", ".."),
        ("empty", ""),
        ("absolute", "/etc/x"),
        (
            "long",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ),
    ] {
        let mut value = envelope_value();
        value["capture"]["run_id"] = serde_json::json!(hostile);
        assert_rejected(&dir.join(label), &value);
    }
}

#[test]
fn capture_accounting_and_row_bounds_reject() {
    let dir = tempdir("oci-tail-accounting");
    // BH-CAP7: published finding also in dropped rows.
    let mut both = envelope_value();
    let row = both["capture"]["clusters"][0]["representative"].clone();
    both["capture"]["dropped"] = serde_json::json!([row]);
    assert_rejected(&dir.join("both"), &both);
    // BH-CAP7: published finding absent from capture accounting.
    let mut absent = envelope_value();
    absent["capture"]["clusters"] = serde_json::json!([]);
    assert_rejected(&dir.join("absent"), &absent);
    // BH-CAP8: deserialized row bounds (confidence, line span).
    let mut conf = envelope_value();
    conf["capture"]["clusters"][0]["representative"]["finder_confidence"] = serde_json::json!(101);
    assert_rejected(&dir.join("conf"), &conf);
    let mut lines = envelope_value();
    lines["capture"]["clusters"][0]["representative"]["line_end"] = serde_json::json!(2);
    assert_rejected(&dir.join("lines"), &lines);
    let mut badpath = envelope_value();
    badpath["capture"]["clusters"][0]["representative"]["path"] = serde_json::json!("../../x");
    assert_rejected(&dir.join("badpath"), &badpath);
}

#[test]
fn capture_usage_alignment_rejections() {
    let dir = tempdir("oci-tail-usage");
    // BH-CAP10: whole-run usage no longer equals lane concat.
    let mut concat = envelope_value();
    concat["capture"]["finder_usage_responses"] = serde_json::json!([]);
    assert_rejected(&dir.join("concat"), &concat);
    // BH-CAP10: stats lane permuted away from lane-usage lane.
    let mut permuted = envelope_value();
    permuted["capture"]["finder_lane_loop_stats"][0]["lane"] = serde_json::json!("security/other");
    assert_rejected(&dir.join("permuted"), &permuted);
    // Pooled cross-check: forged pooled total rejects.
    let mut pooled = envelope_value();
    pooled["capture"]["pooled_finder_tokens"] = serde_json::json!(16);
    assert_rejected(&dir.join("pooled"), &pooled);
    // Pooled cross-check: forged dominant lane rejects.
    let mut dominant = envelope_value();
    dominant["capture"]["dominant_finder_lane"] = serde_json::json!("security/other");
    assert_rejected(&dir.join("dominant"), &dominant);
}

#[test]
fn capture_cardinality_bomb_rejects() {
    let dir = tempdir("oci-tail-bomb");
    let mut value = envelope_value();
    let cluster = value["capture"]["clusters"][0].clone();
    let clusters: Vec<serde_json::Value> = (0..1025).map(|_| cluster.clone()).collect();
    value["capture"]["clusters"] = serde_json::json!(clusters);
    assert_rejected(&dir.join("bomb"), &value);
}

#[test]
fn per_lane_usage_response_cap_rejects() {
    // BH-CAP cardinality: an over-cap per-lane response list
    // rejects (gen-2 fix: the cap now fires before the
    // concatenation clone, not after it).
    let dir = tempdir("oci-tail-responses-cap");
    std::fs::create_dir_all(&dir).expect("mkdir");
    let mut value = envelope_value();
    let responses: Vec<serde_json::Value> = (0..=100_000).map(|_| serde_json::json!({})).collect();
    value["capture"]["finder_lane_usage_responses"][0]["usage_responses"] =
        serde_json::json!(responses);
    assert_rejected(&dir.join("responses-cap"), &value);
}

#[test]
fn host_rescrubs_capture_text_fields_with_host_secret() {
    let dir = tempdir("oci-tail-scrub");
    std::fs::create_dir_all(&dir).expect("mkdir");
    // BH-CAP9 (sentinel half): evidence snippet carrying the host
    // secret is re-scrubbed host-side before persist; the secret
    // bytes never land in the persisted capture.
    let mut value = envelope_value();
    value["capture"]["clusters"][0]["representative"]["evidence"][0]["snippet"] =
        serde_json::json!(format!("leaked {HOST_SECRET} here"));
    // The finding-side evidence stays clean (inner doc), only the
    // container capture carries the secret.
    let path = write_envelope(&dir, &value);
    let validated = parse_worker_output_envelope_file(&path, &expectation(Some(HOST_SECRET)))
        .expect("intake succeeds under host re-scrub");
    let snippet = &validated.capture.clusters[0].representative.evidence[0].snippet;
    assert!(
        !snippet.contains(HOST_SECRET),
        "persisted snippet must not carry the host secret: {snippet}"
    );
    let state = dir.join("state");
    std::fs::create_dir_all(&state).expect("mkdir state");
    let persisted = {
        let v: ValidatedEnvelope = validated;
        match persist_envelope_capture(
            &state,
            &v.capture,
            HOST_RUN_ID,
            "",
            None,
            None,
            None,
            None,
            None,
            None,
        ) {
            CapturePersist::Written(p) => p,
            other => panic!("persist: {other:?}"),
        }
    };
    let bytes = std::fs::read_to_string(&persisted).expect("read persisted");
    assert!(
        !bytes.contains(HOST_SECRET),
        "persisted capture is secret-free"
    );
}

#[test]
fn secret_bearing_lane_failure_intakes_scrubbed_not_rejected() {
    // Gen-1 finding: coherence compared the capture copy
    // against a host-secret-scrubbed expectation, rejecting
    // exactly the secret-bearing envelopes host re-scrub
    // exists to handle. The container producer ran with
    // `secret: None`, so both copies carry the secret
    // verbatim; intake accepts and scrubs both.
    let dir = tempdir("oci-tail-lane-scrub");
    std::fs::create_dir_all(&dir).expect("mkdir");
    let mut value = envelope_value();
    let message = format!("lane died holding {HOST_SECRET}");
    value["result"]["meta"]["lane_failures"][0]["message"] = serde_json::json!(message);
    value["capture"]["lane_failures"][0]["message"] = serde_json::json!(message);
    let path = write_envelope(&dir, &value);
    let validated = parse_worker_output_envelope_file(&path, &expectation(Some(HOST_SECRET)))
        .expect("secret-bearing lane failure intakes under host re-scrub");
    assert!(
        !validated.result.meta.lane_failures[0]
            .message
            .contains(HOST_SECRET),
        "result lane-failure message scrubbed host-side"
    );
    assert!(
        !validated.capture.lane_failures[0]
            .message
            .contains(HOST_SECRET),
        "capture lane-failure message scrubbed host-side"
    );
}

#[test]
fn host_rescrubs_result_text_fields_with_host_secret() {
    // Gen-1 finding: the tail scrubbed only the capture, but
    // the result is the published artifact. Producer-parity
    // fields (summary, evidence snippets, degraded reason)
    // are re-scrubbed host-side before return.
    let dir = tempdir("oci-tail-result-scrub");
    std::fs::create_dir_all(&dir).expect("mkdir");
    let mut value = envelope_value();
    let leaked = format!("leaked {HOST_SECRET} here");
    value["result"]["review"]["summary"] = serde_json::json!(leaked);
    value["result"]["review"]["findings"][0]["evidence"][0]["snippet"] = serde_json::json!(leaked);
    value["result"]["meta"]["degraded_reason"] = serde_json::json!(leaked);
    value["capture"]["degraded_reason"] = serde_json::json!(leaked);
    let path = write_envelope(&dir, &value);
    let validated = parse_worker_output_envelope_file(&path, &expectation(Some(HOST_SECRET)))
        .expect("intake succeeds under host re-scrub");
    let review = validated.result.review.clone().expect("review present");
    assert!(
        !review.summary.contains(HOST_SECRET),
        "published summary must not carry the host secret"
    );
    assert!(
        !review.findings[0].evidence[0].snippet.contains(HOST_SECRET),
        "published evidence snippet must not carry the host secret"
    );
    assert!(
        !validated
            .result
            .meta
            .degraded_reason
            .as_deref()
            .expect("degraded reason present")
            .contains(HOST_SECRET),
        "published degraded reason must not carry the host secret"
    );
    assert!(
        !validated
            .capture
            .degraded_reason
            .as_deref()
            .expect("capture degraded reason present")
            .contains(HOST_SECRET),
        "persisted degraded reason must not carry the host secret"
    );
}

#[test]
fn future_capture_schema_with_unknown_fields_gets_typed_version_error() {
    // Gen-1 finding: the version gate ran after
    // `deny_unknown_fields` deserialization, so a
    // future-schema capture surfaced an arbitrary shape
    // error. The raw-value pre-gate now produces the typed
    // schema-version rejection first.
    let dir = tempdir("oci-tail-capture-version");
    std::fs::create_dir_all(&dir).expect("mkdir");
    let mut value = envelope_value();
    value["capture"]["capture_schema_version"] = serde_json::json!(CAPTURE_SCHEMA_VERSION + 1);
    value["capture"]["some_future_field"] = serde_json::json!(1);
    let path = write_envelope(&dir, &value);
    let err = parse_worker_output_envelope_file(&path, &expectation(None))
        .expect_err("future capture schema rejects");
    match err {
        CaduceusError::ReviewSchemaVersion { found, supported } => {
            assert_eq!(found, CAPTURE_SCHEMA_VERSION + 1);
            assert_eq!(supported, CAPTURE_SCHEMA_VERSION);
        }
        other => panic!("expected typed schema-version error, got: {other:?}"),
    }
}

fn prep_envelope() -> WorkerInputEnvelope {
    WorkerInputEnvelope {
        prep: PrepBundle {
            schema_version: PREP_BUNDLE_SCHEMA_VERSION,
            target: ReviewTarget {
                repository: RepositoryId {
                    owner: "owner".to_string(),
                    repo: "repo".to_string(),
                },
                pull_request: 7,
                head_sha: HEAD_SHA.to_string(),
                base_sha: "b".repeat(40),
                base_ref: "main".to_string(),
                merge_base: "c".repeat(40),
            },
            pr_title: "title".to_string(),
            pr_body: "body".to_string(),
            discussion: String::new(),
            changed_files: Vec::new(),
            skipped_files: Vec::new(),
            prior_findings: Vec::new(),
        },
        voice: WorkerVoiceWire {
            forbidden_strings: vec!["nope".to_string()],
        },
        instruction: None,
        budgets: WorkerBudgetsWire {
            max_rounds: 3,
            max_calls: 9,
            max_tool_bytes: 1024,
            max_tokens: 1000,
            max_prompt_tokens: None,
            diet_retain_keys: 5,
            diet_retain_bytes: None,
            deadline_secs: Some(60),
            review_token_ceiling: None,
            usd_ceiling_micro: None,
            usd_rates: Default::default(),
            usd_pricing_lookup: false,
            tool_batching: false,
            coverage_token_nudge: false,
            saturation_clean_exit_guard: false,
            gate_mode: None,
        },
        merge_base_sha: "c".repeat(40),
        head_sha: HEAD_SHA.to_string(),
        model: "finder-model".to_string(),
        verifier_model: "verifier-model".to_string(),
        run_id: HOST_RUN_ID.to_string(),
        llm_ladder_levels: Vec::new(),
    }
}

#[test]
fn review_token_ceiling_round_trips_separately_from_lane_wall() {
    let budgets = caduceus::review::engine::r#loop::LoopBudgets::default();
    let mut wire = WorkerBudgetsWire::from_loop_budgets(&budgets);
    let legacy = serde_json::to_value(&wire).expect("serialize default budgets");
    assert!(legacy.get("review_token_ceiling").is_none());
    let parsed: WorkerBudgetsWire = serde_json::from_value(legacy).expect("legacy budgets");
    assert_eq!(parsed.review_token_ceiling, None);

    wire.review_token_ceiling = Some(10_000_000);
    let json = serde_json::to_value(&wire).expect("serialize custom ceiling");
    assert_eq!(json["review_token_ceiling"], 10_000_000);
    let parsed: WorkerBudgetsWire = serde_json::from_value(json).expect("custom budgets");
    assert_eq!(parsed.review_token_ceiling, Some(10_000_000));
    assert_eq!(parsed.max_tokens, budgets.max_tokens);
}

#[test]
fn prep_input_writer_pins_roundtrip_mode_and_symlink_safety() {
    let dir = tempdir("oci-tail-prep");
    let output_dir = dir.join("output");
    std::fs::create_dir_all(&output_dir).expect("mkdir output");
    let envelope = prep_envelope();
    let written = write_prep_input_envelope(&output_dir, &envelope).expect("write prep input");
    assert_eq!(written.file_name().expect("name"), PREP_INPUT_FILE_NAME);
    let bytes = std::fs::read(&written).expect("read prep input");
    // BH-PREP1: exactly the wire field set, no credential text.
    let text = String::from_utf8(bytes.clone()).expect("utf8");
    assert!(!text.contains("ghp_FIXTURESENTINEL"));
    assert!(!text.contains("api_key"));
    assert!(!text.contains("HOSTSECRET"));
    let round_trip: WorkerInputEnvelope =
        serde_json::from_slice(&bytes).expect("prep input round-trips");
    assert_eq!(round_trip, envelope);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&written)
            .expect("stat prep input")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "prep input persists 0600");
    }

    // A planted symlink at the target name is replaced by the
    // rename, never followed into the victim file.
    #[cfg(unix)]
    {
        let victim = dir.join("victim.txt");
        std::fs::write(&victim, b"victim-bytes").expect("write victim");
        std::fs::remove_file(&written).expect("remove prep input");
        std::os::unix::fs::symlink(&victim, &written).expect("plant symlink");
        let rewritten =
            write_prep_input_envelope(&output_dir, &envelope).expect("rewrite over symlink");
        assert_eq!(
            std::fs::read(&victim).expect("read victim"),
            b"victim-bytes",
            "symlink target untouched"
        );
        let meta = std::fs::symlink_metadata(&rewritten).expect("lstat rewritten");
        assert!(!meta.file_type().is_symlink(), "target is a real file now");
    }

    // A symlinked output directory itself refuses the write.
    #[cfg(unix)]
    {
        let real = dir.join("real-output");
        std::fs::create_dir_all(&real).expect("mkdir real");
        let link = dir.join("link-output");
        std::os::unix::fs::symlink(&real, &link).expect("symlink output dir");
        assert!(
            write_prep_input_envelope(&link, &envelope).is_err(),
            "symlinked output dir refuses prep-input write"
        );
    }
}

#[test]
fn missing_envelope_is_typed_read_failure() {
    let dir = tempdir("oci-tail-missing");
    std::fs::create_dir_all(&dir).expect("mkdir");
    let path = dir.join("worker-result.json");
    let err = parse_worker_output_envelope_file(&path, &expectation(None))
        .expect_err("missing envelope must fail typed, never publish empty");
    assert!(
        matches!(
            err,
            CaduceusError::Worker {
                context: "read",
                ..
            }
        ),
        "missing envelope is a read-layer execution failure: {err:?}"
    );
}

/// E24 (PR-H5a minimal): the host persist seam stamps the
/// acquired `image_digest` onto the persisted capture and
/// preserves the worker-stamped `worker_binary_sha256`
/// verbatim (never overwritten with the daemon's digest);
/// with no acquired digest threaded, `image_digest` stays
/// absent (never guessed from config).
#[test]
fn e24_host_stamps_image_digest_preserves_worker_binary() {
    let worker_stamp = "a".repeat(64);
    let acquired = format!("sha256:{}", "b".repeat(64));

    let dir = tempdir("oci-tail-e24-acquired");
    let state = dir.join("state");
    std::fs::create_dir_all(&state).expect("mkdir state");
    let mut cap = capture();
    cap.worker_binary_sha256 = Some(worker_stamp.clone());
    let written = match persist_envelope_capture(
        &state,
        &cap,
        HOST_RUN_ID,
        "",
        None,
        Some(&acquired),
        None,
        None,
        None,
        None,
    ) {
        CapturePersist::Written(path) => path,
        other => panic!("expected Written, got {other:?}"),
    };
    let text = std::fs::read_to_string(&written).expect("read persisted capture");
    assert!(
        text.contains(&format!("\"image_digest\":\"{acquired}\"")),
        "host-stamped acquired digest persists: {text}"
    );
    assert!(
        text.contains(&format!("\"worker_binary_sha256\":\"{worker_stamp}\"")),
        "worker stamp preserved verbatim by the host: {text}"
    );

    let dir2 = tempdir("oci-tail-e24-absent");
    let state2 = dir2.join("state");
    std::fs::create_dir_all(&state2).expect("mkdir state2");
    let mut cap2 = capture();
    cap2.worker_binary_sha256 = Some(worker_stamp.clone());
    let written2 = match persist_envelope_capture(
        &state2,
        &cap2,
        HOST_RUN_ID,
        "",
        None,
        None,
        None,
        None,
        None,
        None,
    ) {
        CapturePersist::Written(path) => path,
        other => panic!("expected Written, got {other:?}"),
    };
    let text2 = std::fs::read_to_string(&written2).expect("read persisted capture");
    assert!(
        !text2.contains("image_digest"),
        "no acquired digest threaded: field stays absent, never guessed: {text2}"
    );
    assert!(
        text2.contains(&format!("\"worker_binary_sha256\":\"{worker_stamp}\"")),
        "worker stamp still preserved: {text2}"
    );
}

/// E26 (PR-H5a full, v16): the host persist seam stamps
/// repo/pin present-wins and the `oci_binary` regime
/// unconditionally (overwriting an envelope-carried
/// regime), preserving the worker binary stamp verbatim;
/// absent threaded values stay absent.
#[test]
fn e26_host_stamps_repo_pin_and_regime_preserves_worker_binary() {
    let worker_stamp = "a".repeat(64);
    let acquired = format!("sha256:{}", "b".repeat(64));
    let repo = format!("registry.example/worker@sha256:{}", "c".repeat(64));
    let pin = format!("sha256:{}", "c".repeat(64));

    let dir = tempdir("oci-tail-e26");
    let state = dir.join("state");
    std::fs::create_dir_all(&state).expect("mkdir state");
    let mut cap = capture();
    cap.worker_binary_sha256 = Some(worker_stamp.clone());
    cap.execution_regime = Some("in_process".to_string());
    let written = match persist_envelope_capture(
        &state,
        &cap,
        HOST_RUN_ID,
        "",
        None,
        Some(&acquired),
        Some(&repo),
        Some(&pin),
        None,
        None,
    ) {
        CapturePersist::Written(path) => path,
        other => panic!("expected Written, got {other:?}"),
    };
    let text = std::fs::read_to_string(&written).expect("read persisted capture");
    assert!(
        text.contains(&format!("\"image_repo_digest\":\"{repo}\"")),
        "host-stamped repo digest persists: {text}"
    );
    assert!(
        text.contains(&format!("\"image_pin_digest\":\"{pin}\"")),
        "host-stamped pin digest persists: {text}"
    );
    assert!(
        text.contains("\"execution_regime\":\"oci_binary\""),
        "seam is the regime authority (envelope value overwritten): {text}"
    );
    assert!(
        text.contains(&format!("\"worker_binary_sha256\":\"{worker_stamp}\"")),
        "worker stamp preserved verbatim: {text}"
    );

    let dir2 = tempdir("oci-tail-e26-absent");
    let state2 = dir2.join("state2");
    std::fs::create_dir_all(&state2).expect("mkdir state2");
    let mut cap2 = capture();
    cap2.worker_binary_sha256 = Some(worker_stamp.clone());
    let written2 = match persist_envelope_capture(
        &state2,
        &cap2,
        HOST_RUN_ID,
        "",
        None,
        None,
        None,
        None,
        None,
        None,
    ) {
        CapturePersist::Written(path) => path,
        other => panic!("expected Written, got {other:?}"),
    };
    let text2 = std::fs::read_to_string(&written2).expect("read persisted capture");
    assert!(
        !text2.contains("image_repo_digest") && !text2.contains("image_pin_digest"),
        "absent threaded values stay absent, never guessed: {text2}"
    );
    assert!(
        text2.contains("\"execution_regime\":\"oci_binary\""),
        "regime stamped even with no image fields threaded: {text2}"
    );
}

/// E26 malformed shapes: an envelope carrying malformed
/// repo/pin/regime provenance rejects at intake and
/// persists nothing.
#[test]
fn e26_malformed_provenance_shapes_reject_at_intake() {
    let cases: Vec<(&str, String)> = vec![
        (
            "image_repo_digest",
            "registry.example/worker@sha256:xyz".to_string(),
        ),
        ("image_repo_digest", format!("@sha256:{}", "c".repeat(64))),
        ("image_pin_digest", "sha256:not-hex".to_string()),
        ("image_pin_digest", "c".repeat(64)),
        ("execution_regime", "in-process".to_string()),
        ("execution_regime", String::new()),
    ];
    for (index, (field, value)) in cases.iter().enumerate() {
        let mut envelope = envelope_value();
        envelope["capture"][field] = serde_json::json!(value);
        assert_rejected(
            &tempdir(&format!("oci-tail-e26-malformed-{index}")),
            &envelope,
        );
    }
}

/// A future-stamped envelope into the current intake gate
/// rejects pre-parse — no field-level downgrade exists under
/// exact equality.
#[test]
fn e28a_future_schema_envelope_rejects_at_intake() {
    let mut envelope = envelope_value();
    envelope["capture"]["capture_schema_version"] = serde_json::json!(CAPTURE_SCHEMA_VERSION + 1);
    assert_rejected(&tempdir("oci-tail-e28a"), &envelope);
}

/// A stale-stamped envelope into the current gate rejects
/// likewise (mirror direction).
#[test]
fn e28b_stale_schema_envelope_rejects_at_intake() {
    let mut envelope = envelope_value();
    envelope["capture"]["capture_schema_version"] = serde_json::json!(CAPTURE_SCHEMA_VERSION - 1);
    assert_rejected(&tempdir("oci-tail-e28b"), &envelope);
}

#[test]
fn host_persist_overwrites_config_posture_preserves_worker_gate_signal() {
    let worker_posture = "1".repeat(64);
    let host_posture = "f".repeat(64);

    let dir = tempdir("oci-tail-host-posture");
    let state = dir.join("state");
    std::fs::create_dir_all(&state).expect("mkdir state");
    let mut cap = capture();
    cap.config_posture_sha256 = worker_posture.clone();
    cap.gate_signal = Some("confidence_bands".to_string());

    let written = match persist_envelope_capture(
        &state,
        &cap,
        HOST_RUN_ID,
        "",
        None,
        None,
        None,
        None,
        Some(&host_posture),
        Some("severity_verdict"),
    ) {
        CapturePersist::Written(path) => path,
        other => panic!("expected Written, got {other:?}"),
    };
    let stored: CaptureRecord =
        serde_json::from_slice(&std::fs::read(&written).expect("read persisted"))
            .expect("decode persisted");
    // config_posture_sha256 is host-authoritative (worker cannot know
    // host budget_preset/token_ceiling/engine=oci): overwritten.
    assert_eq!(stored.config_posture_sha256, host_posture);
    assert_ne!(stored.config_posture_sha256, worker_posture);
    // gate_signal is never relabeled: the worker-stamped value wins.
    assert_eq!(stored.gate_signal.as_deref(), Some("confidence_bands"));
}

#[test]
fn host_persist_fills_absent_gate_signal() {
    let dir = tempdir("oci-tail-host-sv");
    let state = dir.join("state");
    std::fs::create_dir_all(&state).expect("mkdir state");
    let cap = capture();
    assert!(cap.gate_signal.is_none(), "fixture: unstamped capture");
    let posture = "a".repeat(64);
    let written = match persist_envelope_capture(
        &state,
        &cap,
        HOST_RUN_ID,
        "",
        None,
        None,
        None,
        None,
        Some(&posture),
        Some("severity_verdict"),
    ) {
        CapturePersist::Written(path) => path,
        other => panic!("expected Written, got {other:?}"),
    };
    let stored: CaptureRecord =
        serde_json::from_slice(&std::fs::read(&written).expect("read persisted"))
            .expect("decode persisted");
    assert_eq!(stored.config_posture_sha256, posture);
    // Absent worker signal is filled with the host resolution.
    assert_eq!(stored.gate_signal.as_deref(), Some("severity_verdict"));
}

/// Pre-mode workers stamp neither field; a mode-bearing worker
/// stamps both from one resolution. Coherence accepts every
/// agreeable shape and refuses the closed set's outsiders.
#[test]
fn gate_signal_and_meta_gate_mode_coherence() {
    let base = result();
    let base_capture = capture();
    assert!(base.meta.gate_mode.is_none(), "fixture: unstamped meta");
    assert!(
        base_capture.gate_signal.is_none(),
        "fixture: unstamped capture"
    );

    let mut both_sv_capture = capture();
    both_sv_capture.gate_signal = Some("severity_verdict".to_string());
    let mut both_sv = result();
    both_sv.meta.gate_mode = Some("severity_verdict".to_string());
    validate_capture_coherence(&both_sv, &both_sv_capture).expect("matching severity_verdict");

    let mut both_cb_capture = capture();
    both_cb_capture.gate_signal = Some("confidence_bands".to_string());
    let mut both_cb = result();
    both_cb.meta.gate_mode = Some("confidence_bands".to_string());
    validate_capture_coherence(&both_cb, &both_cb_capture).expect("matching confidence_bands");

    let mut capture_only = capture();
    capture_only.gate_signal = Some("severity_verdict".to_string());
    validate_capture_coherence(&base, &capture_only).expect("capture-only stamp tolerated");

    let mut meta_only = result();
    meta_only.meta.gate_mode = Some("severity_verdict".to_string());
    validate_capture_coherence(&meta_only, &base_capture).expect("meta-only stamp tolerated");

    let mismatch = validate_capture_coherence(&both_sv, &both_cb_capture)
        .expect_err("divergent stamps must reject");
    assert!(
        mismatch.to_string().contains("gate_signal"),
        "err: {mismatch}"
    );

    let mut unknown_capture = capture();
    unknown_capture.gate_signal = Some("banana".to_string());
    let unknown = validate_capture_coherence(&base, &unknown_capture)
        .expect_err("unknown gate_signal must reject");
    assert!(unknown.to_string().contains("closed set"), "err: {unknown}");

    let mut unknown_meta = result();
    unknown_meta.meta.gate_mode = Some("banana".to_string());
    let unknown = validate_capture_coherence(&unknown_meta, &base_capture)
        .expect_err("unknown meta.gate_mode must reject");
    assert!(unknown.to_string().contains("gate_mode"), "err: {unknown}");
}

/// The same refusals through the production intake seam: a
/// forged or incoherent gate stamp persists nothing.
#[test]
fn gate_signal_and_meta_gate_mode_rejections_at_intake() {
    let dir = tempdir("oci-tail-gate-mode-intake");
    let mut unknown = envelope_value();
    unknown["capture"]["gate_signal"] = serde_json::json!("banana");
    assert_rejected(&dir.join("unknown-signal"), &unknown);
    let mut unknown_meta = envelope_value();
    unknown_meta["result"]["meta"]["gate_mode"] = serde_json::json!("banana");
    assert_rejected(&dir.join("unknown-meta"), &unknown_meta);
    let mut divergent = envelope_value();
    divergent["capture"]["gate_signal"] = serde_json::json!("severity_verdict");
    divergent["result"]["meta"]["gate_mode"] = serde_json::json!("confidence_bands");
    assert_rejected(&dir.join("divergent"), &divergent);

    // Agreeable stamps intake and persist with the worker's value.
    for mode in ["severity_verdict", "confidence_bands"] {
        let mut agreeable = envelope_value();
        agreeable["capture"]["gate_signal"] = serde_json::json!(mode);
        agreeable["result"]["meta"]["gate_mode"] = serde_json::json!(mode);
        let subdir = dir.join(format!("agreeable-{mode}"));
        let path = write_envelope(&subdir, &agreeable);
        let state = subdir.join("state");
        std::fs::create_dir_all(&state).expect("mkdir state");
        let written = intake_and_persist(&state, &path, None).expect("agreeable stamps intake");
        let stored: CaptureRecord =
            serde_json::from_slice(&std::fs::read(&written).expect("read persisted"))
                .expect("decode persisted");
        assert_eq!(stored.gate_signal.as_deref(), Some(mode), "mode: {mode}");
    }
}

/// Version-skew: a pre-mode worker stamps the old banded gate's
/// signal while the host resolves severity_verdict. The skew check
/// fails closed at intake; persist never silently relabels.
#[test]
fn pre_mode_worker_gate_signal_skew_fails_closed() {
    // Capture-only skew: worker stamped confidence_bands, host is severity_verdict.
    let mut cap = capture();
    cap.gate_signal = Some("confidence_bands".to_string());
    let meta = result().meta;
    let err = check_gate_signal_skew(&cap, &meta, "severity_verdict")
        .expect_err("capture skew must reject");
    assert!(
        err.to_string().contains("gate_signal"),
        "err names the field: {err}"
    );
    assert!(
        err.to_string().contains("severity_verdict"),
        "err names the host mode: {err}"
    );
    assert_eq!(
        classify_error(&err),
        FailureClass::Worker,
        "skew is a worker error, not infrastructure (LLM circuit stays untouched)"
    );

    // Meta-only skew: worker meta stamped confidence_bands, host is severity_verdict.
    let base_cap = capture();
    let mut skewed_meta = result().meta;
    skewed_meta.gate_mode = Some("confidence_bands".to_string());
    let err = check_gate_signal_skew(&base_cap, &skewed_meta, "severity_verdict")
        .expect_err("meta skew must reject");
    assert!(
        err.to_string().contains("gate_mode"),
        "err names the field: {err}"
    );
    assert_eq!(
        classify_error(&err),
        FailureClass::Worker,
        "skew is a worker error, not infrastructure (LLM circuit stays untouched)"
    );

    // Absent stamps are tolerated (pre-stamp workers).
    let absent_cap = capture();
    let absent_meta = result().meta;
    check_gate_signal_skew(&absent_cap, &absent_meta, "severity_verdict")
        .expect("absent stamps tolerated");

    // Agreeing stamps pass.
    let mut agree_cap = capture();
    agree_cap.gate_signal = Some("severity_verdict".to_string());
    let mut agree_meta = result().meta;
    agree_meta.gate_mode = Some("severity_verdict".to_string());
    check_gate_signal_skew(&agree_cap, &agree_meta, "severity_verdict")
        .expect("agreeing stamps pass");

    // Persist never relabels a disagreeing worker signal: the
    // worker-stamped value survives even when the host disagrees.
    let dir = tempdir("oci-tail-skew-persist");
    let state = dir.join("state");
    std::fs::create_dir_all(&state).expect("mkdir state");
    let mut skew_cap = capture();
    skew_cap.gate_signal = Some("confidence_bands".to_string());
    let posture = "b".repeat(64);
    let written = match persist_envelope_capture(
        &state,
        &skew_cap,
        HOST_RUN_ID,
        "",
        None,
        None,
        None,
        None,
        Some(&posture),
        Some("severity_verdict"),
    ) {
        CapturePersist::Written(path) => path,
        other => panic!("expected Written, got {other:?}"),
    };
    let stored: CaptureRecord =
        serde_json::from_slice(&std::fs::read(&written).expect("read persisted"))
            .expect("decode persisted");
    assert_eq!(
        stored.gate_signal.as_deref(),
        Some("confidence_bands"),
        "worker signal preserved, never relabeled"
    );
}

fn sample_coverage() -> CoverageMeta {
    CoverageMeta {
        reviewable: 2,
        diffs_seen: 1,
        unseen: 1,
        deep_read_reviewable: 0,
        examined_paths: 0,
        partial_reason: Some("unexamined files remain".to_string()),
        unseen_paths: vec!["src/unseen.rs".to_string()],
    }
}

fn envelope_with_coverage(coverage: CoverageMeta) -> serde_json::Value {
    let mut result = result();
    result.meta.coverage = Some(coverage.clone());
    let mut capture = capture();
    capture.coverage = Some(coverage);
    serde_json::to_value(WorkerOutputEnvelope {
        schema_version: 3,
        run_id: HOST_RUN_ID.to_string(),
        head_sha: HEAD_SHA.to_string(),
        result,
        capture: serde_json::to_value(capture).expect("serialize capture"),
    })
    .expect("serialize envelope")
}

#[test]
fn malformed_coverage_rejects_at_intake() {
    let dir = tempdir("oci-tail-coverage-malformed");
    let mut coverage = sample_coverage();
    coverage.diffs_seen = 2;
    coverage.unseen = 1;
    coverage.reviewable = 2;
    let value = envelope_with_coverage(coverage);
    assert_rejected(&dir.join("arithmetic"), &value);

    let mut secret = sample_coverage();
    secret.unseen_paths = vec![".env".to_string()];
    assert_rejected(&dir.join("secret-path"), &envelope_with_coverage(secret));

    let mut dash = sample_coverage();
    dash.unseen_paths = vec!["src/-flag.rs".to_string()];
    assert_rejected(&dir.join("dash-path"), &envelope_with_coverage(dash));

    let mut missing_reason = sample_coverage();
    missing_reason.partial_reason = None;
    assert_rejected(
        &dir.join("unseen-without-reason"),
        &envelope_with_coverage(missing_reason),
    );
}

#[test]
fn capture_coverage_mismatch_rejects() {
    let base = result();
    let base_capture = capture();
    validate_capture_coherence(&base, &base_capture).expect("both coverage absent");

    let mut matching = result();
    matching.meta.coverage = Some(sample_coverage());
    let mut matching_capture = capture();
    matching_capture.coverage = Some(sample_coverage());
    validate_capture_coherence(&matching, &matching_capture).expect("matching coverage");

    let mismatch = validate_capture_coherence(&matching, &base_capture)
        .expect_err("capture.coverage != meta.coverage must reject");
    assert!(mismatch.to_string().contains("coverage"), "err: {mismatch}");

    let dir = tempdir("oci-tail-coverage-mismatch");
    let mut value = envelope_with_coverage(sample_coverage());
    value["capture"]["coverage"] = serde_json::Value::Null;
    assert_rejected(&dir.join("mismatch"), &value);
}

#[test]
fn coverage_unseen_paths_host_side_rescrubbed() {
    let dir = tempdir("oci-tail-coverage-scrub");
    let mut coverage = sample_coverage();
    coverage.unseen_paths = vec![format!("src/{HOST_SECRET}.rs")];
    let value = envelope_with_coverage(coverage);
    let path = write_envelope(&dir, &value);
    let validated = parse_worker_output_envelope_file(&path, &expectation(Some(HOST_SECRET)))
        .expect("envelope intakes");
    let meta_paths = &validated
        .result
        .meta
        .coverage
        .as_ref()
        .expect("meta coverage")
        .unseen_paths;
    let capture_paths = &validated
        .capture
        .coverage
        .as_ref()
        .expect("capture coverage")
        .unseen_paths;
    assert!(
        meta_paths.iter().all(|path| !path.contains(HOST_SECRET)),
        "host secret scrubbed from meta unseen_paths: {meta_paths:?}"
    );
    assert!(
        capture_paths.iter().all(|path| !path.contains(HOST_SECRET)),
        "host secret scrubbed from capture unseen_paths: {capture_paths:?}"
    );
}

#[test]
fn coverage_unseen_paths_dropped_when_post_scrub_invalid() {
    let dir = tempdir("oci-tail-coverage-scrub-drop");
    // A 4096-byte path is intake-valid. Host scrub replaces an
    // 8-byte secret with the longer «redacted» marker, then caps
    // at MAX_FINDING_PATH_BYTES. Place the secret so the cap
    // lands on '/', leaving a trailing empty component that
    // validation would reject; host scrub must drop that entry.
    let secret = "SECRETX1";
    let prefix = "src/";
    let suffix = "/abcd";
    let pad = MAX_FINDING_PATH_BYTES - prefix.len() - secret.len() - suffix.len();
    let hostile = format!("{prefix}{secret}{}{suffix}", "a".repeat(pad));
    assert_eq!(hostile.len(), MAX_FINDING_PATH_BYTES);
    let mut coverage = sample_coverage();
    coverage.unseen_paths = vec!["src/ok.rs".to_string(), hostile];
    coverage.unseen = 2;
    coverage.reviewable = 2;
    coverage.diffs_seen = 0;
    let value = envelope_with_coverage(coverage);
    let path = write_envelope(&dir, &value);
    let validated = parse_worker_output_envelope_file(&path, &expectation(Some(secret)))
        .expect("envelope intakes");
    let meta_paths = &validated
        .result
        .meta
        .coverage
        .as_ref()
        .expect("meta coverage")
        .unseen_paths;
    let capture_paths = &validated
        .capture
        .coverage
        .as_ref()
        .expect("capture coverage")
        .unseen_paths;
    assert_eq!(meta_paths, capture_paths);
    assert!(
        meta_paths.iter().any(|path| path == "src/ok.rs"),
        "valid path survives host scrub: {meta_paths:?}"
    );
    assert!(
        meta_paths.iter().all(|path| path == "src/ok.rs"),
        "post-scrub invalid unseen path must be dropped: {meta_paths:?}"
    );
}

#[test]
fn identical_fingerprint_members_in_persisted_and_dropped_pass_coherence() {
    use caduceus::review::engine::capture::{
        assemble_capture, CaptureAssembly, CapturePrepFacts, LegWeightStamp,
    };
    use caduceus::review::engine::dedupe::dedupe_findings;
    use caduceus::review::engine::finder::FinderOutcome;
    use caduceus::review::engine::verifier::VerifiedCluster;
    use caduceus::review::finding_fingerprint;
    use caduceus::review::gate::{
        gate, GateEvidence, GateInput, PreGate, VerifierHalf, PRODUCTION_BANDS,
    };

    let mk = |id: &str, path: &str, line: u32, conf: u8, title: &str, lane: &str| Finding {
        id: id.to_string(),
        severity: Severity::Warning,
        category: Category::Correctness,
        confidence: conf,
        title: title.to_string(),
        body: format!("body of {title}"),
        path: Some(path.to_string()),
        line: Some(line),
        line_end: Some(line),
        symbol: None,
        evidence: vec![Evidence {
            path: path.to_string(),
            line_start: line,
            line_end: line,
            snippet: "let x = 1;".to_string(),
        }],
        repro: None,
        remediation: None,
        source_finder: lane.to_string(),
        verifier: None,
        legacy: false,
        finder_confidence: Some(conf),
        proposed_severity: None,
        gate: None,
    };

    let p_rep_id = finding_fingerprint(
        Category::Correctness,
        Some("src/persist.rs"),
        Some(10),
        None,
        "persisted defect",
    );
    let p_sib_id = finding_fingerprint(
        Category::Correctness,
        Some("src/persist.rs"),
        Some(12),
        None,
        "persisted sibling",
    );
    let d_rep_id = finding_fingerprint(
        Category::Correctness,
        Some("src/drop.rs"),
        Some(20),
        None,
        "dropped defect",
    );
    let d_sib_id = finding_fingerprint(
        Category::Correctness,
        Some("src/drop.rs"),
        Some(22),
        None,
        "dropped sibling",
    );

    let deduped = dedupe_findings(vec![
        mk(
            &p_rep_id,
            "src/persist.rs",
            10,
            90,
            "persisted defect",
            "core/correctness",
        ),
        mk(
            &p_rep_id,
            "src/persist.rs",
            10,
            85,
            "persisted defect dup",
            "core/security",
        ),
        mk(
            &p_sib_id,
            "src/persist.rs",
            12,
            80,
            "persisted sibling",
            "core/correctness",
        ),
        mk(
            &p_sib_id,
            "src/persist.rs",
            12,
            75,
            "persisted sibling dup",
            "core/performance",
        ),
        mk(
            &d_rep_id,
            "src/drop.rs",
            20,
            90,
            "dropped defect",
            "core/correctness",
        ),
        mk(
            &d_rep_id,
            "src/drop.rs",
            20,
            85,
            "dropped defect dup",
            "core/security",
        ),
        mk(
            &d_sib_id,
            "src/drop.rs",
            22,
            80,
            "dropped sibling",
            "core/correctness",
        ),
        mk(
            &d_sib_id,
            "src/drop.rs",
            22,
            75,
            "dropped sibling dup",
            "core/performance",
        ),
    ]);
    assert_eq!(deduped.clusters.len(), 2);

    let verified: Vec<VerifiedCluster> = deduped
        .clusters
        .iter()
        .map(|cluster| {
            let is_persisted = cluster.representative.id == p_rep_id;
            let (verdict, confidence) = if is_persisted {
                (caduceus::review::Verification::Confirmed, 90)
            } else {
                (caduceus::review::Verification::Refuted, 95)
            };
            VerifiedCluster {
                half: VerifierHalf::Outcome {
                    verdict,
                    confidence,
                    category_agrees: true,
                },
                outcome: Some(caduceus::review::VerifierOutcome {
                    verdict,
                    confidence,
                    rationale: "test verdict".to_string(),
                    category_agrees: true,
                }),
                attempts: 1,
                sends: 1,
                usage: Vec::new(),
                model_reported: None,
                span_read: SpanReadOutcome::NotAttempted,
                effort: None,
            }
        })
        .collect();
    let decisions: Vec<_> = deduped
        .clusters
        .iter()
        .zip(&verified)
        .map(|(cluster, ver)| {
            let is_persisted = cluster.representative.id == p_rep_id;
            gate(
                &GateInput {
                    pre: PreGate::Verifiable,
                    effective_severity: cluster.representative.severity,
                    finder_confidence: cluster.representative.confidence,
                    verifier: Some(ver.half),
                    evidence: GateEvidence {
                        representative_resolved: is_persisted,
                        union_n: 1,
                    },
                    category: cluster.representative.category,
                },
                PRODUCTION_BANDS,
            )
        })
        .collect();

    let mut stamp = meta();
    stamp.lane_failures = Vec::new();
    let finder = FinderOutcome {
        captures: Vec::new(),
        drops: Vec::new(),
        usage_responses: Vec::new(),
        model_used: "finder-model".to_string(),
        tool_calls: 0,
        degraded: None,
        suspect_decode_failures: 0,
        loop_stats: None,
    };
    let assembled = assemble_capture(CaptureAssembly {
        run_id: CAPTURE_RUN_ID.to_string(),
        meta_stamp: &stamp,
        degraded: false,
        degraded_reason: None,
        finder_outcome: &finder,
        clusters: &deduped.clusters,
        verified: &verified,
        decisions: &decisions,
        truncated: &deduped.truncated,
        suspect_decode_failures: 0,
        secret: None,
        lane_usage: &[],
        lane_failures: &[],
        lane_skips: &[],
        lane_loop_stats: &[],
        review_token_ceiling: 0,
        bucket_token_wall: 0,
        synth_outcome: Some("accepted".to_string()),
        synth_attempts: 1,
        ceiling_pre_gate: false,
        review_usd_ceiling_micro: 0,
        pooled_judged_micro_usd: 0,
        usd_unavailable_n: 0,
        prep_facts: CapturePrepFacts::default(),
        leg_weight_stage: String::new(),
        leg_weight_stamp: LegWeightStamp::default(),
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
    assert_eq!(assembled.clusters.len(), 1);
    assert_eq!(assembled.dropped.len(), 1);
    assert_eq!(
        assembled.clusters[0].members.len(),
        3,
        "persisted cluster retains corroborating members"
    );
    assert_eq!(
        assembled.dropped[0].absorbed_members.len(),
        3,
        "dropped row retains corroborating absorbed members"
    );

    let persisted_finding = deduped
        .clusters
        .iter()
        .find(|cluster| cluster.representative.id == p_rep_id)
        .expect("persisted cluster")
        .representative
        .clone();
    let res = ReviewResult {
        schema_version: 3,
        status: ExecutionStatus::Success,
        review: Some(Review {
            verdict: Verdict::Pass,
            summary: "ok".to_string(),
            findings: vec![persisted_finding],
        }),
        meta: stamp,
    };
    validate_capture_coherence(&res, &assembled)
        .expect("same-cluster corroborating ids pass coherence");
}

#[test]
fn cross_cluster_finding_id_collisions_and_member_only_publish_reject() {
    use caduceus::review::engine::capture::CaptureMember;

    let member = |id: &str| CaptureMember {
        finding_id: id.to_string(),
        source_finder: "core/security".to_string(),
        category: "correctness".to_string(),
        severity: Severity::Warning,
        confidence: 80,
        static_tier: None,
    };

    // Duplicate representative ID across two persisted clusters.
    let mut dup_persisted = capture();
    let second = dup_persisted.clusters[0].clone();
    dup_persisted.clusters.push(second);
    let err = validate_capture_coherence(&result(), &dup_persisted)
        .expect_err("duplicate persisted representative must reject");
    assert!(
        err.to_string().contains("more than one cluster"),
        "err: {err}"
    );

    // Duplicate representative ID across two dropped rows.
    let mut dup_dropped = capture();
    let mut dropped_row = capture_row();
    dropped_row.finding_id = "f_dropped".to_string();
    dropped_row.gate_action = "drop".to_string();
    dropped_row.gate_reason = "drop".to_string();
    dropped_row.persisted_severity = None;
    dropped_row.persisted_confidence = None;
    dup_dropped.dropped = vec![dropped_row.clone(), dropped_row];
    let err = validate_capture_coherence(&result(), &dup_dropped)
        .expect_err("duplicate dropped representative must reject");
    assert!(
        err.to_string().contains("more than one cluster"),
        "err: {err}"
    );

    // Cross-cluster member collision across persisted clusters.
    let mut cross_member = capture();
    let mut c2 = cross_member.clusters[0].clone();
    c2.representative.finding_id = "f_second".to_string();
    cross_member.clusters[0].members = vec![member("f_shared_member")];
    c2.members = vec![member("f_shared_member")];
    cross_member.clusters.push(c2);
    let err = validate_capture_coherence(&result(), &cross_member)
        .expect_err("cross-cluster member collision must reject");
    assert!(
        err.to_string().contains("more than one cluster"),
        "err: {err}"
    );

    // Published finding ID appearing only in clusters[0].members (not a rep).
    let mut member_only_cap = capture();
    member_only_cap.clusters[0].members = vec![member("f_member_only")];
    let mut member_only_res = result();
    let mut f = finding();
    f.id = "f_member_only".to_string();
    member_only_res
        .review
        .as_mut()
        .expect("review")
        .findings
        .push(f);
    let err = validate_capture_coherence(&member_only_res, &member_only_cap)
        .expect_err("published member-only finding must reject");
    assert!(
        err.to_string().contains("absent from capture accounting"),
        "err: {err}"
    );
}

#[test]
fn budgets_wire_always_emits_max_prompt_tokens() {
    use caduceus::review::engine::finder::DEFAULT_MAX_PROMPT_TOKENS;
    use caduceus::review::engine::r#loop::LoopBudgets;

    for value in [0u64, DEFAULT_MAX_PROMPT_TOKENS, 103_424, 231_424] {
        let budgets = LoopBudgets {
            max_prompt_tokens: value,
            ..LoopBudgets::default()
        };
        let wire = WorkerBudgetsWire::from_loop_budgets(&budgets);
        assert_eq!(wire.max_prompt_tokens, Some(value));
        let json = serde_json::to_value(&wire).expect("serialize wire");
        assert_eq!(
            json.get("max_prompt_tokens"),
            Some(&serde_json::json!(value)),
            "wire must always emit max_prompt_tokens for {value}"
        );
    }
}
