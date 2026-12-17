//! Pure banded verifier gate (slice 0, Step D): fabricated or
//! produced inputs in, an exact [`GateDecision`] out. No I/O, no
//! client, no config, no clock, no run meta — run stamps attach
//! at wiring time in a later slice and never appear here.
//!
//! The gate consumes the post-conversion effective severity and
//! must not branch on category: category ceilings are
//! conversion acts, never banding acts. Decision rows are
//! first-match, rows 1–11 per the slice-0 spec.

use crate::review::{Category, FindingV3, GateStratum, Severity, Verification, VerifierOutcomeV3};

/// Production high-band minimum confidence (inclusive).
pub const GATE_HIGH_MIN: u8 = 70;
/// Production drop-band minimum confidence (inclusive-persist).
pub const GATE_DROP_MIN: u8 = 40;

/// Parameterised band pair (D7-4). Precondition for [`gate`]:
/// `drop_min <= high_min <= 100`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GateBands {
    pub high_min: u8,
    pub drop_min: u8,
}

/// The shipped band pair.
pub const PRODUCTION_BANDS: GateBands = GateBands {
    high_min: GATE_HIGH_MIN,
    drop_min: GATE_DROP_MIN,
};

/// Which regime produced a row, decided by the caller (dedupe /
/// conversion), never by the gate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreGate {
    Legacy,
    StaticExempt,
    GateOff,
    Verifiable,
}

/// Frozen per-finding verifier failure taxonomy. Terminal
/// failures have no variant: they propagate as run-terminal
/// errors before the gate exists, so routing one into
/// [`VerifierHalf::Error`] is unrepresentable by construction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GateErrorClass {
    DecodeFailed,
    TransportTransient,
    BudgetExhausted,
}

impl GateErrorClass {
    pub fn as_str(&self) -> &'static str {
        match self {
            GateErrorClass::DecodeFailed => "decode_failed",
            GateErrorClass::TransportTransient => "transport_transient",
            GateErrorClass::BudgetExhausted => "budget_exhausted",
        }
    }
}

/// The verifier's half of a verifiable row: a decoded outcome,
/// or a frozen failure class.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerifierHalf {
    Outcome {
        verdict: Verification,
        confidence: u8,
        category_agrees: bool,
    },
    Error(GateErrorClass),
}

/// Caller-fabricated evidence inputs (D7-3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GateEvidence {
    pub representative_resolved: bool,
    pub union_n: usize,
}

impl GateEvidence {
    pub fn resolved(&self) -> bool {
        self.representative_resolved && self.union_n > 0
    }
}

/// One gate input row. Preconditions (documented, caller-owned):
/// `pre == Verifiable` iff `verifier.is_some()`; confidences
/// are at most 100.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GateInput {
    pub pre: PreGate,
    /// Post-conversion effective severity, never a raw proposal.
    pub effective_severity: Severity,
    pub finder_confidence: u8,
    pub verifier: Option<VerifierHalf>,
    pub evidence: GateEvidence,
    /// Carried for fabrication completeness; the gate must not
    /// branch on it.
    pub category: Category,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GateAction {
    Persist,
    Drop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GateReason {
    LegacyExcluded,
    StaticExempt,
    StaticPathGuard,
    GateOff,
    VerifierError(GateErrorClass),
    Refuted,
    BelowDropBand,
    BandDowngrade,
    BandHold,
    SuggestionBandHold,
    ConfirmedHigh,
    EvidenceMissing,
    CategoryMismatch,
}

impl GateReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            GateReason::LegacyExcluded => "legacy_excluded",
            GateReason::StaticExempt => "static_exempt",
            GateReason::StaticPathGuard => "static_path_guard",
            GateReason::GateOff => "gate_off",
            GateReason::VerifierError(_) => "verifier_error",
            GateReason::Refuted => "refuted",
            GateReason::BelowDropBand => "below_drop_band",
            GateReason::BandDowngrade => "band_downgrade",
            GateReason::BandHold => "band_hold",
            GateReason::SuggestionBandHold => "suggestion_band_hold",
            GateReason::ConfirmedHigh => "confirmed_high",
            GateReason::EvidenceMissing => "evidence_missing",
            GateReason::CategoryMismatch => "category_mismatch",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GateDecision {
    pub action: GateAction,
    /// `None` iff the action is [`GateAction::Drop`].
    pub persisted_severity: Option<Severity>,
    /// Wire confidence to persist: the final confidence on
    /// outcome rows, the finder value on error and pass-through
    /// rows. `None` iff dropped.
    pub persisted_confidence: Option<u8>,
    /// `Some(min(finder, verifier))` on outcome rows including
    /// drops; `None` on error and pass-through rows.
    pub final_confidence: Option<u8>,
    /// `None` only for the legacy pass-through. Note: `GateOff`
    /// also marks the precondition-violation fallback in `gate()`;
    /// wiring-slice stratum metrics must not read it as a genuine
    /// gate-off row.
    pub gate_stratum: Option<GateStratum>,
    pub reason: GateReason,
    /// Category mismatch retained over an already-capping band
    /// reason; `None` otherwise.
    pub secondary_reason: Option<GateReason>,
}

/// Producer predicate for the slice-2 static path guard: a
/// merge-conflict-marker row proposed at Blocking whose
/// effective severity was downgraded to Warning. The caller
/// (engine wiring) resolves `proposed` through the
/// representative's chain — joined finder capture stamp,
/// then the finding's own proposal, then the effective
/// severity — mirroring the former capture-side heuristic
/// verbatim, and marks the capture-bound decision with
/// [`GateReason::StaticPathGuard`] after `apply_decision`.
/// `gate()` itself never sees source/proposal inputs.
pub fn static_path_guard_applies(
    source_finder: &str,
    proposed: Severity,
    effective: Severity,
) -> bool {
    source_finder == "static:core/merge-conflict-marker"
        && proposed == Severity::Blocking
        && effective == Severity::Warning
}

fn cap(severity: Severity) -> Severity {
    match severity {
        Severity::Blocking => Severity::Warning,
        other => other,
    }
}

fn band_reason(severity: Severity) -> GateReason {
    match severity {
        Severity::Blocking => GateReason::BandDowngrade,
        Severity::Warning => GateReason::BandHold,
        Severity::Suggestion => GateReason::SuggestionBandHold,
    }
}

fn pass_through(
    input: &GateInput,
    stratum: Option<GateStratum>,
    reason: GateReason,
) -> GateDecision {
    GateDecision {
        action: GateAction::Persist,
        persisted_severity: Some(input.effective_severity),
        persisted_confidence: Some(input.finder_confidence),
        final_confidence: None,
        gate_stratum: stratum,
        reason,
        secondary_reason: None,
    }
}

/// Decide one row. First match wins, rows 1–11:
///
/// 1. Legacy pass-through (stratum `None`)
/// 2. Static-exempt pass-through
/// 3. Gate-off pass-through
/// 4. Verifier error: persist capped at the finder confidence
/// 5. Refuted: drop
/// 6. Final confidence below the drop band: drop
/// 7. Uncertain verdict: persist capped, band reason by severity
/// 8. Confirmed below the high band: persist capped, band reason
/// 9. Confirmed at/above the high band with evidence and agreement: persist unchanged
/// 10. Confirmed at/above the high band without evidence: persist capped
/// 11. Category mismatch over row 9: primary when the cap bites
///     (Blocking), retained secondary when it does not
///     (Warning/Suggestion keep `ConfirmedHigh`)
pub fn gate(input: &GateInput, bands: GateBands) -> GateDecision {
    debug_assert!(bands.drop_min <= bands.high_min && bands.high_min <= 100);
    debug_assert!(input.finder_confidence <= 100);
    match input.pre {
        PreGate::Legacy => {
            return pass_through(input, None, GateReason::LegacyExcluded);
        }
        PreGate::StaticExempt => {
            return pass_through(
                input,
                Some(GateStratum::StaticExempt),
                GateReason::StaticExempt,
            );
        }
        PreGate::GateOff => {
            return pass_through(input, Some(GateStratum::GateOff), GateReason::GateOff);
        }
        PreGate::Verifiable => {}
    }
    let Some(verifier) = &input.verifier else {
        // Precondition violation (documented caller-owned): a
        // verifiable row without a verifier half. `debug_assert`
        // in test builds; production falls back to the gate-off
        // pass-through rather than inventing band semantics. The
        // GateOff stratum doubles as the fallback marker here (see
        // GateDecision::gate_stratum).
        debug_assert!(false, "verifiable row without verifier half");
        return pass_through(input, Some(GateStratum::GateOff), GateReason::GateOff);
    };
    let d = input.effective_severity;
    match verifier {
        VerifierHalf::Error(class) => GateDecision {
            action: GateAction::Persist,
            persisted_severity: Some(cap(d)),
            persisted_confidence: Some(input.finder_confidence),
            final_confidence: None,
            gate_stratum: Some(GateStratum::VerifierError),
            reason: GateReason::VerifierError(*class),
            secondary_reason: None,
        },
        VerifierHalf::Outcome {
            verdict,
            confidence,
            category_agrees,
        } => {
            debug_assert!(*confidence <= 100);
            let final_confidence = input.finder_confidence.min(*confidence);
            let mismatch_secondary = if *category_agrees {
                None
            } else {
                Some(GateReason::CategoryMismatch)
            };
            let drop = |reason| GateDecision {
                action: GateAction::Drop,
                persisted_severity: None,
                persisted_confidence: None,
                final_confidence: Some(final_confidence),
                gate_stratum: Some(GateStratum::Gated),
                reason,
                secondary_reason: None,
            };
            if *verdict == Verification::Refuted {
                return drop(GateReason::Refuted);
            }
            if final_confidence < bands.drop_min {
                return drop(GateReason::BelowDropBand);
            }
            if *verdict == Verification::Uncertain || final_confidence < bands.high_min {
                return GateDecision {
                    action: GateAction::Persist,
                    persisted_severity: Some(cap(d)),
                    persisted_confidence: Some(final_confidence),
                    final_confidence: Some(final_confidence),
                    gate_stratum: Some(GateStratum::Gated),
                    reason: band_reason(d),
                    secondary_reason: mismatch_secondary,
                };
            }
            // Confirmed at or above the high band.
            if !input.evidence.resolved() {
                let reason = GateReason::EvidenceMissing;
                return GateDecision {
                    action: GateAction::Persist,
                    persisted_severity: Some(cap(d)),
                    persisted_confidence: Some(final_confidence),
                    final_confidence: Some(final_confidence),
                    gate_stratum: Some(GateStratum::Gated),
                    reason,
                    secondary_reason: mismatch_secondary,
                };
            }
            if cap(d) != d && !category_agrees {
                // The mismatch cap is the only cap on this row:
                // it is primary (row 11 over row 9).
                return GateDecision {
                    action: GateAction::Persist,
                    persisted_severity: Some(cap(d)),
                    persisted_confidence: Some(final_confidence),
                    final_confidence: Some(final_confidence),
                    gate_stratum: Some(GateStratum::Gated),
                    reason: GateReason::CategoryMismatch,
                    secondary_reason: None,
                };
            }
            GateDecision {
                action: GateAction::Persist,
                persisted_severity: Some(d),
                persisted_confidence: Some(final_confidence),
                final_confidence: Some(final_confidence),
                gate_stratum: Some(GateStratum::Gated),
                reason: GateReason::ConfirmedHigh,
                secondary_reason: mismatch_secondary,
            }
        }
    }
}

/// Apply a decision to a finding (pure transform). `Drop`
/// omits the row. The caller passes the decoded verifier
/// outcome on outcome rows and `None` on error / pass-through
/// rows. When the gate changes severity and the finding
/// carries no recorded proposal, the pre-gate severity is
/// recorded as the proposal; an existing proposal is kept.
pub fn apply_decision(
    finding: &FindingV3,
    verifier: Option<&VerifierOutcomeV3>,
    decision: &GateDecision,
) -> Option<FindingV3> {
    if decision.action == GateAction::Drop {
        return None;
    }
    let mut out = finding.clone();
    if let Some(proposed) = finding.proposed_severity {
        out.proposed_severity = Some(proposed);
    } else if let Some(persisted) = decision.persisted_severity {
        if persisted != finding.severity {
            out.proposed_severity = Some(finding.severity);
        }
    }
    if let Some(severity) = decision.persisted_severity {
        out.severity = severity;
    }
    if let Some(confidence) = decision.persisted_confidence {
        out.confidence = confidence;
    }
    out.gate = decision.gate_stratum;
    out.verifier = verifier.cloned();
    Some(out)
}
