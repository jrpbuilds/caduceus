//! Dedupe tests: primary-only merge fields,
//! ±5 window, no chaining, evidence union cap, deterministic
//! shuffle-invariance, run cap after sort.

use caduceus::review::engine::dedupe::{dedupe_findings, StaticTier};
use caduceus::review::{
    finding_fingerprint, Category, Evidence, Finding, GateStratum, Repro, ReproKind, Severity,
};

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
        line_end: line,
        snippet: snippet.to_string(),
    }
}

#[test]
fn same_fingerprint_from_both_lanes_collapses_to_one() {
    // LLM and static lanes independently mint the same fingerprint
    // for the same defect: identical ids cluster unconditionally.
    let id = finding_fingerprint(
        Category::Security,
        Some("src/a.rs"),
        Some(10),
        None,
        "bad thing",
    );
    let llm = finding(
        &id,
        Severity::Warning,
        Category::Security,
        80,
        "llm title",
        Some("src/a.rs"),
        Some(10),
        "core",
    );
    let statik = finding(
        &id,
        Severity::Warning,
        Category::Security,
        85,
        "static title",
        Some("src/a.rs"),
        Some(10),
        "static:core/cloud-credential",
    );
    let out = dedupe_findings(vec![llm, statik]);
    assert_eq!(out.clusters.len(), 1, "both lanes collapse to one cluster");
    // Highest confidence is the representative, verbatim.
    let rep = &out.clusters[0].representative;
    assert_eq!(
        rep.title, "static title",
        "representative is the static row verbatim"
    );
    assert_eq!(
        rep.confidence, 85,
        "representative confidence is the static row's"
    );
    assert_eq!(
        rep.source_finder, "static:core/cloud-credential",
        "representative came from the static lane"
    );
}

#[test]
fn static_evidence_preferred_on_confidence_tie() {
    let mut llm = finding(
        "f_llm",
        Severity::Blocking,
        Category::Correctness,
        90,
        "llm",
        Some("src/a.rs"),
        Some(5),
        "core",
    );
    llm.evidence = vec![ev("src/a.rs", 5, "llm quote")];
    let mut statik = finding(
        "f_static",
        Severity::Blocking,
        Category::Correctness,
        90,
        "static",
        Some("src/a.rs"),
        Some(5),
        "static:core/merge-conflict-marker",
    );
    statik.evidence = vec![ev("src/a.rs", 5, "daemon snippet")];
    let out = dedupe_findings(vec![llm, statik]);
    assert_eq!(out.clusters.len(), 1, "tie collapses to one cluster");
    let rep = &out.clusters[0].representative;
    assert_eq!(
        rep.title, "static",
        "static lane preferred on a confidence tie"
    );
    assert_eq!(
        rep.evidence.len(),
        1,
        "exempt representative keeps only its own evidence"
    );
    assert_eq!(
        rep.evidence[0].snippet, "daemon snippet",
        "representative evidence first"
    );
}

#[test]
fn cross_severity_cluster_keeps_primary_severity_and_confidence() {
    // M2: a 95-confidence suggestion must not lend its confidence
    // to a 50-confidence blocking sibling (no Frankenfinding).
    let suggestion = finding(
        "f_sug",
        Severity::Suggestion,
        Category::Correctness,
        95,
        "suggestion",
        Some("src/a.rs"),
        Some(20),
        "core",
    );
    let blocking = finding(
        "f_blk",
        Severity::Blocking,
        Category::Correctness,
        50,
        "blocking",
        Some("src/a.rs"),
        Some(22),
        "core",
    );
    let out = dedupe_findings(vec![blocking, suggestion]);
    assert_eq!(out.clusters.len(), 1, "cross-severity pair clusters");
    let rep = &out.clusters[0].representative;
    assert_eq!(
        rep.severity,
        Severity::Suggestion,
        "representative severity verbatim"
    );
    assert_eq!(rep.confidence, 95, "representative confidence verbatim");
    assert_eq!(rep.title, "suggestion", "representative title verbatim");
}

#[test]
fn line_window_boundary_is_plus_minus_five_against_representative() {
    let a = finding(
        "f_a",
        Severity::Warning,
        Category::Tests,
        80,
        "a",
        Some("src/a.rs"),
        Some(10),
        "core",
    );
    let within = finding(
        "f_b",
        Severity::Warning,
        Category::Tests,
        70,
        "b",
        Some("src/a.rs"),
        Some(15),
        "core",
    );
    let beyond = finding(
        "f_c",
        Severity::Warning,
        Category::Tests,
        60,
        "c",
        Some("src/a.rs"),
        Some(16),
        "core",
    );
    let out = dedupe_findings(vec![a, within, beyond]);
    // 15 joins 10's cluster; 16 is measured against the
    // representative (10), not the newest member — no chaining.
    assert_eq!(
        out.clusters.len(),
        2,
        "window measured against the representative only"
    );
}

#[test]
fn different_category_or_path_never_clusters() {
    let a = finding(
        "f_a",
        Severity::Warning,
        Category::Tests,
        80,
        "a",
        Some("src/a.rs"),
        Some(10),
        "core",
    );
    let other_cat = finding(
        "f_b",
        Severity::Warning,
        Category::Docs,
        80,
        "b",
        Some("src/a.rs"),
        Some(10),
        "core",
    );
    let other_path = finding(
        "f_c",
        Severity::Warning,
        Category::Tests,
        80,
        "c",
        Some("src/b.rs"),
        Some(10),
        "core",
    );
    let no_line = finding(
        "f_d",
        Severity::Warning,
        Category::Tests,
        80,
        "d",
        Some("src/a.rs"),
        None,
        "core",
    );
    let out = dedupe_findings(vec![a, other_cat, other_path, no_line]);
    assert_eq!(
        out.clusters.len(),
        4,
        "category, path, and line all gate clustering"
    );
}

#[test]
fn evidence_union_dedupes_and_caps_at_four() {
    let mut primary = finding(
        "f_p",
        Severity::Warning,
        Category::Other,
        90,
        "p",
        Some("src/a.rs"),
        Some(1),
        "core",
    );
    primary.evidence = vec![ev("src/a.rs", 1, "one"), ev("src/a.rs", 2, "two")];
    let mut member = finding(
        "f_m",
        Severity::Warning,
        Category::Other,
        80,
        "m",
        Some("src/a.rs"),
        Some(2),
        "core",
    );
    member.evidence = vec![
        ev("src/a.rs", 2, "two"), // duplicate of primary's
        ev("src/a.rs", 3, "three"),
        ev("src/a.rs", 4, "four"),
        ev("src/a.rs", 5, "five"), // over cap
    ];
    let out = dedupe_findings(vec![member, primary]);
    assert_eq!(out.clusters.len(), 1, "evidence pair clusters");
    let snippets: Vec<&str> = out.clusters[0]
        .representative
        .evidence
        .iter()
        .map(|e| e.snippet.as_str())
        .collect();
    assert_eq!(snippets, vec!["one", "two", "three", "four"]);
}

#[test]
fn remediation_falls_back_to_member_when_representative_has_none() {
    let mut primary = finding(
        "f_p",
        Severity::Warning,
        Category::Other,
        90,
        "p",
        Some("src/a.rs"),
        Some(1),
        "core",
    );
    primary.remediation = None;
    let mut member = finding(
        "f_m",
        Severity::Warning,
        Category::Other,
        80,
        "m",
        Some("src/a.rs"),
        Some(1),
        "core",
    );
    member.remediation = Some("do the fix".to_string());
    let out = dedupe_findings(vec![primary, member]);
    assert_eq!(
        out.clusters[0].representative.remediation.as_deref(),
        Some("do the fix"),
        "non-exempt representative fills from the member"
    );
}

#[test]
fn shuffled_input_yields_identical_output() {
    let make = || {
        vec![
            finding(
                "f_1",
                Severity::Blocking,
                Category::Security,
                90,
                "one",
                Some("src/z.rs"),
                Some(3),
                "core",
            ),
            finding(
                "f_2",
                Severity::Warning,
                Category::Tests,
                70,
                "two",
                Some("src/a.rs"),
                Some(9),
                "core",
            ),
            finding(
                "f_3",
                Severity::Suggestion,
                Category::Docs,
                60,
                "three",
                Some("src/a.rs"),
                Some(90),
                "core",
            ),
            finding(
                "f_4",
                Severity::Warning,
                Category::Security,
                85,
                "four",
                Some("src/z.rs"),
                Some(50),
                "static:core/cloud-credential",
            ),
        ]
    };
    let mut forward = make();
    forward.reverse();
    assert_eq!(dedupe_findings(make()), dedupe_findings(forward));
}

#[test]
fn run_cap_applies_after_severity_sort() {
    let mut input: Vec<Finding> = Vec::new();
    for i in 0..100u32 {
        // Distinct paths so nothing clusters; suggestions only,
        // except one blocking buried at the end.
        input.push(finding(
            &format!("f_{i:02}"),
            Severity::Suggestion,
            Category::Other,
            50,
            &format!("finding {i}"),
            Some(&format!("src/f{i}.rs")),
            Some(100 + i),
            "core",
        ));
    }
    input.push(finding(
        "f_block",
        Severity::Blocking,
        Category::Other,
        10,
        "the blocking one",
        Some("src/zzz.rs"),
        Some(1),
        "core",
    ));
    let out = dedupe_findings(input);
    assert_eq!(
        out.clusters.len(),
        100,
        "run cap keeps one hundred clusters"
    );
    assert_eq!(
        out.clusters[0].representative.id, "f_block",
        "blocking sorts first and survives the cap"
    );
}

/// T-M5: permutation invariance beyond reversal — every
/// rotation and the deterministic even/odd shuffle of the same
/// set must dedupe to byte-identical output.
#[test]
fn rotations_and_shuffles_yield_identical_output() {
    let base = vec![
        finding(
            "f_1",
            Severity::Blocking,
            Category::Security,
            90,
            "one",
            Some("src/z.rs"),
            Some(3),
            "core",
        ),
        finding(
            "f_2",
            Severity::Warning,
            Category::Tests,
            70,
            "two",
            Some("src/a.rs"),
            Some(9),
            "core",
        ),
        finding(
            "f_3",
            Severity::Suggestion,
            Category::Docs,
            60,
            "three",
            Some("src/a.rs"),
            Some(90),
            "core",
        ),
        finding(
            "f_4",
            Severity::Warning,
            Category::Security,
            85,
            "four",
            Some("src/z.rs"),
            Some(50),
            "static:core/cloud-credential",
        ),
        finding(
            "f_5",
            Severity::Blocking,
            Category::Correctness,
            88,
            "five",
            Some("src/m.rs"),
            Some(20),
            "core",
        ),
    ];
    let want = dedupe_findings(base.clone());
    for shift in 1..base.len() {
        let mut rotated = base.clone();
        rotated.rotate_left(shift);
        assert_eq!(dedupe_findings(rotated), want, "rotation by {shift}");
    }
    let mut evens_odds: Vec<Finding> = base.iter().step_by(2).cloned().collect();
    evens_odds.extend(base.iter().skip(1).step_by(2).cloned());
    let mut reversed_evens = evens_odds.clone();
    reversed_evens.reverse();
    assert_eq!(dedupe_findings(evens_odds), want, "even/odd shuffle");
    assert_eq!(dedupe_findings(reversed_evens), want, "reversed shuffle");
}

/// B1/B2/F7a · Tier-A representative priority: a Tier-A
/// static member@95 beats an LLM Blocking@100 for the
/// representative slot (confidence-first would pick the
/// LLM); representative fields stay the static member's
/// verbatim, the LLM row survives verbatim in members, and
/// the StaticExempt stamp rides the representative.
#[test]
fn tier_a_static_wins_representative_over_llm_confidence() {
    let mut llm = finding(
        "f_llm",
        Severity::Blocking,
        Category::Security,
        100,
        "LLM DISTINCTIVE CLAIM",
        Some("src/a.rs"),
        Some(10),
        "core",
    );
    llm.body = "llm claim body text".to_string();
    llm.remediation = Some("LLM remediation".to_string());
    llm.repro = Some(Repro {
        kind: ReproKind::Test,
        detail: "llm repro".to_string(),
    });
    let mut statik = finding(
        "f_static",
        Severity::Blocking,
        Category::Security,
        95,
        "static pem title",
        Some("src/a.rs"),
        Some(12),
        "static:core/private-key-block",
    );
    statik.body = "static rule body".to_string();
    statik.remediation = Some("static rule remediation".to_string());

    let out = dedupe_findings(vec![llm, statik]);
    assert_eq!(out.clusters.len(), 1, "mixed pair forms one cluster");
    let cluster = &out.clusters[0];
    assert_eq!(
        cluster.static_tier,
        Some(StaticTier::A),
        "cluster carries the representative Tier-A static tier"
    );
    let rep = &cluster.representative;
    assert_eq!(
        rep.source_finder, "static:core/private-key-block",
        "Tier-A static member is the representative"
    );
    assert_eq!(
        rep.confidence, 95,
        "representative confidence is the static row's"
    );
    assert_eq!(
        rep.title, "static pem title",
        "representative title verbatim"
    );
    assert_eq!(rep.body, "static rule body", "representative body verbatim");
    assert_eq!(
        rep.gate,
        Some(GateStratum::StaticExempt),
        "representative keeps the StaticExempt stamp"
    );
    assert!(
        !rep.title.contains("LLM DISTINCTIVE"),
        "LLM claim text absent from the representative"
    );
    assert!(
        !rep.body.contains("llm claim body"),
        "LLM body absent from the representative"
    );
    assert_eq!(cluster.members.len(), 1, "one absorbed member carried");
    assert_eq!(
        cluster.members[0].title, "LLM DISTINCTIVE CLAIM",
        "LLM member survives verbatim in members"
    );
    assert_eq!(
        cluster.members[0].source_finder, "core",
        "member lane preserved verbatim"
    );
}

/// F5-2 inverse arm · Membership does not lower the Tier-A
/// row: an LLM Warning@60 clustered under a Tier-A@95
/// representative leaves persisted severity and confidence
/// exactly the static row's.
#[test]
fn tier_a_representative_severity_and_confidence_survive_llm_warning_member() {
    let llm = finding(
        "f_llm",
        Severity::Warning,
        Category::Security,
        60,
        "llm warning claim",
        Some("src/a.rs"),
        Some(10),
        "core",
    );
    let statik = finding(
        "f_static",
        Severity::Blocking,
        Category::Security,
        95,
        "static pem title",
        Some("src/a.rs"),
        Some(12),
        "static:core/private-key-block",
    );
    let out = dedupe_findings(vec![llm, statik]);
    assert_eq!(out.clusters.len(), 1, "mixed pair forms one cluster");
    let rep = &out.clusters[0].representative;
    assert_eq!(
        rep.source_finder, "static:core/private-key-block",
        "Tier-A static member is the representative"
    );
    assert_eq!(
        rep.severity,
        Severity::Blocking,
        "representative severity stays the static row's"
    );
    assert_eq!(
        rep.confidence, 95,
        "representative confidence stays the static row's"
    );
}

/// F5-2 three-member arm · LLM@100 plus LLM Warning@60 under
/// a Tier-A@95 representative: severity and confidence stay
/// the static row's with both members absorbed.
#[test]
fn tier_a_representative_survives_two_llm_members() {
    let llm_hot = finding(
        "f_llm_hot",
        Severity::Blocking,
        Category::Security,
        100,
        "llm hot claim",
        Some("src/a.rs"),
        Some(10),
        "core",
    );
    let llm_soft = finding(
        "f_llm_soft",
        Severity::Warning,
        Category::Security,
        60,
        "llm soft claim",
        Some("src/a.rs"),
        Some(11),
        "core",
    );
    let statik = finding(
        "f_static",
        Severity::Blocking,
        Category::Security,
        95,
        "static pem title",
        Some("src/a.rs"),
        Some(12),
        "static:core/private-key-block",
    );
    let out = dedupe_findings(vec![llm_hot, llm_soft, statik]);
    assert_eq!(out.clusters.len(), 1, "triple forms one cluster");
    let cluster = &out.clusters[0];
    assert_eq!(cluster.members.len(), 2, "both LLM rows absorbed");
    let rep = &cluster.representative;
    assert_eq!(
        rep.source_finder, "static:core/private-key-block",
        "Tier-A static member is the representative"
    );
    assert_eq!(
        rep.severity,
        Severity::Blocking,
        "representative severity stays the static row's"
    );
    assert_eq!(
        rep.confidence, 95,
        "representative confidence stays the static row's"
    );
}

/// B3 · No member fallback on exempt representatives: the
/// exempt static representative keeps its own remediation
/// byte-identical, its repro stays None, and its evidence
/// stays exactly its own even when the member carries both;
/// the non-exempt control twin fills.
#[test]
fn exempt_representative_skips_member_fallback() {
    let mut statik = finding(
        "f_static",
        Severity::Blocking,
        Category::Correctness,
        95,
        "static",
        Some("src/a.rs"),
        Some(12),
        "static:core/merge-conflict-marker",
    );
    statik.remediation = Some("static rule remediation".to_string());
    statik.evidence = vec![ev("src/a.rs", 12, "E1")];
    let mut llm = finding(
        "f_llm",
        Severity::Blocking,
        Category::Correctness,
        100,
        "llm",
        Some("src/a.rs"),
        Some(10),
        "core",
    );
    llm.remediation = Some("LLM remediation".to_string());
    llm.repro = Some(Repro {
        kind: ReproKind::Test,
        detail: "llm repro".to_string(),
    });
    llm.evidence = vec![ev("src/a.rs", 10, "E1-dup"), ev("src/a.rs", 10, "E2")];
    let out = dedupe_findings(vec![llm, statik]);
    let cluster = &out.clusters[0];
    let rep = &cluster.representative;
    assert_eq!(
        rep.source_finder, "static:core/merge-conflict-marker",
        "exempt static representative selected"
    );
    assert_eq!(
        rep.remediation.as_deref(),
        Some("static rule remediation"),
        "exempt representative remediation unchanged"
    );
    assert_eq!(rep.repro, None, "exempt representative repro never filled");
    assert_eq!(
        rep.evidence,
        vec![ev("src/a.rs", 12, "E1")],
        "exempt representative keeps only its own evidence"
    );
    assert!(
        cluster.members[0]
            .evidence
            .contains(&ev("src/a.rs", 10, "E2")),
        "sibling snippet stays on the carried member"
    );

    // Control twin: LLM representative still falls back.
    let mut primary = finding(
        "f_p",
        Severity::Warning,
        Category::Other,
        90,
        "p",
        Some("src/a.rs"),
        Some(1),
        "core",
    );
    primary.remediation = None;
    let mut member = finding(
        "f_m",
        Severity::Warning,
        Category::Other,
        80,
        "m",
        Some("src/a.rs"),
        Some(1),
        "core",
    );
    member.remediation = Some("member remediation".to_string());
    member.repro = Some(Repro {
        kind: ReproKind::Command,
        detail: "member repro".to_string(),
    });
    let out = dedupe_findings(vec![primary, member]);
    let rep = &out.clusters[0].representative;
    assert_eq!(
        rep.remediation.as_deref(),
        Some("member remediation"),
        "control representative fills remediation"
    );
    assert_eq!(
        rep.repro.as_ref().map(|r| r.detail.as_str()),
        Some("member repro"),
        "control representative fills repro"
    );
}

/// B5 · Cluster return shape: every cluster carries its
/// representative, absorbed members, and explicit static
/// tier (A/B/none), with an untruncated record at input
/// sizes under the cap.
#[test]
fn cluster_return_shape_carries_members_and_tier() {
    let tier_a = finding(
        "f_a",
        Severity::Blocking,
        Category::Correctness,
        95,
        "tier a",
        Some("src/a.rs"),
        Some(5),
        "static:core/merge-conflict-marker",
    );
    let absorbed = finding(
        "f_abs",
        Severity::Blocking,
        Category::Correctness,
        100,
        "absorbed llm",
        Some("src/a.rs"),
        Some(7),
        "core",
    );
    let tier_b = finding(
        "f_b",
        Severity::Warning,
        Category::Security,
        85,
        "tier b",
        Some("src/b.rs"),
        Some(5),
        "static:core/cloud-credential",
    );
    let plain = finding(
        "f_p",
        Severity::Warning,
        Category::Tests,
        70,
        "plain llm",
        Some("src/c.rs"),
        Some(5),
        "core",
    );
    let out = dedupe_findings(vec![absorbed, tier_b, plain, tier_a]);
    assert_eq!(out.clusters.len(), 3, "three clusters returned");
    assert_eq!(out.truncated.count, 0, "no truncation under the cap");
    assert_eq!(
        out.truncated.reason, "dedupe_cap_100",
        "truncated reason is the pinned literal"
    );

    let by_tier = |tier: Option<StaticTier>| {
        out.clusters
            .iter()
            .find(|c| c.static_tier == tier)
            .expect("cluster with tier present")
    };
    assert_eq!(
        by_tier(Some(StaticTier::A)).members.len(),
        1,
        "Tier-A cluster carries its absorbed member"
    );
    assert_eq!(
        by_tier(Some(StaticTier::A)).representative.source_finder,
        "static:core/merge-conflict-marker",
        "Tier-A representative is the static row"
    );
    assert!(
        by_tier(Some(StaticTier::B)).members.is_empty(),
        "Tier-B singleton carries no members"
    );
    assert_eq!(
        by_tier(None).representative.source_finder,
        "core",
        "non-static cluster tier is none"
    );
}

/// B6 · Truncate struct + DV-4 cap: 101 distinct clusters
/// return exactly 100 with count 1 and the pinned reason
/// literal, survivors are the sort head; exactly 100 rows
/// untruncated with count 0.
#[test]
fn truncate_cap_100_reason_and_boundary() {
    let make = |n: u32| -> Vec<Finding> {
        let mut input: Vec<Finding> = (0..n)
            .map(|i| {
                finding(
                    &format!("f_{i:03}"),
                    Severity::Suggestion,
                    Category::Other,
                    50,
                    &format!("finding {i}"),
                    Some(&format!("src/f{i}.rs")),
                    Some(100 + i),
                    "core",
                )
            })
            .collect();
        input.push(finding(
            "f_block",
            Severity::Blocking,
            Category::Other,
            10,
            "the blocking one",
            Some("src/zzz.rs"),
            Some(1),
            "core",
        ));
        input
    };

    let out = dedupe_findings(make(100));
    assert_eq!(
        out.clusters.len(),
        100,
        "101 findings truncate to 100 clusters"
    );
    assert_eq!(out.truncated.count, 1, "one excess cluster counted");
    assert_eq!(
        out.truncated.reason, "dedupe_cap_100",
        "pinned reason literal"
    );
    assert_eq!(
        out.clusters[0].representative.id, "f_block",
        "sort head survives truncation"
    );

    let out = dedupe_findings(make(99));
    assert_eq!(out.clusters.len(), 100, "100 findings keep 100 clusters");
    assert_eq!(out.truncated.count, 0, "at-cap input records no truncation");
}

/// G20 dedupe half · evidence union carries the sibling
/// member's snippet onto the representative while the
/// member row stays verbatim in members.
#[test]
fn evidence_union_carries_sibling_snippet() {
    let mut primary = finding(
        "f_p",
        Severity::Warning,
        Category::Other,
        90,
        "p",
        Some("src/a.rs"),
        Some(10),
        "core",
    );
    primary.evidence = Vec::new();
    let mut member = finding(
        "f_m",
        Severity::Warning,
        Category::Other,
        80,
        "m",
        Some("src/a.rs"),
        Some(12),
        "core",
    );
    member.evidence = vec![ev("src/a.rs", 12, "sibling resolved snippet")];
    let out = dedupe_findings(vec![member, primary]);
    assert_eq!(out.clusters.len(), 1, "pair clusters");
    let cluster = &out.clusters[0];
    assert!(
        cluster
            .representative
            .evidence
            .iter()
            .any(|e| e.snippet == "sibling resolved snippet"),
        "representative evidence union carries the sibling snippet"
    );
    assert_eq!(cluster.members.len(), 1, "member row carried");
    assert_eq!(
        cluster.members[0].evidence[0].snippet, "sibling resolved snippet",
        "member evidence verbatim in members"
    );
}

#[test]
fn sort_puts_none_path_and_line_last() {
    // G1: None path/line sort LAST within their key (step
    // None-last) — present values always precede absent
    // ones, whatever the input order. Distinct paths/lines never
    // cluster here, so output order is pure sort order.
    let with_path = finding(
        "f_path",
        Severity::Warning,
        Category::Correctness,
        80,
        "same title",
        Some("src/a.rs"),
        Some(10),
        "core",
    );
    let no_path = finding(
        "f_none",
        Severity::Warning,
        Category::Correctness,
        80,
        "same title",
        None,
        Some(10),
        "core",
    );
    let out = dedupe_findings(vec![no_path, with_path]);
    assert_eq!(out.clusters.len(), 2, "distinct paths never cluster");
    assert_eq!(out.clusters[0].representative.id, "f_path");
    assert_eq!(out.clusters[1].representative.id, "f_none");

    let with_line = finding(
        "f_line",
        Severity::Warning,
        Category::Correctness,
        80,
        "t2",
        Some("src/b.rs"),
        Some(5),
        "core",
    );
    let no_line = finding(
        "f_noline",
        Severity::Warning,
        Category::Correctness,
        80,
        "t2",
        Some("src/b.rs"),
        None,
        "core",
    );
    let out = dedupe_findings(vec![no_line, with_line]);
    assert_eq!(out.clusters.len(), 2, "None line never clusters");
    assert_eq!(out.clusters[0].representative.id, "f_line");
    assert_eq!(out.clusters[1].representative.id, "f_noline");
}

#[test]
fn absorbed_count_tracks_merges_and_distinct_symbols_stay_separate() {
    let mut a = finding(
        "f_sym_a",
        Severity::Warning,
        Category::Correctness,
        85,
        "bug in alpha",
        Some("src/a.rs"),
        Some(10),
        "core",
    );
    a.symbol = Some("alpha".to_string());
    let mut b = finding(
        "f_sym_b",
        Severity::Warning,
        Category::Correctness,
        80,
        "bug in beta",
        Some("src/a.rs"),
        Some(12),
        "core",
    );
    b.symbol = Some("beta".to_string());
    let mut a_dup = finding(
        "f_sym_a_dup",
        Severity::Warning,
        Category::Correctness,
        75,
        "same bug in alpha",
        Some("src/a.rs"),
        Some(11),
        "core",
    );
    a_dup.symbol = Some("alpha".to_string());

    let out = dedupe_findings(vec![a, b, a_dup]);
    assert_eq!(
        out.clusters.len(),
        2,
        "distinct named symbols within ±5 lines stay separate clusters"
    );
    assert_eq!(
        out.absorbed_count, 1,
        "absorbed duplicate in alpha is counted"
    );
}

#[test]
fn absorbed_count_includes_absorptions_in_truncated_clusters() {
    use caduceus::review::engine::dedupe::MAX_FINDINGS_PER_RUN;

    let mut items = Vec::new();
    // Create MAX_FINDINGS_PER_RUN higher-priority blocking clusters.
    for i in 0..MAX_FINDINGS_PER_RUN {
        items.push(finding(
            &format!("f_keep_{i:03}"),
            Severity::Blocking,
            Category::Correctness,
            90,
            &format!("blocking {i:03}"),
            Some(&format!("src/file_{i:03}.rs")),
            Some(10),
            "core",
        ));
    }
    // Create one lower-priority cluster beyond the cap that also absorbs a duplicate.
    items.push(finding(
        "f_trunc_rep",
        Severity::Suggestion,
        Category::Correctness,
        70,
        "truncated rep",
        Some("src/zz_trunc.rs"),
        Some(10),
        "core",
    ));
    items.push(finding(
        "f_trunc_dup",
        Severity::Suggestion,
        Category::Correctness,
        60,
        "truncated dup",
        Some("src/zz_trunc.rs"),
        Some(11),
        "core",
    ));

    let out = dedupe_findings(items);
    assert_eq!(out.clusters.len(), MAX_FINDINGS_PER_RUN);
    assert_eq!(out.truncated.count, 1);
    assert_eq!(
        out.absorbed_count, 1,
        "absorptions in truncated clusters must still be counted"
    );
}

#[test]
fn identical_id_outside_line_window_joins_owning_cluster_not_second_cluster() {
    let r1 = finding(
        "f_1",
        Severity::Warning,
        Category::Correctness,
        90,
        "r1",
        Some("src/a.rs"),
        Some(10),
        "core",
    );
    let m1 = finding(
        "f_2",
        Severity::Warning,
        Category::Correctness,
        80,
        "m1",
        Some("src/a.rs"),
        Some(14),
        "core/security",
    );
    let r2 = finding(
        "f_2",
        Severity::Warning,
        Category::Correctness,
        70,
        "r2",
        Some("src/a.rs"),
        Some(16),
        "core/performance",
    );
    let out = dedupe_findings(vec![r1, m1, r2]);
    assert_eq!(
        out.clusters.len(),
        1,
        "exact id owner wins before line-window check"
    );
    assert_eq!(out.clusters[0].representative.id, "f_1");
    assert_eq!(out.clusters[0].members.len(), 2);
    assert!(
        out.clusters[0]
            .members
            .iter()
            .all(|member| member.id == "f_2"),
        "both f_2 findings absorbed into f_1's cluster"
    );

    // Reverse order: clusters f_0 (line 10) and f_1 (line 18) both exist before
    // member f_1 (line 14) arrives; exact id ownership assigns it to f_1.
    let c0 = finding(
        "f_0",
        Severity::Warning,
        Category::Correctness,
        95,
        "c0",
        Some("src/a.rs"),
        Some(10),
        "core",
    );
    let c1 = finding(
        "f_1",
        Severity::Warning,
        Category::Correctness,
        90,
        "c1",
        Some("src/a.rs"),
        Some(18),
        "core/security",
    );
    let late = finding(
        "f_1",
        Severity::Warning,
        Category::Correctness,
        80,
        "late",
        Some("src/a.rs"),
        Some(14),
        "core/performance",
    );
    let reverse = dedupe_findings(vec![c0, c1, late]);
    assert_eq!(reverse.clusters.len(), 2);
    let f0_cluster = reverse
        .clusters
        .iter()
        .find(|cluster| cluster.representative.id == "f_0")
        .expect("f_0 cluster present");
    let f1_cluster = reverse
        .clusters
        .iter()
        .find(|cluster| cluster.representative.id == "f_1")
        .expect("f_1 cluster present");
    assert!(
        f0_cluster.members.is_empty(),
        "f_0 must not absorb a finding owned by f_1"
    );
    assert_eq!(f1_cluster.members.len(), 1);
    assert_eq!(f1_cluster.members[0].id, "f_1");
}
