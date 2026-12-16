//! Within-run finding dedupe (Phase 1 §1.6) over the merged LLM +
//! static lanes.
//!
//! Merge discipline (adversarial-review M2): a cluster's
//! representative is its highest-priority member (confidence,
//! then static-lane preference, then severity, then title/id for
//! determinism) and contributes severity, confidence, title,
//! body, position, and `source_finder` verbatim — merging never
//! manufactures a finding no lane emitted (no cross-member max
//! severity/confidence blending; that seam belongs to the Phase 2
//! verifier/gate over captured candidates, not to dedupe).
//! Remediation/repro fall back to the next member only when the
//! representative has none. Evidence unions (deduped, capped).
//! Clustering compares against the representative only, so ±5
//! windows cannot chain (10~15~20 stays two clusters).

use crate::review::{category_wire_name, FindingV3, Severity};

/// Findings persisted per run (R20 applied to the single Phase 1
/// lane; the finder conversion cap uses the same bound).
pub const MAX_FINDINGS_PER_RUN: usize = 25;
/// Evidence entries kept per finding after union.
pub const MAX_EVIDENCE_PER_FINDING: usize = 4;
/// Line-distance window for same-category/same-path clustering.
pub const CLUSTER_LINE_WINDOW: u32 = 5;

pub(crate) fn severity_rank(severity: Severity) -> u8 {
    match severity {
        Severity::Blocking => 0,
        Severity::Warning => 1,
        Severity::Suggestion => 2,
    }
}

fn is_static(finding: &FindingV3) -> bool {
    finding.source_finder.starts_with("static:")
}

/// Priority for representative selection: earlier sorts higher.
fn priority_key(
    finding: &FindingV3,
) -> (
    std::cmp::Reverse<u8>,
    std::cmp::Reverse<bool>,
    u8,
    String,
    String,
) {
    (
        std::cmp::Reverse(finding.confidence),
        std::cmp::Reverse(is_static(finding)),
        severity_rank(finding.severity),
        finding.title.clone(),
        finding.id.clone(),
    )
}

fn same_cluster(representative: &FindingV3, candidate: &FindingV3) -> bool {
    if representative.id == candidate.id {
        return true;
    }
    if representative.category != candidate.category {
        return false;
    }
    if representative.path != candidate.path {
        return false;
    }
    match (representative.line, candidate.line) {
        (Some(a), Some(b)) => a.abs_diff(b) <= CLUSTER_LINE_WINDOW,
        _ => false,
    }
}

fn merge_into(representative: &mut FindingV3, member: FindingV3) {
    // Representative fields (including finder_confidence,
    // proposed_severity, and gate) win verbatim — merged
    // members' values survive only in capture.
    // Remediation/repro: representative wins; first non-empty
    // member value fills an empty slot.
    if representative.remediation.is_none() {
        representative.remediation = member.remediation;
    }
    if representative.repro.is_none() {
        representative.repro = member.repro;
    }
    // Evidence union, representative entries first, then the
    // member's in order; identical entries deduped; cap applies.
    for evidence in member.evidence {
        if representative.evidence.len() >= MAX_EVIDENCE_PER_FINDING {
            break;
        }
        if !representative.evidence.contains(&evidence) {
            representative.evidence.push(evidence);
        }
    }
}

fn sort_key(finding: &FindingV3) -> (u8, String, u32, &'static str, String, String) {
    (
        severity_rank(finding.severity),
        finding.path.clone().unwrap_or_default(),
        finding.line.unwrap_or(0),
        category_wire_name(finding.category),
        finding.title.clone(),
        finding.id.clone(),
    )
}

/// Dedupe and deterministically sort merged findings, capped at
/// [`MAX_FINDINGS_PER_RUN`]. Pure: shuffled input yields identical
/// output.
pub fn dedupe_findings(findings: Vec<FindingV3>) -> Vec<FindingV3> {
    // Priority order first so representative selection and every
    // fallback fill are input-order independent.
    let mut ordered = findings;
    ordered.sort_by_key(priority_key);

    let mut clusters: Vec<FindingV3> = Vec::new();
    for finding in ordered {
        match clusters
            .iter()
            .position(|representative| same_cluster(representative, &finding))
        {
            Some(index) => merge_into(&mut clusters[index], finding),
            None => clusters.push(finding),
        }
    }

    clusters.sort_by_key(sort_key);
    clusters.truncate(MAX_FINDINGS_PER_RUN);
    clusters
}
