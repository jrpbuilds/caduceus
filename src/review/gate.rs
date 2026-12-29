//! Pure verifier gate: fabricated or produced inputs in, an
//! exact [`GateDecision`] out under one [`GateMode`]. No I/O, no
//! client, no config, no clock, no run meta — run stamps attach
//! at wiring time and never appear here.
//!
//! The gate consumes the post-conversion effective severity and
//! must not branch on category: category ceilings are
//! conversion acts, never banding acts. Decision rows are
//! first-match.

use serde::{Deserialize, Serialize};

use crate::review::{Category, Finding, GateStratum, Severity, Verification, VerifierOutcome};

/// Production high-band minimum confidence (inclusive).
pub const GATE_HIGH_MIN: u8 = 70;
/// Production drop-band minimum confidence (inclusive-persist).
pub const GATE_DROP_MIN: u8 = 40;

/// Parameterised band pair. Precondition for [`gate_with_mode`]:
/// `drop_min <= high_min <= 100`. `high_min` is read only under
/// [`GateMode::ConfidenceBands`].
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

/// Which regime [`gate_with_mode`] applies to a confirmed row.
/// `SeverityVerdict` (default) persists a confirmed blocking row
/// at its severity whenever the evidence resolved and the category
/// agrees; confidence is recorded for display only. `ConfidenceBands`
/// is the rollback: the pre-mode banded gate, byte-identical
/// through [`gate`]. Rows 1–7 and the evidence/category caps are
/// shared; only the confirmed-row handling differs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GateMode {
    #[default]
    SeverityVerdict,
    ConfidenceBands,
}

impl GateMode {
    pub fn as_str(self) -> &'static str {
        match self {
            GateMode::SeverityVerdict => "severity_verdict",
            GateMode::ConfidenceBands => "confidence_bands",
        }
    }

    pub fn parse_wire(s: &str) -> Option<Self> {
        match s {
            "severity_verdict" => Some(GateMode::SeverityVerdict),
            "confidence_bands" => Some(GateMode::ConfidenceBands),
            _ => None,
        }
    }
}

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

/// Caller-fabricated evidence inputs.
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
    ConfirmedSeverity,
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
            GateReason::ConfirmedSeverity => "confirmed_severity",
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
    /// stratum metrics must not read it as a genuine gate-off row.
    pub gate_stratum: Option<GateStratum>,
    /// [`GateMode::as_str`] of the mode that produced this row.
    pub gate_signal: &'static str,
    pub reason: GateReason,
    /// Category mismatch retained over an already-capping band
    /// reason; `None` otherwise.
    pub secondary_reason: Option<GateReason>,
}

/// Producer predicate for the static path guard: a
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
    signal: &'static str,
    reason: GateReason,
) -> GateDecision {
    GateDecision {
        action: GateAction::Persist,
        persisted_severity: Some(input.effective_severity),
        persisted_confidence: Some(input.finder_confidence),
        final_confidence: None,
        gate_stratum: stratum,
        gate_signal: signal,
        reason,
        secondary_reason: None,
    }
}

/// Decide one row under [`GateMode::ConfidenceBands`] (the
/// rollback; see [`gate_with_mode`]).
pub fn gate(input: &GateInput, bands: GateBands) -> GateDecision {
    gate_with_mode(input, bands, GateMode::ConfidenceBands)
}

/// Decide one row. First match wins, rows 1–11 under
/// [`GateMode::ConfidenceBands`]:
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
///
/// Under [`GateMode::SeverityVerdict`] rows 1–7 and 10–11 are
/// unchanged, and row 8 does not exist: a confirmed row at or
/// above the drop band falls through to rows 9–11, where row 9
/// persists the row unchanged with [`GateReason::ConfirmedSeverity`].
pub fn gate_with_mode(input: &GateInput, bands: GateBands, mode: GateMode) -> GateDecision {
    debug_assert!(bands.drop_min <= bands.high_min && bands.high_min <= 100);
    debug_assert!(input.finder_confidence <= 100);
    let signal = mode.as_str();
    match input.pre {
        PreGate::Legacy => {
            return pass_through(input, None, signal, GateReason::LegacyExcluded);
        }
        PreGate::StaticExempt => {
            return pass_through(
                input,
                Some(GateStratum::StaticExempt),
                signal,
                GateReason::StaticExempt,
            );
        }
        PreGate::GateOff => {
            return pass_through(
                input,
                Some(GateStratum::GateOff),
                signal,
                GateReason::GateOff,
            );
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
        return pass_through(
            input,
            Some(GateStratum::GateOff),
            signal,
            GateReason::GateOff,
        );
    };
    let d = input.effective_severity;
    match verifier {
        VerifierHalf::Error(class) => GateDecision {
            action: GateAction::Persist,
            persisted_severity: Some(cap(d)),
            persisted_confidence: Some(input.finder_confidence),
            final_confidence: None,
            gate_stratum: Some(GateStratum::VerifierError),
            gate_signal: signal,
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
                gate_signal: signal,
                reason,
                secondary_reason: None,
            };
            if *verdict == Verification::Refuted {
                return drop(GateReason::Refuted);
            }
            if final_confidence < bands.drop_min {
                return drop(GateReason::BelowDropBand);
            }
            // Row 7 (plus row 8 under the banded rollback): the cap
            // bites when the verdict is uncertain, or — only under
            // `ConfidenceBands` — when a confirmed row sits below
            // the high band.
            let band_capped = match mode {
                GateMode::SeverityVerdict => *verdict == Verification::Uncertain,
                GateMode::ConfidenceBands => {
                    *verdict == Verification::Uncertain || final_confidence < bands.high_min
                }
            };
            if band_capped {
                return GateDecision {
                    action: GateAction::Persist,
                    persisted_severity: Some(cap(d)),
                    persisted_confidence: Some(final_confidence),
                    final_confidence: Some(final_confidence),
                    gate_stratum: Some(GateStratum::Gated),
                    gate_signal: signal,
                    reason: band_reason(d),
                    secondary_reason: mismatch_secondary,
                };
            }
            // Confirmed at or above the high band (banded) or at or
            // above the drop band (severity-verdict).
            if !input.evidence.resolved() {
                let reason = GateReason::EvidenceMissing;
                return GateDecision {
                    action: GateAction::Persist,
                    persisted_severity: Some(cap(d)),
                    persisted_confidence: Some(final_confidence),
                    final_confidence: Some(final_confidence),
                    gate_stratum: Some(GateStratum::Gated),
                    gate_signal: signal,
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
                    gate_signal: signal,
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
                gate_signal: signal,
                reason: match mode {
                    GateMode::SeverityVerdict => GateReason::ConfirmedSeverity,
                    GateMode::ConfidenceBands => GateReason::ConfirmedHigh,
                },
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
    finding: &Finding,
    verifier: Option<&VerifierOutcome>,
    decision: &GateDecision,
) -> Option<Finding> {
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
