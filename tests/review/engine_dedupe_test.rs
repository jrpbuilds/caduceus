//! Dedupe tests (Phase 1 §1.6 + M2): primary-only merge fields,
//! ±5 window, no chaining, evidence union cap, deterministic
//! shuffle-invariance, run cap after sort.

use caduceus::review::engine::dedupe::dedupe_findings;
use caduceus::review::{finding_fingerprint, Category, Evidence, FindingV3, GateStratum, Severity};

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
) -> FindingV3 {
    FindingV3 {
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
    assert_eq!(out.len(), 1);
    // Highest confidence is the representative, verbatim.
    assert_eq!(out[0].title, "static title");
    assert_eq!(out[0].confidence, 85);
    assert_eq!(out[0].source_finder, "static:core/cloud-credential");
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
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].title, "static");
    assert_eq!(out[0].evidence.len(), 2);
    assert_eq!(out[0].evidence[0].snippet, "daemon snippet");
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
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].severity, Severity::Suggestion);
    assert_eq!(out[0].confidence, 95);
    assert_eq!(out[0].title, "suggestion");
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
    assert_eq!(out.len(), 2, "out: {out:?}");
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
    assert_eq!(out.len(), 4, "out: {out:?}");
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
    assert_eq!(out.len(), 1);
    let snippets: Vec<&str> = out[0].evidence.iter().map(|e| e.snippet.as_str()).collect();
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
    assert_eq!(out[0].remediation.as_deref(), Some("do the fix"));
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
    let mut input: Vec<FindingV3> = Vec::new();
    for i in 0..30u32 {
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
    assert_eq!(out.len(), 25);
    assert_eq!(
        out[0].id, "f_block",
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
    let mut evens_odds: Vec<FindingV3> = base.iter().step_by(2).cloned().collect();
    evens_odds.extend(base.iter().skip(1).step_by(2).cloned());
    let mut reversed_evens = evens_odds.clone();
    reversed_evens.reverse();
    assert_eq!(dedupe_findings(evens_odds), want, "even/odd shuffle");
    assert_eq!(dedupe_findings(reversed_evens), want, "reversed shuffle");
}
