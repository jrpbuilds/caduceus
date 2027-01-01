//! `review.gate_mode` pins: the pure severity-verdict gate
//! against the banded rollback across the decision matrix, YAML
//! resolution (default, explicit, unknown), the OCI budgets wire
//! (`None` default, rollback, fail-closed), and the sticky
//! renderer's severity-verdict wording. Envelope-level coherence
//! and persist pins live beside their fixtures in
//! `tests/worker/oci_envelope_tail_test.rs`; the wired engine and
//! binary worker pins live in `engine_wiring_test.rs` and
//! `worker_run_test.rs`. Every assert message is static text by
//! repo rule.

use caduceus::config::{review_gate_mode, Config, GateMode, PublicationMode};
use caduceus::infra::error::CaduceusError;
use caduceus::review::engine::capture::{
    config_posture_sha256_for_config, GATE_SIGNAL_CONFIDENCE_BANDS, GATE_SIGNAL_SEVERITY_VERDICT,
};
use caduceus::review::engine::worker_run::WorkerBudgetsWire;
use caduceus::review::gate::{
    gate, gate_with_mode, GateAction, GateBands, GateDecision, GateErrorClass, GateEvidence,
    GateInput, GateReason, PreGate, VerifierHalf, GATE_DROP_MIN, GATE_HIGH_MIN, PRODUCTION_BANDS,
};
use caduceus::review::sticky_comment::{render_sticky_comment, RenderInput};
use caduceus::review::{
    Category, Evidence, Finding, GateStratum, Review, RunMeta, Severity, Verdict, Verification,
};

#[path = "../fixtures/mod.rs"]
mod fixtures;

use fixtures::tempdir;

// ---------- pure gate ----------

fn outcome(verdict: Verification, confidence: u8, agrees: bool) -> Option<VerifierHalf> {
    Some(VerifierHalf::Outcome {
        verdict,
        confidence,
        category_agrees: agrees,
    })
}

/// Verifiable, Blocking, finder 60, Confirmed@55 agreeing, evidence
/// resolved: below the high band yet a verifier-confirmed blocking row.
fn confirmed_blocking_55() -> GateInput {
    GateInput {
        pre: PreGate::Verifiable,
        effective_severity: Severity::Blocking,
        finder_confidence: 60,
        verifier: outcome(Verification::Confirmed, 55, true),
        evidence: GateEvidence {
            representative_resolved: true,
            union_n: 1,
        },
        category: Category::Correctness,
    }
}

fn with_verifier(mut input: GateInput, verifier: Option<VerifierHalf>) -> GateInput {
    input.verifier = verifier;
    input
}

fn with_evidence(mut input: GateInput, resolved: bool, union_n: usize) -> GateInput {
    input.evidence = GateEvidence {
        representative_resolved: resolved,
        union_n,
    };
    input
}

fn with_severity(mut input: GateInput, severity: Severity) -> GateInput {
    input.effective_severity = severity;
    input
}

#[allow(clippy::too_many_arguments)]
fn check(
    decision: &GateDecision,
    action: GateAction,
    severity: Option<Severity>,
    confidence: Option<u8>,
    final_confidence: Option<u8>,
    stratum: Option<GateStratum>,
    reason: GateReason,
    secondary: Option<GateReason>,
) {
    assert_eq!(decision.action, action, "action mismatch");
    assert_eq!(
        decision.persisted_severity, severity,
        "persisted severity mismatch"
    );
    assert_eq!(
        decision.persisted_confidence, confidence,
        "persisted confidence mismatch"
    );
    assert_eq!(
        decision.final_confidence, final_confidence,
        "final confidence mismatch"
    );
    assert_eq!(decision.gate_stratum, stratum, "stratum mismatch");
    assert_eq!(decision.reason, reason, "reason mismatch");
    assert_eq!(
        decision.secondary_reason, secondary,
        "secondary reason mismatch"
    );
}

#[test]
fn confirmed_blocking_below_high_band_blocks_under_severity_verdict() {
    let d = gate_with_mode(
        &confirmed_blocking_55(),
        PRODUCTION_BANDS,
        GateMode::SeverityVerdict,
    );
    check(
        &d,
        GateAction::Persist,
        Some(Severity::Blocking),
        Some(55),
        Some(55),
        Some(GateStratum::Gated),
        GateReason::ConfirmedSeverity,
        None,
    );
    assert_eq!(d.gate_signal, "severity_verdict", "signal names the mode");
}

#[test]
fn confirmed_blocking_below_high_band_caps_under_confidence_bands() {
    let d = gate_with_mode(
        &confirmed_blocking_55(),
        PRODUCTION_BANDS,
        GateMode::ConfidenceBands,
    );
    check(
        &d,
        GateAction::Persist,
        Some(Severity::Warning),
        Some(55),
        Some(55),
        Some(GateStratum::Gated),
        GateReason::BandDowngrade,
        None,
    );
    assert_eq!(d.gate_signal, "confidence_bands", "signal names the mode");
}

#[test]
fn confirmed_at_high_band_is_unchanged_under_both_modes() {
    let input = GateInput {
        finder_confidence: 95,
        verifier: outcome(Verification::Confirmed, 95, true),
        ..confirmed_blocking_55()
    };
    let sv = gate_with_mode(&input, PRODUCTION_BANDS, GateMode::SeverityVerdict);
    check(
        &sv,
        GateAction::Persist,
        Some(Severity::Blocking),
        Some(95),
        Some(95),
        Some(GateStratum::Gated),
        GateReason::ConfirmedSeverity,
        None,
    );
    let cb = gate_with_mode(&input, PRODUCTION_BANDS, GateMode::ConfidenceBands);
    check(
        &cb,
        GateAction::Persist,
        Some(Severity::Blocking),
        Some(95),
        Some(95),
        Some(GateStratum::Gated),
        GateReason::ConfirmedHigh,
        None,
    );
    // Everything but the reason and the signal is identical.
    assert_eq!(
        GateDecision {
            reason: cb.reason,
            gate_signal: cb.gate_signal,
            ..sv
        },
        cb
    );
}

#[test]
fn refuted_drops_under_both_modes() {
    let input = with_verifier(
        confirmed_blocking_55(),
        outcome(Verification::Refuted, 95, true),
    );
    for mode in [GateMode::SeverityVerdict, GateMode::ConfidenceBands] {
        let d = gate_with_mode(&input, PRODUCTION_BANDS, mode);
        check(
            &d,
            GateAction::Drop,
            None,
            None,
            Some(60),
            Some(GateStratum::Gated),
            GateReason::Refuted,
            None,
        );
    }
}

#[test]
fn below_drop_band_drops_under_both_modes() {
    assert_eq!(GATE_DROP_MIN, 40);
    assert_eq!(GATE_HIGH_MIN, 70);
    let input = with_verifier(
        confirmed_blocking_55(),
        outcome(Verification::Confirmed, GATE_DROP_MIN - 1, true),
    );
    for mode in [GateMode::SeverityVerdict, GateMode::ConfidenceBands] {
        let d = gate_with_mode(&input, PRODUCTION_BANDS, mode);
        check(
            &d,
            GateAction::Drop,
            None,
            None,
            Some(GATE_DROP_MIN - 1),
            Some(GateStratum::Gated),
            GateReason::BelowDropBand,
            None,
        );
    }
    // The drop band's floor persists: 40 is not below it.
    let floor = with_verifier(
        confirmed_blocking_55(),
        outcome(Verification::Confirmed, 40, true),
    );
    let d = gate_with_mode(&floor, PRODUCTION_BANDS, GateMode::SeverityVerdict);
    check(
        &d,
        GateAction::Persist,
        Some(Severity::Blocking),
        Some(40),
        Some(40),
        Some(GateStratum::Gated),
        GateReason::ConfirmedSeverity,
        None,
    );
}

#[test]
fn uncertain_still_caps_under_severity_verdict() {
    let input = with_verifier(
        confirmed_blocking_55(),
        outcome(Verification::Uncertain, 95, false),
    );
    let d = gate_with_mode(&input, PRODUCTION_BANDS, GateMode::SeverityVerdict);
    check(
        &d,
        GateAction::Persist,
        Some(Severity::Warning),
        Some(60),
        Some(60),
        Some(GateStratum::Gated),
        GateReason::BandDowngrade,
        Some(GateReason::CategoryMismatch),
    );
    // Band reason follows the severity under the new mode too.
    let warning = with_severity(input.clone(), Severity::Warning);
    let d = gate_with_mode(&warning, PRODUCTION_BANDS, GateMode::SeverityVerdict);
    assert_eq!(d.reason, GateReason::BandHold, "warning band hold");
    let suggestion = with_severity(input, Severity::Suggestion);
    let d = gate_with_mode(&suggestion, PRODUCTION_BANDS, GateMode::SeverityVerdict);
    assert_eq!(
        d.reason,
        GateReason::SuggestionBandHold,
        "suggestion band hold"
    );
}

#[test]
fn evidence_missing_still_caps_under_severity_verdict() {
    for (resolved, union_n) in [(false, 1), (true, 0)] {
        let input = with_evidence(confirmed_blocking_55(), resolved, union_n);
        let d = gate_with_mode(&input, PRODUCTION_BANDS, GateMode::SeverityVerdict);
        check(
            &d,
            GateAction::Persist,
            Some(Severity::Warning),
            Some(55),
            Some(55),
            Some(GateStratum::Gated),
            GateReason::EvidenceMissing,
            None,
        );
    }
}

#[test]
fn category_mismatch_on_blocking_still_caps_under_severity_verdict() {
    let input = with_verifier(
        confirmed_blocking_55(),
        outcome(Verification::Confirmed, 55, false),
    );
    let d = gate_with_mode(&input, PRODUCTION_BANDS, GateMode::SeverityVerdict);
    check(
        &d,
        GateAction::Persist,
        Some(Severity::Warning),
        Some(55),
        Some(55),
        Some(GateStratum::Gated),
        GateReason::CategoryMismatch,
        None,
    );
}

#[test]
fn non_blocking_mismatch_keeps_severity_with_retained_secondary() {
    let input = with_severity(
        with_verifier(
            confirmed_blocking_55(),
            outcome(Verification::Confirmed, 55, false),
        ),
        Severity::Warning,
    );
    let d = gate_with_mode(&input, PRODUCTION_BANDS, GateMode::SeverityVerdict);
    check(
        &d,
        GateAction::Persist,
        Some(Severity::Warning),
        Some(55),
        Some(55),
        Some(GateStratum::Gated),
        GateReason::ConfirmedSeverity,
        Some(GateReason::CategoryMismatch),
    );
}

#[test]
fn pass_through_error_and_drop_rows_carry_the_mode_signal() {
    for mode in [GateMode::SeverityVerdict, GateMode::ConfidenceBands] {
        let signal = mode.as_str();
        let mut input = confirmed_blocking_55();
        for pre in [PreGate::Legacy, PreGate::StaticExempt, PreGate::GateOff] {
            input.pre = pre;
            let d = gate_with_mode(&input, PRODUCTION_BANDS, mode);
            assert_eq!(d.action, GateAction::Persist, "pass-through persists");
            assert_eq!(d.gate_signal, signal, "pass-through signal");
        }
        input.pre = PreGate::Verifiable;
        input.verifier = Some(VerifierHalf::Error(GateErrorClass::TransportTransient));
        assert_eq!(
            gate_with_mode(&input, PRODUCTION_BANDS, mode).gate_signal,
            signal,
            "verifier error signal"
        );
        input.verifier = outcome(Verification::Refuted, 95, true);
        assert_eq!(
            gate_with_mode(&input, PRODUCTION_BANDS, mode).gate_signal,
            signal,
            "drop signal"
        );
    }
}

#[test]
fn confidence_bands_matches_legacy_gate_across_the_matrix() {
    // Every row the legacy gate can produce, over both band pairs:
    // the rollback must be byte-identical to `gate()`.
    let bands = [
        PRODUCTION_BANDS,
        GateBands {
            high_min: 80,
            drop_min: 40,
        },
        GateBands {
            high_min: 60,
            drop_min: 50,
        },
    ];
    let mut inputs: Vec<GateInput> = Vec::new();
    for pre in [
        PreGate::Legacy,
        PreGate::StaticExempt,
        PreGate::GateOff,
        PreGate::Verifiable,
    ] {
        for severity in [Severity::Blocking, Severity::Warning, Severity::Suggestion] {
            for finder in [0u8, 39, 40, 55, 69, 70, 95] {
                for verifier in [
                    None,
                    Some(VerifierHalf::Error(GateErrorClass::DecodeFailed)),
                    Some(VerifierHalf::Error(GateErrorClass::BudgetExhausted)),
                    outcome(Verification::Refuted, 95, true),
                    outcome(Verification::Uncertain, 95, true),
                    outcome(Verification::Uncertain, 30, false),
                    outcome(Verification::Confirmed, 39, true),
                    outcome(Verification::Confirmed, 40, true),
                    outcome(Verification::Confirmed, 55, true),
                    outcome(Verification::Confirmed, 55, false),
                    outcome(Verification::Confirmed, 69, false),
                    outcome(Verification::Confirmed, 70, true),
                    outcome(Verification::Confirmed, 80, false),
                    outcome(Verification::Confirmed, 100, true),
                ] {
                    for (resolved, union_n) in [(true, 1), (false, 1), (true, 0), (false, 0)] {
                        // A verifiable row without a verifier half is a
                        // documented caller-owned precondition violation;
                        // it has no place in a decision sweep.
                        if pre == PreGate::Verifiable && verifier.is_none() {
                            continue;
                        }
                        inputs.push(GateInput {
                            pre,
                            effective_severity: severity,
                            finder_confidence: finder,
                            verifier,
                            evidence: GateEvidence {
                                representative_resolved: resolved,
                                union_n,
                            },
                            category: Category::Correctness,
                        });
                    }
                }
            }
        }
    }
    assert!(inputs.len() > 4_000, "matrix breadth");
    for band in bands {
        for input in &inputs {
            let legacy = gate(input, band);
            assert_eq!(
                legacy.gate_signal, GATE_SIGNAL_CONFIDENCE_BANDS,
                "legacy gate stamps the banded signal"
            );
            assert_eq!(
                gate_with_mode(input, band, GateMode::ConfidenceBands),
                legacy,
                "rollback must be byte-identical"
            );
            let rolled = gate_with_mode(input, band, GateMode::SeverityVerdict);
            assert_eq!(
                rolled.gate_signal, GATE_SIGNAL_SEVERITY_VERDICT,
                "signal names the mode"
            );
            // Rows 1–7 and 10–11 are shared: past the signal, a
            // decision may only re-reason a confirmed row, never
            // flip a drop into a persist or vice versa.
            let normalized = GateDecision {
                gate_signal: rolled.gate_signal,
                ..legacy
            };
            if rolled != normalized {
                assert_eq!(rolled.action, legacy.action, "action never differs");
                assert_eq!(
                    rolled.gate_stratum, legacy.gate_stratum,
                    "stratum never differs"
                );
                assert!(
                    matches!(
                        legacy.reason,
                        GateReason::ConfirmedHigh
                            | GateReason::BandDowngrade
                            | GateReason::BandHold
                            | GateReason::SuggestionBandHold
                    ),
                    "only confirmed rows re-reason under the new mode"
                );
                assert!(
                    matches!(
                        rolled.reason,
                        GateReason::ConfirmedSeverity
                            | GateReason::EvidenceMissing
                            | GateReason::CategoryMismatch
                    ),
                    "re-reasoned rows land on the confirmed-path reasons"
                );
            }
        }
    }
}

#[test]
fn gate_mode_wire_names_and_default() {
    assert_eq!(
        GateMode::default(),
        GateMode::SeverityVerdict,
        "default mode"
    );
    assert_eq!(GateMode::SeverityVerdict.as_str(), "severity_verdict");
    assert_eq!(GateMode::ConfidenceBands.as_str(), "confidence_bands");
    assert_eq!(
        GateMode::parse_wire("severity_verdict"),
        Some(GateMode::SeverityVerdict)
    );
    assert_eq!(
        GateMode::parse_wire("confidence_bands"),
        Some(GateMode::ConfidenceBands)
    );
    for unknown in [
        "",
        "SEVERITY_VERDICT",
        "severity-verdict",
        "banana",
        "confidence",
    ] {
        assert_eq!(GateMode::parse_wire(unknown), None, "unknown wire value");
    }
    assert_eq!(GateReason::ConfirmedSeverity.as_str(), "confirmed_severity");
    assert_eq!(
        GATE_SIGNAL_SEVERITY_VERDICT,
        GateMode::SeverityVerdict.as_str(),
        "capture constant matches the mode"
    );
    assert_eq!(
        GATE_SIGNAL_CONFIDENCE_BANDS,
        GateMode::ConfidenceBands.as_str(),
        "capture constant matches the mode"
    );
    // Serde (the `ReviewConfig` field): wire names round-trip.
    let mode: GateMode =
        serde_yaml::from_str("severity_verdict").expect("serde parses the default");
    assert_eq!(mode, GateMode::SeverityVerdict);
    let mode: GateMode =
        serde_yaml::from_str("confidence_bands").expect("serde parses the rollback");
    assert_eq!(mode, GateMode::ConfidenceBands);
    assert!(
        serde_yaml::from_str::<GateMode>("banana").is_err(),
        "serde refuses unknown variants"
    );
}

// ---------- config ----------

fn load(body: &str) -> Result<Config, CaduceusError> {
    let dir = tempdir("gate-mode-cfg");
    let path = dir.join("config.yaml");
    let body = body.replace("__TMP__", &dir.to_string_lossy());
    std::fs::write(&path, body).expect("write config");
    Config::load_from(&path)
}

fn review_body(review_lines: &str) -> String {
    format!(
        "state_dir: \"__TMP__/state\"\n\
         watched_repos: [\"owner/repo\"]\n\
         review:\n{review_lines}"
    )
}

#[test]
fn yaml_absent_gate_mode_defaults_to_severity_verdict() {
    let cfg = load(&review_body("  engine: in_process\n")).expect("config loads");
    let ar = cfg.review().expect("review block present");
    assert_eq!(
        ar.gate_mode,
        GateMode::SeverityVerdict,
        "absent key default"
    );
    assert_eq!(review_gate_mode(&cfg), GateMode::SeverityVerdict);
}

#[test]
fn yaml_explicit_gate_modes_resolve() {
    for (line, want) in [
        ("  gate_mode: severity_verdict\n", GateMode::SeverityVerdict),
        ("  gate_mode: confidence_bands\n", GateMode::ConfidenceBands),
    ] {
        let cfg = load(&review_body(line)).expect("config loads");
        assert_eq!(
            cfg.review().expect("review block").gate_mode,
            want,
            "line: {line:?}"
        );
        assert_eq!(review_gate_mode(&cfg), want, "accessor: {line:?}");
    }
}

#[test]
fn yaml_unknown_gate_mode_is_hard_error() {
    let err = load(&review_body("  gate_mode: banana\n")).expect_err("unknown mode must fail");
    match &err {
        CaduceusError::Config(msg) => {
            assert!(msg.contains("review.gate_mode"), "error: {msg:?}");
            assert!(msg.contains("banana"), "error: {msg:?}");
            assert!(msg.contains("severity_verdict"), "error: {msg:?}");
            assert!(msg.contains("confidence_bands"), "error: {msg:?}");
        }
        other => panic!("expected CaduceusError::Config; got: {other:?}"),
    }
}

#[test]
fn yaml_null_gate_mode_is_rejected() {
    let err = load(&review_body("  gate_mode: null\n")).expect_err("null must fail");
    let msg = format!("{err}");
    assert!(msg.contains("explicit null"), "error: {msg}");
    assert!(
        !msg.contains("unknown value"),
        "null is not an unknown value: {msg}"
    );
}

#[test]
fn absent_review_block_resolves_the_default_mode() {
    let root = tempdir("gate-mode-no-block");
    let cfg = Config::test_defaults(&root);
    assert!(
        cfg.review().is_none(),
        "test defaults carry no review block"
    );
    assert_eq!(
        review_gate_mode(&cfg),
        GateMode::SeverityVerdict,
        "no block reads as the default mode"
    );
}

#[test]
fn apply_gate_mode_creates_absent_block_with_absent_key_defaults() {
    let root = tempdir("gate-mode-apply");
    let mut cfg = Config::test_defaults(&root);
    let before = caduceus::infra::config::review_token_ceiling(&cfg);
    cfg.apply_gate_mode(GateMode::ConfidenceBands);
    let ar = cfg.review().expect("block created");
    assert_eq!(ar.gate_mode, GateMode::ConfidenceBands);
    assert_eq!(
        caduceus::infra::config::review_token_ceiling(&cfg),
        before,
        "transplant leaves the token-ceiling accessor unchanged"
    );
    assert_eq!(ar.publication_mode, PublicationMode::Update);
    // An existing block only changes the one field.
    cfg.apply_gate_mode(GateMode::SeverityVerdict);
    assert_eq!(
        cfg.review().expect("block retained").gate_mode,
        GateMode::SeverityVerdict
    );
}

#[test]
fn config_posture_binds_the_gate_mode() {
    let root = tempdir("gate-mode-posture");
    let mut cfg = Config::test_defaults(&root);
    cfg.apply_gate_mode(GateMode::SeverityVerdict);
    let sv =
        config_posture_sha256_for_config(&cfg, "m", "v", false, false, false, "severity_verdict");
    let cb =
        config_posture_sha256_for_config(&cfg, "m", "v", false, false, false, "confidence_bands");
    assert_eq!(sv.len(), 64, "sha256 hex");
    assert_ne!(sv, cb, "posture hash binds the gate signal");
}

// ---------- OCI budgets wire ----------

fn budgets_wire() -> WorkerBudgetsWire {
    WorkerBudgetsWire {
        max_rounds: 40,
        max_calls: 120,
        max_tool_bytes: 2_000_000,
        max_tokens: 5_000_000,
        max_prompt_tokens: None,
        diet_retain_keys: 8,
        diet_retain_bytes: None,
        deadline_secs: Some(3600),
        review_token_ceiling: None,
        usd_ceiling_micro: None,
        usd_rates: Default::default(),
        usd_pricing_lookup: false,
        tool_batching: false,
        coverage_token_nudge: false,
        saturation_clean_exit_guard: false,
        gate_mode: None,
    }
}

#[test]
fn budgets_wire_omits_default_gate_mode_and_reads_absent_as_default() {
    let json = serde_json::to_value(budgets_wire()).expect("serialize");
    assert!(
        json.get("gate_mode").is_none(),
        "default envelope carries no gate_mode key"
    );
    let text = serde_json::to_string(&json).expect("text");
    let parsed: WorkerBudgetsWire = serde_json::from_str(&text).expect("round-trip");
    assert_eq!(parsed.gate_mode, None, "absent reads as None");
    assert_eq!(parsed, budgets_wire(), "round-trip is exact");
    assert_eq!(
        parsed.gate_mode().expect("absent resolves"),
        GateMode::SeverityVerdict,
        "absent resolves to the default mode"
    );
}

#[test]
fn budgets_wire_gate_mode_variants() {
    for (wire, want) in [
        ("severity_verdict", GateMode::SeverityVerdict),
        ("confidence_bands", GateMode::ConfidenceBands),
    ] {
        let json = serde_json::to_value(budgets_wire()).expect("serialize");
        let mut json = json;
        json["gate_mode"] = serde_json::json!(wire);
        let parsed: WorkerBudgetsWire =
            serde_json::from_value(json).expect("mode-bearing envelope parses");
        assert_eq!(parsed.gate_mode().expect("resolves"), want, "wire: {wire}");
        let text = serde_json::to_string(&parsed).expect("text");
        assert!(
            text.contains(&format!("\"gate_mode\":\"{wire}\"")),
            "explicit mode rides the wire"
        );
    }
    // Rollback wire: the host stamps only the non-default mode.
    let mut wire = budgets_wire();
    wire.gate_mode = Some(GateMode::ConfidenceBands.as_str().to_string());
    assert_eq!(
        wire.gate_mode().expect("resolves"),
        GateMode::ConfidenceBands
    );
}

#[test]
fn budgets_wire_unknown_gate_mode_fails_closed() {
    let json = serde_json::to_value(budgets_wire()).expect("serialize");
    let mut json = json;
    json["gate_mode"] = serde_json::json!("banana");
    let parsed: WorkerBudgetsWire = serde_json::from_value(json).expect("wire shape parses");
    let err = parsed.gate_mode().expect_err("unknown mode must refuse");
    let text = err.to_string();
    assert!(
        text.contains("budgets.gate_mode"),
        "err names the field: {text}"
    );
    assert!(text.contains("banana"), "err names the value: {text}");
    assert!(
        text.contains("refusing envelope"),
        "err names the action: {text}"
    );
    // Null is not the default — it is a malformed envelope.
    let mut json = serde_json::to_value(budgets_wire()).expect("serialize");
    json["gate_mode"] = serde_json::Value::Null;
    assert!(
        serde_json::from_value::<WorkerBudgetsWire>(json).is_err(),
        "null gate_mode rejects at deserialize"
    );
}

// ---------- sticky rendering ----------

const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

fn meta(gate_mode: Option<&str>) -> RunMeta {
    RunMeta {
        engine_version: "caduceus-engine-3".to_string(),
        finder_model: Some("test-model".to_string()),
        verifier_model: None,
        synth_model: None,
        usage: None,
        tool_calls: 0,
        started_at: None,
        finished_at: None,
        migrated_from_schema_version: None,
        rubric_version: Some(1),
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
        gate_mode: gate_mode.map(str::to_string),
        coverage: None,
    }
}

fn finding(title: &str, severity: Severity, confidence: u8) -> Finding {
    Finding {
        id: "f_0123456789abcdef0123456789abcdef".to_string(),
        severity,
        category: Category::Security,
        confidence,
        title: title.to_string(),
        body: "body text".to_string(),
        path: Some("src/main.rs".to_string()),
        line: Some(12),
        line_end: Some(12),
        symbol: None,
        evidence: vec![Evidence {
            path: "src/main.rs".to_string(),
            line_start: 12,
            line_end: 12,
            snippet: "let x = 1;".to_string(),
        }],
        repro: None,
        remediation: Some("use env".to_string()),
        source_finder: "core".to_string(),
        verifier: None,
        legacy: false,
        finder_confidence: Some(confidence),
        proposed_severity: None,
        gate: Some(GateStratum::Gated),
    }
}

fn review(findings: Vec<Finding>) -> Review {
    Review {
        verdict: if findings.iter().any(|f| f.severity == Severity::Blocking) {
            Verdict::Fail
        } else {
            Verdict::Pass
        },
        summary: "summary".to_string(),
        findings,
    }
}

fn input<'a>(review: &'a Review, meta: Option<&'a RunMeta>) -> RenderInput<'a> {
    RenderInput {
        review,
        meta,
        reviewed_head_sha: SHA,
        current_head_sha: None,
        review_generation: 1,
        publication_mode: PublicationMode::Update,
        repo_full_name: None,
        show_spend: false,
        min_display_confidence: None,
    }
}

#[test]
fn sticky_severity_verdict_fail_renders_rationale_and_display_only_confidence() {
    let r = review(vec![
        finding("hardcoded secret", Severity::Blocking, 55),
        finding("weak hash", Severity::Warning, 65),
    ]);
    let m = meta(Some("severity_verdict"));
    let out = render_sticky_comment(&input(&r, Some(&m)));
    assert!(
        out.contains("## ❌ Auto review: FAIL — **1 blocking, 1 warning**"),
        "heading:\n{out}"
    );
    assert!(
        out.contains(
            "Blocking verdict by severity: persisted blocking findings fail the review; \
             confidence is display-only.\n"
        ),
        "fail rationale under the severity-verdict gate:\n{out}"
    );
    assert_eq!(
        out.matches("confidence is display-only").count(),
        1,
        "rationale renders once, not per finding:\n{out}"
    );
    let details: Vec<&str> = out
        .lines()
        .filter(|line| line.starts_with("<details><summary><strong>"))
        .collect();
    assert_eq!(details.len(), 2, "both findings render details");
    for line in details {
        assert!(
            line.contains("confidence 55% (display-only)")
                || line.contains("confidence 65% (display-only)"),
            "details mark confidence display-only:\n{line}"
        );
    }
    assert!(
        !out.contains("confidence 55%</summary>"),
        "bare confidence summary is gone"
    );
}

#[test]
fn sticky_severity_verdict_pass_renders_no_rationale() {
    let r = review(vec![finding("weak hash", Severity::Warning, 65)]);
    let m = meta(Some("severity_verdict"));
    let out = render_sticky_comment(&input(&r, Some(&m)));
    assert!(
        out.contains("## ✅ Auto review: PASS"),
        "pass heading:\n{out}"
    );
    assert!(
        !out.contains("Blocking verdict by severity"),
        "no rationale on pass:\n{out}"
    );
    assert!(
        out.contains("confidence 65% (display-only)"),
        "details still mark display-only:\n{out}"
    );
}

#[test]
fn sticky_confidence_bands_and_unstamped_render_byte_identical_to_legacy() {
    // The rollback and pre-mode rows keep the legacy shape: no
    // rationale line, bare confidence summary, identical bytes.
    let r = review(vec![
        finding("hardcoded secret", Severity::Blocking, 55),
        finding("weak hash", Severity::Warning, 65),
    ]);
    let banded = render_sticky_comment(&input(&r, Some(&meta(Some("confidence_bands")))));
    let unstamped = render_sticky_comment(&input(&r, Some(&meta(None))));
    assert_eq!(
        banded, unstamped,
        "banded and unstamped renders are identical"
    );
    assert!(
        !banded.contains("Blocking verdict by severity"),
        "no rationale:\n{banded}"
    );
    assert!(
        !banded.contains("display-only"),
        "no display-only note:\n{banded}"
    );
    assert!(
        banded.contains("confidence 55%</summary>"),
        "bare confidence summary:\n{banded}"
    );
    assert!(
        banded.contains("confidence 65%</summary>"),
        "bare confidence summary:\n{banded}"
    );
}

#[test]
fn sticky_unknown_gate_mode_stamp_reads_as_legacy() {
    let r = review(vec![finding("hardcoded secret", Severity::Blocking, 55)]);
    let out = render_sticky_comment(&input(&r, Some(&meta(Some("banana")))));
    assert_eq!(
        out,
        render_sticky_comment(&input(&r, Some(&meta(None)))),
        "unknown stamp is legacy"
    );
}
