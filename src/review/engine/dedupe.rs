//! Within-run finding dedupe over the merged LLM +
//! static lanes.
//!
//! Merge discipline: a cluster's
//! representative is its highest-priority member (Tier-A
//! static first, then confidence, then static-lane
//! preference, then severity, then title/id for determinism)
//! and contributes severity, confidence, title,
//! body, position, and `source_finder` verbatim — merging never
//! manufactures a finding no lane emitted (no cross-member max
//! severity/confidence blending; that seam belongs to the
//! verifier/gate over captured candidates, not to dedupe).
//! Remediation/repro fall back to the next member only when the
//! representative has none, unless exempt. Evidence unions
//! (deduped, capped) likewise apply only to non-exempt
//! representatives; exempt rows keep only their own evidence.
//! Clustering compares against the representative only, so ±5
//! windows cannot chain (10~15~20 stays two clusters).

use crate::review::engine::static_analysis::{static_tier_for, Tier};
use crate::review::{category_wire_name, Finding, Severity};

/// Tier of a cluster representative's static rule (the
/// static lane's [`Tier`] under its dedupe-facing name).
pub use crate::review::engine::static_analysis::Tier as StaticTier;

/// Findings persisted per run; the finder conversion cap uses
/// the same bound — the
/// (3, 100, 100) tuple: conversion, dedupe truncate,
/// and the persisted cap share this one bound in 2.1).
pub const MAX_FINDINGS_PER_RUN: usize = 100;

/// One dedupe cluster: the representative plus every member
/// absorbed into it, verbatim and in priority order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Cluster {
    pub representative: Finding,
    /// Every absorbed member, in priority order, verbatim
    /// (own severity/confidence/gate/source_finder intact —
    /// merged member values survive only here and in capture).
    pub members: Vec<Finding>,
    /// Tier of the representative's static rule, if static.
    pub static_tier: Option<StaticTier>,
}

/// Over-cap cluster accounting. Carries no rows by design:
/// truncated findings must not exist to leak downstream.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TruncatedClusters {
    pub count: u32,
    pub reason: &'static str,
}

/// Dedupe output: sorted clusters, absorbed member count, plus the
/// truncation record (`count` is the excess over
/// [`MAX_FINDINGS_PER_RUN`], 0 when nothing was truncated; `reason`
/// is always the pinned literal).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DedupedOutput {
    pub clusters: Vec<Cluster>,
    pub absorbed_count: u32,
    pub truncated: TruncatedClusters,
}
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

fn is_static(finding: &Finding) -> bool {
    finding.source_finder.starts_with("static:")
}

/// Tier-A static members outrank every other lane member for
/// the representative slot: an exempt Tier-A row
/// at 95 beats a verified LLM row at 100.
fn tier_priority(finding: &Finding) -> u8 {
    match static_tier_for(&finding.source_finder) {
        Some(Tier::A) => 1,
        _ => 0,
    }
}

/// This predicate owns the exempt-all default: any static tier.
/// Flip to B = `tier == Some(Tier::A)`; flip to C = `false`.
/// One-fn change + pins; no schema impact.
pub(crate) fn exemption_applies(tier: Option<Tier>) -> bool {
    tier.is_some()
}

/// Priority for representative selection: earlier sorts higher.
fn priority_key(
    finding: &Finding,
) -> (
    std::cmp::Reverse<u8>,
    std::cmp::Reverse<u8>,
    std::cmp::Reverse<bool>,
    u8,
    String,
    String,
) {
    (
        std::cmp::Reverse(tier_priority(finding)),
        std::cmp::Reverse(finding.confidence),
        std::cmp::Reverse(is_static(finding)),
        severity_rank(finding.severity),
        finding.title.clone(),
        finding.id.clone(),
    )
}

fn same_cluster(representative: &Finding, candidate: &Finding) -> bool {
    if representative.id == candidate.id {
        return true;
    }
    if representative.category != candidate.category {
        return false;
    }
    if representative.path != candidate.path {
        return false;
    }
    // Distinct named symbols in the same file are separate defects even
    // when they sit within the line window.
    if let (Some(rep_sym), Some(cand_sym)) = (
        representative
            .symbol
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
        candidate
            .symbol
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    ) {
        if rep_sym != cand_sym {
            return false;
        }
    }
    match (representative.line, candidate.line) {
        (Some(a), Some(b)) => a.abs_diff(b) <= CLUSTER_LINE_WINDOW,
        _ => false,
    }
}

fn merge_into(representative: &mut Finding, member: &Finding, exempt: bool) {
    // Representative fields (including finder_confidence,
    // proposed_severity, and gate) win verbatim — merged
    // members' values survive only in capture (and in
    // `Cluster::members`, which carries the member verbatim).
    // Remediation/repro/evidence: representative wins; first
    // non-empty member value fills an empty slot — unless the
    // representative is exempt, where no member
    // value may ride the exempt row. Exempt rows are
    // `StaticExempt` pass-throughs that never reach the gate,
    // so the evidence union (which exists so a verifiable
    // representative's union is non-empty) does not apply:
    // the exempt row keeps only its own evidence, and sibling
    // snippets stay on the carried member.
    if !exempt {
        if representative.remediation.is_none() {
            representative.remediation = member.remediation.clone();
        }
        if representative.repro.is_none() {
            representative.repro = member.repro.clone();
        }
        // Evidence union, representative entries first, then
        // the member's in order; identical entries deduped;
        // cap applies.
        for evidence in &member.evidence {
            if representative.evidence.len() >= MAX_EVIDENCE_PER_FINDING {
                break;
            }
            if !representative.evidence.contains(evidence) {
                representative.evidence.push(evidence.clone());
            }
        }
    }
}

/// Return type of [`sort_key`]: severity rank, path probe and
/// value, line probe and value, category wire name, title, id.
type SortKey = (
    u8,
    (bool, String),
    (bool, u32),
    &'static str,
    String,
    String,
);

fn sort_key(finding: &Finding) -> SortKey {
    // None path/line sort LAST within their key
    // (None-last): the bool probe sorts present values
    // (false) before absent ones (true).
    (
        severity_rank(finding.severity),
        (
            finding.path.is_none(),
            finding.path.clone().unwrap_or_default(),
        ),
        (finding.line.is_none(), finding.line.unwrap_or(0)),
        category_wire_name(finding.category),
        finding.title.clone(),
        finding.id.clone(),
    )
}

/// Dedupe and deterministically sort merged findings, capped at
/// [`MAX_FINDINGS_PER_RUN`]. Pure: shuffled input yields identical
/// output.
pub fn dedupe_findings(findings: Vec<Finding>) -> DedupedOutput {
    // Priority order first so representative selection and every
    // fallback fill are input-order independent.
    let mut ordered = findings;
    ordered.sort_by_key(priority_key);

    let mut clusters: Vec<Cluster> = Vec::new();
    for finding in ordered {
        // Exact finding id ownership across all clusters precedes the
        // line-window check so matching ids never split across clusters.
        let index = clusters
            .iter()
            .position(|cluster| {
                cluster.representative.id == finding.id
                    || cluster.members.iter().any(|member| member.id == finding.id)
            })
            .or_else(|| {
                clusters
                    .iter()
                    .position(|cluster| same_cluster(&cluster.representative, &finding))
            });
        match index {
            Some(index) => {
                let exempt = exemption_applies(clusters[index].static_tier);
                merge_into(&mut clusters[index].representative, &finding, exempt);
                clusters[index].members.push(finding);
            }
            None => {
                let tier = static_tier_for(&finding.source_finder);
                clusters.push(Cluster {
                    representative: finding,
                    members: Vec::new(),
                    static_tier: tier,
                });
            }
        }
    }

    clusters.sort_by_key(|cluster| sort_key(&cluster.representative));
    let absorbed_count = clusters
        .iter()
        .map(|cluster| cluster.members.len())
        .fold(0usize, usize::saturating_add);
    let excess = clusters.len().saturating_sub(MAX_FINDINGS_PER_RUN);
    clusters.truncate(MAX_FINDINGS_PER_RUN);
    DedupedOutput {
        clusters,
        absorbed_count: u32::try_from(absorbed_count).unwrap_or(u32::MAX),
        truncated: TruncatedClusters {
            count: u32::try_from(excess).unwrap_or(u32::MAX),
            reason: "dedupe_cap_100",
        },
    }
}
