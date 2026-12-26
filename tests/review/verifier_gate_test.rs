//! Slice-0 pure gate pins (Step D): fabricated inputs → exact
//! `GateDecision` per the G-matrix. No I/O, no stamps (SQ-2):
//! every failure message below is static text by design.

use caduceus::review::gate::{
    apply_decision, gate, static_path_guard_applies, GateAction, GateBands, GateDecision,
    GateErrorClass, GateEvidence, GateInput, GateReason, PreGate, VerifierHalf, GATE_DROP_MIN,
    GATE_HIGH_MIN, PRODUCTION_BANDS,
};
use caduceus::review::{
    Category, FindingV3, GateStratum, Severity, Verification, VerifierOutcomeV3,
};

fn outcome(verdict: Verification, confidence: u8, agrees: bool) -> Option<VerifierHalf> {
    Some(VerifierHalf::Outcome {
        verdict,
        confidence,
        category_agrees: agrees,
    })
}

/// Default fabricated input (spec §2 intro): correctness,
/// Verifiable, D=Blocking, finder 95, Confirmed@95 agrees,
/// evidence {true, 1}.
fn base_input() -> GateInput {
    GateInput {
        pre: PreGate::Verifiable,
        effective_severity: Severity::Blocking,
        finder_confidence: 95,
        verifier: outcome(Verification::Confirmed, 95, true),
        evidence: GateEvidence {
            representative_resolved: true,
            union_n: 1,
        },
        category: Category::Correctness,
    }
}

#[allow(clippy::too_many_arguments)]
fn check(
    input: &GateInput,
    action: GateAction,
    severity: Option<Severity>,
    persisted_confidence: Option<u8>,
    final_confidence: Option<u8>,
    stratum: Option<GateStratum>,
    reason: GateReason,
    secondary: Option<GateReason>,
) {
    let d = gate(input, PRODUCTION_BANDS);
    assert_eq!(d.action, action, "action mismatch");
    assert_eq!(
        d.persisted_severity, severity,
        "persisted severity mismatch"
    );
    assert_eq!(
        d.persisted_confidence, persisted_confidence,
        "persisted confidence mismatch"
    );
    assert_eq!(
        d.final_confidence, final_confidence,
        "final confidence mismatch"
    );
    assert_eq!(d.gate_stratum, stratum, "gate stratum mismatch");
    assert_eq!(d.reason, reason, "primary reason mismatch");
    assert_eq!(d.secondary_reason, secondary, "secondary reason mismatch");
}

// ---------------------------------------------------------------------------
// §2.0 pass-through rows 1–3
// ---------------------------------------------------------------------------

#[test]
fn p1_legacy_persists_unchanged() {
    let mut input = base_input();
    input.pre = PreGate::Legacy;
    input.finder_confidence = 55;
    input.verifier = None;
    check(
        &input,
        GateAction::Persist,
        Some(Severity::Blocking),
        Some(55),
        None,
        None,
        GateReason::LegacyExcluded,
        None,
    );
}

#[test]
fn p2_static_exempt_persists_unchanged() {
    let mut input = base_input();
    input.pre = PreGate::StaticExempt;
    input.verifier = None;
    input.evidence = GateEvidence {
        representative_resolved: false,
        union_n: 0,
    };
    check(
        &input,
        GateAction::Persist,
        Some(Severity::Blocking),
        Some(95),
        None,
        Some(GateStratum::StaticExempt),
        GateReason::StaticExempt,
        None,
    );
}

#[test]
fn p3_gate_off_persists_unchanged() {
    let mut input = base_input();
    input.pre = PreGate::GateOff;
    input.finder_confidence = 80;
    input.verifier = None;
    check(
        &input,
        GateAction::Persist,
        Some(Severity::Blocking),
        Some(80),
        None,
        Some(GateStratum::GateOff),
        GateReason::GateOff,
        None,
    );
}

#[test]
fn p2_suggestion_static_exempt_persists_unchanged() {
    let mut input = base_input();
    input.pre = PreGate::StaticExempt;
    input.effective_severity = Severity::Suggestion;
    input.verifier = None;
    check(
        &input,
        GateAction::Persist,
        Some(Severity::Suggestion),
        Some(95),
        None,
        Some(GateStratum::StaticExempt),
        GateReason::StaticExempt,
        None,
    );
}

#[test]
fn p3_suggestion_gate_off_persists_unchanged() {
    let mut input = base_input();
    input.pre = PreGate::GateOff;
    input.effective_severity = Severity::Suggestion;
    input.finder_confidence = 80;
    input.verifier = None;
    check(
        &input,
        GateAction::Persist,
        Some(Severity::Suggestion),
        Some(80),
        None,
        Some(GateStratum::GateOff),
        GateReason::GateOff,
        None,
    );
}

// ---------------------------------------------------------------------------
// §2.1 G1–G11, G15
// ---------------------------------------------------------------------------

#[test]
fn g1_high_band_boundary_inclusive() {
    let mut input = base_input();
    input.finder_confidence = 70;
    input.verifier = outcome(Verification::Confirmed, 100, true);
    check(
        &input,
        GateAction::Persist,
        Some(Severity::Blocking),
        Some(70),
        Some(70),
        Some(GateStratum::Gated),
        GateReason::ConfirmedHigh,
        None,
    );
}

#[test]
fn g2_just_below_high_band_downgrades() {
    let mut input = base_input();
    input.finder_confidence = 69;
    input.verifier = outcome(Verification::Confirmed, 100, true);
    check(
        &input,
        GateAction::Persist,
        Some(Severity::Warning),
        Some(69),
        Some(69),
        Some(GateStratum::Gated),
        GateReason::BandDowngrade,
        None,
    );
}

#[test]
fn g3_uncertain_verdict_gates_blocking_at_high_confidence() {
    let mut input = base_input();
    input.verifier = outcome(Verification::Uncertain, 95, true);
    check(
        &input,
        GateAction::Persist,
        Some(Severity::Warning),
        Some(95),
        Some(95),
        Some(GateStratum::Gated),
        GateReason::BandDowngrade,
        None,
    );
}

#[test]
fn g4_refuted_drops() {
    let mut input = base_input();
    input.verifier = outcome(Verification::Refuted, 95, true);
    check(
        &input,
        GateAction::Drop,
        None,
        None,
        Some(95),
        Some(GateStratum::Gated),
        GateReason::Refuted,
        None,
    );
}

#[test]
fn g5_below_drop_band_drops() {
    let mut input = base_input();
    input.finder_confidence = 39;
    input.verifier = outcome(Verification::Confirmed, 95, true);
    check(
        &input,
        GateAction::Drop,
        None,
        None,
        Some(39),
        Some(GateStratum::Gated),
        GateReason::BelowDropBand,
        None,
    );
}

#[test]
fn g6_drop_boundary_inclusive_persists() {
    let mut input = base_input();
    input.finder_confidence = 40;
    input.verifier = outcome(Verification::Confirmed, 100, true);
    check(
        &input,
        GateAction::Persist,
        Some(Severity::Warning),
        Some(40),
        Some(40),
        Some(GateStratum::Gated),
        GateReason::BandDowngrade,
        None,
    );
}

#[test]
fn g7_suggestion_uncertain_never_promoted() {
    let mut input = base_input();
    input.effective_severity = Severity::Suggestion;
    input.finder_confidence = 80;
    input.verifier = outcome(Verification::Uncertain, 80, true);
    check(
        &input,
        GateAction::Persist,
        Some(Severity::Suggestion),
        Some(80),
        Some(80),
        Some(GateStratum::Gated),
        GateReason::SuggestionBandHold,
        None,
    );
}

#[test]
fn g7b_warning_uncertain_band_hold() {
    let mut input = base_input();
    input.effective_severity = Severity::Warning;
    input.finder_confidence = 80;
    input.verifier = outcome(Verification::Uncertain, 80, true);
    check(
        &input,
        GateAction::Persist,
        Some(Severity::Warning),
        Some(80),
        Some(80),
        Some(GateStratum::Gated),
        GateReason::BandHold,
        None,
    );
}

#[test]
fn g8_suggestion_confirmed_high_stays_suggestion() {
    let mut input = base_input();
    input.effective_severity = Severity::Suggestion;
    input.finder_confidence = 100;
    input.verifier = outcome(Verification::Confirmed, 100, true);
    check(
        &input,
        GateAction::Persist,
        Some(Severity::Suggestion),
        Some(100),
        Some(100),
        Some(GateStratum::Gated),
        GateReason::ConfirmedHigh,
        None,
    );
}

#[test]
fn g9_suggestion_evidence_missing_stays_suggestion() {
    let mut input = base_input();
    input.effective_severity = Severity::Suggestion;
    input.finder_confidence = 100;
    input.verifier = outcome(Verification::Confirmed, 100, true);
    input.evidence = GateEvidence {
        representative_resolved: true,
        union_n: 0,
    };
    check(
        &input,
        GateAction::Persist,
        Some(Severity::Suggestion),
        Some(100),
        Some(100),
        Some(GateStratum::Gated),
        GateReason::EvidenceMissing,
        None,
    );
}

#[test]
fn g10_evidence_missing_caps_blocking_to_warning() {
    let mut input = base_input();
    input.category = Category::Security;
    input.finder_confidence = 90;
    input.verifier = outcome(Verification::Confirmed, 90, true);
    input.evidence = GateEvidence {
        representative_resolved: true,
        union_n: 0,
    };
    check(
        &input,
        GateAction::Persist,
        Some(Severity::Warning),
        Some(90),
        Some(90),
        Some(GateStratum::Gated),
        GateReason::EvidenceMissing,
        None,
    );
}

#[test]
fn g11_unresolved_representative_with_union_caps_to_warning() {
    let mut input = base_input();
    input.effective_severity = Severity::Warning;
    input.finder_confidence = 90;
    input.verifier = outcome(Verification::Confirmed, 90, true);
    input.evidence = GateEvidence {
        representative_resolved: false,
        union_n: 3,
    };
    check(
        &input,
        GateAction::Persist,
        Some(Severity::Warning),
        Some(90),
        Some(90),
        Some(GateStratum::Gated),
        GateReason::EvidenceMissing,
        None,
    );
}

#[test]
fn g15_suggestion_below_drop_band_drops() {
    let mut input = base_input();
    input.effective_severity = Severity::Suggestion;
    input.finder_confidence = 39;
    input.verifier = outcome(Verification::Confirmed, 100, true);
    check(
        &input,
        GateAction::Drop,
        None,
        None,
        Some(39),
        Some(GateStratum::Gated),
        GateReason::BelowDropBand,
        None,
    );
}

// ---------------------------------------------------------------------------
// §2.2 G18, G20, G21 family, G22, G16/G19 gate halves
// ---------------------------------------------------------------------------

#[test]
fn g18_uncertain_below_drop_drops_for_every_severity() {
    for d in [Severity::Blocking, Severity::Warning, Severity::Suggestion] {
        let mut input = base_input();
        input.effective_severity = d;
        input.finder_confidence = 30;
        input.verifier = outcome(Verification::Uncertain, 90, true);
        check(
            &input,
            GateAction::Drop,
            None,
            None,
            Some(30),
            Some(GateStratum::Gated),
            GateReason::BelowDropBand,
            None,
        );
    }
}

#[test]
fn g20_gate_row_unresolved_representative_with_union() {
    let mut input = base_input();
    input.finder_confidence = 90;
    input.verifier = outcome(Verification::Confirmed, 90, true);
    input.evidence = GateEvidence {
        representative_resolved: false,
        union_n: 2,
    };
    check(
        &input,
        GateAction::Persist,
        Some(Severity::Warning),
        Some(90),
        Some(90),
        Some(GateStratum::Gated),
        GateReason::EvidenceMissing,
        None,
    );
}

#[test]
fn g21_category_mismatch_primary_over_confirmed_high() {
    let mut input = base_input();
    input.verifier = outcome(Verification::Confirmed, 95, false);
    check(
        &input,
        GateAction::Persist,
        Some(Severity::Warning),
        Some(95),
        Some(95),
        Some(GateStratum::Gated),
        GateReason::CategoryMismatch,
        None,
    );
}

#[test]
fn g21b_evidence_missing_primary_mismatch_secondary() {
    let mut input = base_input();
    input.verifier = outcome(Verification::Confirmed, 95, false);
    input.evidence = GateEvidence {
        representative_resolved: true,
        union_n: 0,
    };
    check(
        &input,
        GateAction::Persist,
        Some(Severity::Warning),
        Some(95),
        Some(95),
        Some(GateStratum::Gated),
        GateReason::EvidenceMissing,
        Some(GateReason::CategoryMismatch),
    );
}

#[test]
fn g21c_suggestion_mismatch_keeps_confirmed_high_primary() {
    let mut input = base_input();
    input.effective_severity = Severity::Suggestion;
    input.finder_confidence = 100;
    input.verifier = outcome(Verification::Confirmed, 100, false);
    check(
        &input,
        GateAction::Persist,
        Some(Severity::Suggestion),
        Some(100),
        Some(100),
        Some(GateStratum::Gated),
        GateReason::ConfirmedHigh,
        Some(GateReason::CategoryMismatch),
    );
}

#[test]
fn g21d_mid_band_mismatch_secondary() {
    let mut input = base_input();
    input.finder_confidence = 50;
    input.verifier = outcome(Verification::Confirmed, 50, false);
    check(
        &input,
        GateAction::Persist,
        Some(Severity::Warning),
        Some(50),
        Some(50),
        Some(GateStratum::Gated),
        GateReason::BandDowngrade,
        Some(GateReason::CategoryMismatch),
    );
}

#[test]
fn g21e_uncertain_mismatch_secondary() {
    let mut input = base_input();
    input.finder_confidence = 80;
    input.verifier = outcome(Verification::Uncertain, 80, false);
    check(
        &input,
        GateAction::Persist,
        Some(Severity::Warning),
        Some(80),
        Some(80),
        Some(GateStratum::Gated),
        GateReason::BandDowngrade,
        Some(GateReason::CategoryMismatch),
    );
}

#[test]
fn g22_collision_evidence_first_over_mismatch() {
    let mut input = base_input();
    input.finder_confidence = 90;
    input.verifier = outcome(Verification::Confirmed, 90, false);
    input.evidence = GateEvidence {
        representative_resolved: true,
        union_n: 0,
    };
    check(
        &input,
        GateAction::Persist,
        Some(Severity::Warning),
        Some(90),
        Some(90),
        Some(GateStratum::Gated),
        GateReason::EvidenceMissing,
        Some(GateReason::CategoryMismatch),
    );
}

#[test]
fn g16_g19_error_grid_caps_per_severity() {
    let classes = [
        GateErrorClass::DecodeFailed,
        GateErrorClass::TransportTransient,
        GateErrorClass::BudgetExhausted,
    ];
    for class in classes {
        for (d, capped) in [
            (Severity::Blocking, Severity::Warning),
            (Severity::Warning, Severity::Warning),
            (Severity::Suggestion, Severity::Suggestion),
        ] {
            let mut input = base_input();
            input.effective_severity = d;
            input.finder_confidence = 85;
            input.verifier = Some(VerifierHalf::Error(class));
            check(
                &input,
                GateAction::Persist,
                Some(capped),
                Some(85),
                None,
                Some(GateStratum::VerifierError),
                GateReason::VerifierError(class),
                None,
            );
        }
    }
}

// ---------------------------------------------------------------------------
// §1.5 as_str table + band constants
// ---------------------------------------------------------------------------

#[test]
fn reason_and_class_as_str_table() {
    let table = [
        (GateReason::LegacyExcluded, "legacy_excluded"),
        (GateReason::StaticExempt, "static_exempt"),
        (GateReason::GateOff, "gate_off"),
        (GateReason::Refuted, "refuted"),
        (GateReason::BelowDropBand, "below_drop_band"),
        (GateReason::BandDowngrade, "band_downgrade"),
        (GateReason::BandHold, "band_hold"),
        (GateReason::SuggestionBandHold, "suggestion_band_hold"),
        (GateReason::ConfirmedHigh, "confirmed_high"),
        (GateReason::EvidenceMissing, "evidence_missing"),
        (GateReason::CategoryMismatch, "category_mismatch"),
    ];
    for (reason, expected) in table {
        assert_eq!(reason.as_str(), expected, "reason string mismatch");
    }
    assert_eq!(
        GateReason::VerifierError(GateErrorClass::DecodeFailed).as_str(),
        "verifier_error",
        "verifier_error reason string mismatch"
    );
    let class_table = [
        (GateErrorClass::DecodeFailed, "decode_failed"),
        (GateErrorClass::TransportTransient, "transport_transient"),
        (GateErrorClass::BudgetExhausted, "budget_exhausted"),
    ];
    for (class, expected) in class_table {
        assert_eq!(class.as_str(), expected, "error class string mismatch");
    }
    assert_eq!(GATE_HIGH_MIN, 70, "production high band minimum");
    assert_eq!(GATE_DROP_MIN, 40, "production drop band minimum");
    assert_eq!(
        PRODUCTION_BANDS,
        GateBands {
            high_min: 70,
            drop_min: 40
        },
        "production bands mismatch"
    );
}

// ---------------------------------------------------------------------------
// §2.4 parameterisation + swept boundary arms (also re-asserted in G17)
// ---------------------------------------------------------------------------

#[test]
fn parameterisation_cells() {
    let mut input = base_input();
    input.finder_confidence = 75;
    input.verifier = outcome(Verification::Confirmed, 75, true);

    let d = gate(
        &input,
        GateBands {
            high_min: 70,
            drop_min: 40,
        },
    );
    assert_eq!(
        d.persisted_severity,
        Some(Severity::Blocking),
        "swept bands severity mismatch"
    );
    assert_eq!(
        d.reason,
        GateReason::ConfirmedHigh,
        "swept bands reason mismatch"
    );

    let d = gate(
        &input,
        GateBands {
            high_min: 80,
            drop_min: 50,
        },
    );
    assert_eq!(
        d.persisted_severity,
        Some(Severity::Warning),
        "swept bands severity mismatch"
    );
    assert_eq!(
        d.reason,
        GateReason::BandDowngrade,
        "swept bands reason mismatch"
    );

    // final=45: persists under drop 40, drops under drop 50.
    let mut input45 = base_input();
    input45.finder_confidence = 45;
    input45.verifier = outcome(Verification::Confirmed, 45, true);
    let d = gate(
        &input45,
        GateBands {
            high_min: 70,
            drop_min: 40,
        },
    );
    assert_eq!(
        d.action,
        GateAction::Persist,
        "final 45 under drop 40 must persist"
    );
    assert_eq!(
        d.persisted_severity,
        Some(Severity::Warning),
        "final 45 severity mismatch"
    );
    let d = gate(
        &input45,
        GateBands {
            high_min: 70,
            drop_min: 50,
        },
    );
    assert_eq!(
        d.action,
        GateAction::Drop,
        "final 45 under drop 50 must drop"
    );
    assert_eq!(
        d.reason,
        GateReason::BelowDropBand,
        "final 45 reason mismatch"
    );
}

// ---------------------------------------------------------------------------
// §1.6 apply_decision companions (G1, G21, G16 shapes; DV-2 bridge)
// ---------------------------------------------------------------------------

fn sample_finding(severity: Severity, proposed: Option<Severity>) -> FindingV3 {
    FindingV3 {
        id: "gate-pin".to_string(),
        severity,
        category: Category::Correctness,
        confidence: 95,
        title: "title".to_string(),
        body: "body".to_string(),
        path: None,
        line: None,
        line_end: None,
        symbol: None,
        evidence: Vec::new(),
        repro: None,
        remediation: None,
        source_finder: "gate-test".to_string(),
        verifier: None,
        legacy: false,
        finder_confidence: Some(95),
        proposed_severity: proposed,
        gate: None,
    }
}

fn verifier_outcome(verdict: Verification, confidence: u8, agrees: bool) -> VerifierOutcomeV3 {
    VerifierOutcomeV3 {
        verdict,
        confidence,
        rationale: "because".to_string(),
        category_agrees: agrees,
    }
}

#[test]
fn apply_g21_writes_warning_and_dv2_bridge_sets_proposed() {
    let mut input = base_input();
    input.verifier = outcome(Verification::Confirmed, 95, false);
    let decision = gate(&input, PRODUCTION_BANDS);
    let verifier = verifier_outcome(Verification::Confirmed, 95, false);

    let finding = sample_finding(Severity::Blocking, None);
    let applied =
        apply_decision(&finding, Some(&verifier), &decision).expect("persist decision applies");
    assert_eq!(
        applied.severity,
        Severity::Warning,
        "applied severity mismatch"
    );
    assert_eq!(applied.confidence, 95, "applied confidence mismatch");
    assert_eq!(
        applied.gate,
        Some(GateStratum::Gated),
        "applied stratum mismatch"
    );
    assert_eq!(
        applied.proposed_severity,
        Some(Severity::Blocking),
        "DV-2 bridge must record the pre-gate severity"
    );
    assert_eq!(
        applied.finder_confidence,
        Some(95),
        "finder confidence untouched"
    );
    let written = applied.verifier.expect("verifier written on outcome row");
    assert_eq!(
        written.verdict,
        Verification::Confirmed,
        "verifier verdict mismatch"
    );
    assert!(!written.category_agrees, "verifier disagreement preserved");
}

#[test]
fn apply_g21_keeps_existing_proposed_severity() {
    let mut input = base_input();
    input.verifier = outcome(Verification::Confirmed, 95, false);
    let decision = gate(&input, PRODUCTION_BANDS);
    let verifier = verifier_outcome(Verification::Confirmed, 95, false);

    // Conversion-downgraded fixture: the true finder proposal is
    // already recorded and must survive the gate unchanged.
    let finding = sample_finding(Severity::Blocking, Some(Severity::Warning));
    let applied =
        apply_decision(&finding, Some(&verifier), &decision).expect("persist decision applies");
    assert_eq!(
        applied.proposed_severity,
        Some(Severity::Warning),
        "existing proposed severity must be kept"
    );
}

#[test]
fn apply_g1_unchanged_severity_leaves_proposed_untouched() {
    let decision = gate(&base_input(), PRODUCTION_BANDS);
    let verifier = verifier_outcome(Verification::Confirmed, 95, true);
    let finding = sample_finding(Severity::Blocking, None);
    let applied =
        apply_decision(&finding, Some(&verifier), &decision).expect("persist decision applies");
    assert_eq!(
        applied.severity,
        Severity::Blocking,
        "applied severity mismatch"
    );
    assert_eq!(
        applied.proposed_severity, None,
        "unchanged severity leaves proposed untouched"
    );
}

#[test]
fn apply_g16_error_row_writes_no_verifier() {
    let mut input = base_input();
    input.finder_confidence = 85;
    input.verifier = Some(VerifierHalf::Error(GateErrorClass::DecodeFailed));
    let decision = gate(&input, PRODUCTION_BANDS);
    let finding = sample_finding(Severity::Blocking, None);
    let applied = apply_decision(&finding, None, &decision).expect("persist decision applies");
    assert_eq!(
        applied.severity,
        Severity::Warning,
        "applied severity mismatch"
    );
    assert_eq!(
        applied.confidence, 85,
        "applied confidence is the finder value"
    );
    assert_eq!(
        applied.gate,
        Some(GateStratum::VerifierError),
        "applied stratum mismatch"
    );
    assert_eq!(
        applied.verifier, None,
        "error rows carry no verifier outcome"
    );
    assert_eq!(
        applied.proposed_severity,
        Some(Severity::Blocking),
        "DV-2 bridge records the capped severity change"
    );
}

#[test]
fn apply_drop_decision_omits_the_row() {
    let mut input = base_input();
    input.verifier = outcome(Verification::Refuted, 95, true);
    let decision = gate(&input, PRODUCTION_BANDS);
    let finding = sample_finding(Severity::Blocking, None);
    let verifier = verifier_outcome(Verification::Refuted, 95, true);
    assert_eq!(
        apply_decision(&finding, Some(&verifier), &decision),
        None,
        "drop decision must omit the row"
    );
}

// ---------------------------------------------------------------------------
// §2.3 / R-G2 G17 enumerated property: totality, I1/I2/I3′/I4,
// category independence, error arm, boundary arms
// ---------------------------------------------------------------------------

fn rank(s: Severity) -> u8 {
    match s {
        Severity::Blocking => 2,
        Severity::Warning => 1,
        Severity::Suggestion => 0,
    }
}

#[test]
fn g17_enumerated_totality_and_invariants() {
    let bands_list = [
        GateBands {
            high_min: 70,
            drop_min: 40,
        },
        GateBands {
            high_min: 80,
            drop_min: 50,
        },
        GateBands {
            high_min: 60,
            drop_min: 30,
        },
    ];
    let categories = [
        Category::Correctness,
        Category::Security,
        Category::Performance,
        Category::ApiCompat,
        Category::Tests,
        Category::Docs,
        Category::Style,
        Category::Other,
    ];
    let confidences = [0u8, 39, 40, 69, 70, 100];
    let evidences = [
        GateEvidence {
            representative_resolved: true,
            union_n: 1,
        },
        GateEvidence {
            representative_resolved: true,
            union_n: 0,
        },
        GateEvidence {
            representative_resolved: false,
            union_n: 2,
        },
        GateEvidence {
            representative_resolved: false,
            union_n: 0,
        },
    ];
    for bands in bands_list {
        for d_in in [Severity::Blocking, Severity::Warning, Severity::Suggestion] {
            for verdict in [
                Verification::Confirmed,
                Verification::Uncertain,
                Verification::Refuted,
            ] {
                for agrees in [true, false] {
                    for v_conf in confidences {
                        for f_conf in confidences {
                            for evidence in evidences {
                                let mut input = base_input();
                                input.effective_severity = d_in;
                                input.finder_confidence = f_conf;
                                input.verifier = outcome(verdict, v_conf, agrees);
                                input.evidence = evidence;
                                let reference = gate(&input, bands);
                                check_totality(&reference);
                                // I1: never promotes.
                                if let Some(out) = reference.persisted_severity {
                                    assert!(rank(out) <= rank(d_in), "I1 promotion");
                                }
                                // I2: Suggestion stays Suggestion or drops.
                                if d_in == Severity::Suggestion {
                                    assert!(
                                        reference.persisted_severity.is_none()
                                            || reference.persisted_severity
                                                == Some(Severity::Suggestion),
                                        "I2 suggestion changed"
                                    );
                                }
                                let final_conf = f_conf.min(v_conf);
                                // I3′: Blocking out only via the full high road.
                                if reference.persisted_severity == Some(Severity::Blocking) {
                                    assert!(d_in == Severity::Blocking, "I3 precondition severity");
                                    assert_eq!(verdict, Verification::Confirmed, "I3 verdict");
                                    assert!(final_conf >= bands.high_min, "I3 band");
                                    assert!(evidence.resolved(), "I3 evidence");
                                    assert!(agrees, "I3 agreement");
                                }
                                // I4: unresolved evidence caps at Warning.
                                if !evidence.resolved() {
                                    if let Some(out) = reference.persisted_severity {
                                        assert!(
                                            rank(out) <= rank(Severity::Warning),
                                            "I4 evidence cap"
                                        );
                                    }
                                }
                                // Category independence (D7-4).
                                for category in categories {
                                    let mut variant = input.clone();
                                    variant.category = category;
                                    assert_eq!(
                                        gate(&variant, bands),
                                        reference,
                                        "category independence violated"
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn check_totality(d: &GateDecision) {
    assert_eq!(
        d.action == GateAction::Drop,
        d.persisted_severity.is_none(),
        "totality drop/severity link"
    );
    assert_eq!(
        d.action == GateAction::Drop,
        d.persisted_confidence.is_none(),
        "totality drop/confidence link"
    );
}

#[test]
fn g17_error_arm_grid() {
    let bands_list = [
        GateBands {
            high_min: 70,
            drop_min: 40,
        },
        GateBands {
            high_min: 80,
            drop_min: 50,
        },
        GateBands {
            high_min: 60,
            drop_min: 30,
        },
    ];
    for bands in bands_list {
        for class in [
            GateErrorClass::DecodeFailed,
            GateErrorClass::TransportTransient,
            GateErrorClass::BudgetExhausted,
        ] {
            for d_in in [Severity::Blocking, Severity::Warning, Severity::Suggestion] {
                for f_conf in [0u8, 39, 40, 70, 100] {
                    let mut input = base_input();
                    input.effective_severity = d_in;
                    input.finder_confidence = f_conf;
                    input.verifier = Some(VerifierHalf::Error(class));
                    let d = gate(&input, bands);
                    assert_eq!(d.action, GateAction::Persist, "error arm never drops");
                    assert_eq!(
                        d.gate_stratum,
                        Some(GateStratum::VerifierError),
                        "error arm stratum"
                    );
                    assert_eq!(d.final_confidence, None, "error arm final confidence");
                    assert_eq!(
                        d.persisted_confidence,
                        Some(f_conf),
                        "error arm persisted confidence"
                    );
                    assert_eq!(
                        d.reason,
                        GateReason::VerifierError(class),
                        "error arm reason"
                    );
                    assert_eq!(d.secondary_reason, None, "error arm secondary");
                    let out = d.persisted_severity.expect("error arm persists");
                    assert!(
                        rank(out) <= rank(Severity::Warning),
                        "error arm never blocking"
                    );
                    let expected = match d_in {
                        Severity::Blocking => Severity::Warning,
                        other => other,
                    };
                    assert_eq!(out, expected, "error arm cap mismatch");
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Slice-1 activations: G12–G14 gate rows over post-cap D, the
// below-seam independence cell, and the slice-0 carry-forward
// Warning-mismatch cell (lead review N1 — pins the accepted
// row-11 boundary choice for D=Warning).
// ---------------------------------------------------------------------------

#[test]
fn g12_gate_row_docs_post_cap_warning_confirmed_high() {
    let mut input = base_input();
    input.category = Category::Docs;
    input.effective_severity = Severity::Warning;
    input.finder_confidence = 90;
    input.verifier = outcome(Verification::Confirmed, 90, true);
    check(
        &input,
        GateAction::Persist,
        Some(Severity::Warning),
        Some(90),
        Some(90),
        Some(GateStratum::Gated),
        GateReason::ConfirmedHigh,
        None,
    );
}

#[test]
fn g13_gate_row_tests_post_cap_warning_confirmed_high() {
    let mut input = base_input();
    input.category = Category::Tests;
    input.effective_severity = Severity::Warning;
    input.verifier = outcome(Verification::Confirmed, 95, true);
    check(
        &input,
        GateAction::Persist,
        Some(Severity::Warning),
        Some(95),
        Some(95),
        Some(GateStratum::Gated),
        GateReason::ConfirmedHigh,
        None,
    );
}

#[test]
fn g14_gate_row_other_post_cap_warning_confirmed_high() {
    let mut input = base_input();
    input.category = Category::Other;
    input.effective_severity = Severity::Warning;
    input.verifier = outcome(Verification::Confirmed, 95, true);
    check(
        &input,
        GateAction::Persist,
        Some(Severity::Warning),
        Some(95),
        Some(95),
        Some(GateStratum::Gated),
        GateReason::ConfirmedHigh,
        None,
    );
}

#[test]
fn below_seam_gate_persists_blocking_for_tests_category() {
    // Conversion owns the tests cap; the gate sees only the
    // post-cap severity and must not re-cap by category. If
    // this reddens, a category cap leaked into gate().
    let mut input = base_input();
    input.category = Category::Tests;
    check(
        &input,
        GateAction::Persist,
        Some(Severity::Blocking),
        Some(95),
        Some(95),
        Some(GateStratum::Gated),
        GateReason::ConfirmedHigh,
        None,
    );
}

#[test]
fn g21f_warning_mismatch_keeps_confirmed_high_primary() {
    // Slice-0 carry-forward (review lead N1): D=Warning over
    // row 9 with disagreement — the cap is identity here, so
    // ConfirmedHigh stays primary and the mismatch is retained
    // as secondary (the G21c shape at Warning).
    let mut input = base_input();
    input.effective_severity = Severity::Warning;
    input.verifier = outcome(Verification::Confirmed, 95, false);
    check(
        &input,
        GateAction::Persist,
        Some(Severity::Warning),
        Some(95),
        Some(95),
        Some(GateStratum::Gated),
        GateReason::ConfirmedHigh,
        Some(GateReason::CategoryMismatch),
    );
}

#[test]
fn g17_boundary_arms() {
    // (70,40): final 70 confirmed+evidence+agrees keeps Blocking;
    // final 69 does not; final 40 (non-refuted) persists; 39 drops.
    let bands = GateBands {
        high_min: 70,
        drop_min: 40,
    };
    let mut input = base_input();
    input.finder_confidence = 70;
    input.verifier = outcome(Verification::Confirmed, 70, true);
    assert_eq!(
        gate(&input, bands).persisted_severity,
        Some(Severity::Blocking),
        "boundary final 70 keeps blocking"
    );
    input.finder_confidence = 69;
    input.verifier = outcome(Verification::Confirmed, 69, true);
    assert!(
        gate(&input, bands).persisted_severity != Some(Severity::Blocking),
        "boundary final 69 must not block"
    );
    input.finder_confidence = 40;
    input.verifier = outcome(Verification::Confirmed, 40, true);
    assert_eq!(
        gate(&input, bands).action,
        GateAction::Persist,
        "boundary final 40 persists"
    );
    input.finder_confidence = 39;
    input.verifier = outcome(Verification::Confirmed, 39, true);
    assert_eq!(
        gate(&input, bands).action,
        GateAction::Drop,
        "boundary final 39 drops"
    );

    // (80,50): final 75 confirmed+evidence downgrades; final 45 drops.
    let bands = GateBands {
        high_min: 80,
        drop_min: 50,
    };
    input.finder_confidence = 75;
    input.verifier = outcome(Verification::Confirmed, 75, true);
    let d = gate(&input, bands);
    assert_eq!(
        d.persisted_severity,
        Some(Severity::Warning),
        "swept 75 severity"
    );
    assert_eq!(d.reason, GateReason::BandDowngrade, "swept 75 reason");
    input.finder_confidence = 45;
    input.verifier = outcome(Verification::Confirmed, 45, true);
    assert_eq!(
        gate(&input, bands).action,
        GateAction::Drop,
        "swept 45 drops"
    );
}

/// #542 pin 1 · Producer predicate truth table: marker ∧
/// Blocking-proposed ∧ Warning-effective fires; each
/// conjunct flipped does not. The final cell is the
/// joined-stamped divergence: `proposed` here is the value
/// resolved through the representative's joined capture
/// stamp (Blocking), while the representative's own
/// fallback chain (no finding proposal, so effective
/// Warning) would not fire — the predicate must decide on
/// the resolved proposed severity it is handed, exactly
/// as the former capture heuristic did.
#[test]
fn static_path_guard_applies_truth_table() {
    let marker = "static:core/merge-conflict-marker";
    assert!(
        static_path_guard_applies(marker, Severity::Blocking, Severity::Warning),
        "marker + Blocking proposed + Warning effective fires"
    );
    // Source conjunct flipped.
    assert!(
        !static_path_guard_applies(
            "static:core/cloud-credential",
            Severity::Blocking,
            Severity::Warning
        ),
        "non-marker source never fires"
    );
    assert!(
        !static_path_guard_applies("core", Severity::Blocking, Severity::Warning),
        "LLM source never fires"
    );
    // Proposed conjunct flipped.
    assert!(
        !static_path_guard_applies(marker, Severity::Warning, Severity::Warning),
        "Warning proposed never fires"
    );
    assert!(
        !static_path_guard_applies(marker, Severity::Suggestion, Severity::Warning),
        "Suggestion proposed never fires"
    );
    // Effective conjunct flipped.
    assert!(
        !static_path_guard_applies(marker, Severity::Blocking, Severity::Blocking),
        "Blocking effective (not downgraded) never fires"
    );
    assert!(
        !static_path_guard_applies(marker, Severity::Blocking, Severity::Suggestion),
        "Suggestion effective never fires"
    );
    // Joined-stamped divergence cell: the representative's own
    // chain resolves to its effective Warning (no finding
    // proposal), but the joined capture stamp proposed
    // Blocking — the resolved proposed severity decides.
    let joined_resolved_proposed = Severity::Blocking;
    let representative_fallback_proposed = Severity::Warning;
    assert!(
        static_path_guard_applies(marker, joined_resolved_proposed, Severity::Warning),
        "joined-resolved Blocking fires on the resolved value"
    );
    assert!(
        !static_path_guard_applies(marker, representative_fallback_proposed, Severity::Warning),
        "the representative fallback alone would not fire (cell discriminates)"
    );
    // The marking variant carries the pinned capture string.
    assert_eq!(
        GateReason::StaticPathGuard.as_str(),
        "static_path_guard",
        "producer variant wire string"
    );
}
