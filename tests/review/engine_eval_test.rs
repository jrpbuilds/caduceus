//! Eval matcher + rescore pins (Phase 1 P2/P5, test-target
//! only — no `src/` harness). This is the normative reference
//! implementation of the recon §5 matcher and §6 rescore
//! contract that the Phase 2.4 harness must reproduce:
//! same category+path, location = symbol-equal OR |Δline|≤5
//! OR same 10-line bucket (`line/10`); path-only when the
//! expected case asserts `line: null, symbol: null`; greedy
//! by (confidence desc, predicted id asc, expected index asc),
//! each side matched at most once; severity below expected
//! is a recall hit plus a `severity_miss` tally; `legacy:true`
//! excluded from denominators; headline over
//! `source ∈ {hand, adjudicated}` only.

use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq)]
struct Expected {
    category: &'static str,
    path: Option<&'static str>,
    line: Option<i64>,
    symbol: Option<&'static str>,
    severity: &'static str,
    source: &'static str,
    legacy: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct Predicted {
    id: String,
    category: String,
    path: Option<String>,
    line: Option<i64>,
    symbol: Option<String>,
    severity: String,
    confidence: u64,
    source_finder: String,
}

fn expected(category: &'static str, path: &'static str, line: i64) -> Expected {
    Expected {
        category,
        path: Some(path),
        line: Some(line),
        symbol: None,
        severity: "blocking",
        source: "hand",
        legacy: false,
    }
}

fn predicted(id: &str, category: &'static str, path: &'static str, line: i64) -> Predicted {
    Predicted {
        id: id.to_string(),
        category: category.to_string(),
        path: Some(path.to_string()),
        line: Some(line),
        symbol: None,
        severity: "blocking".to_string(),
        confidence: 90,
        source_finder: "core".to_string(),
    }
}

fn severity_rank(severity: &str) -> u8 {
    match severity {
        "blocking" => 2,
        "warning" => 1,
        _ => 0,
    }
}

fn location_matches(e: &Expected, p: &Predicted) -> bool {
    if e.line.is_none() && e.symbol.is_none() {
        return true; // path-only assertion
    }
    if let (Some(es), Some(ps)) = (e.symbol, p.symbol.as_deref()) {
        if es == ps {
            return true;
        }
    }
    if let (Some(el), Some(pl)) = (e.line, p.line) {
        if (el - pl).abs() <= 5 || el.div_euclid(10) == pl.div_euclid(10) {
            return true;
        }
    }
    false
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Score {
    tp: usize,
    fp: usize,
    fn_: usize,
    severity_misses: usize,
    /// (source_finder, category) -> (tp, fp, fn); never pooled.
    strata: BTreeMap<(String, String), (usize, usize, usize)>,
    legacy_excluded: usize,
    appendix_uncertain: usize,
}

fn score(cases: &[Expected], preds: &[Predicted]) -> Score {
    let headline: Vec<&Expected> = cases
        .iter()
        .filter(|c| !c.legacy && matches!(c.source, "hand" | "adjudicated"))
        .collect();
    let mut pairs: Vec<(usize, usize)> = Vec::new(); // (pred idx, headline idx)
    for (pi, p) in preds.iter().enumerate() {
        for (ei, e) in headline.iter().enumerate() {
            if e.category == p.category && e.path == p.path.as_deref() && location_matches(e, p) {
                pairs.push((pi, ei));
            }
        }
    }
    pairs.sort_by(|&(pa, ea), &(pb, eb)| {
        preds[pb]
            .confidence
            .cmp(&preds[pa].confidence)
            .then(preds[pa].id.cmp(&preds[pb].id))
            .then(ea.cmp(&eb))
    });
    let mut used_pred = vec![false; preds.len()];
    let mut used_case = vec![false; headline.len()];
    let mut out = Score {
        legacy_excluded: cases.iter().filter(|c| c.legacy).count(),
        appendix_uncertain: cases
            .iter()
            .filter(|c| !c.legacy && c.source == "uncertain")
            .count(),
        ..Default::default()
    };
    for (pi, ei) in pairs {
        if used_pred[pi] || used_case[ei] {
            continue;
        }
        used_pred[pi] = true;
        used_case[ei] = true;
        out.tp += 1;
        if severity_rank(&preds[pi].severity) < severity_rank(headline[ei].severity) {
            out.severity_misses += 1;
        }
        let key = (preds[pi].source_finder.clone(), preds[pi].category.clone());
        out.strata.entry(key).or_default().0 += 1;
    }
    for (pi, p) in preds.iter().enumerate() {
        if !used_pred[pi] {
            out.fp += 1;
            out.strata
                .entry((p.source_finder.clone(), p.category.clone()))
                .or_default()
                .1 += 1;
        }
    }
    for (ei, e) in headline.iter().enumerate() {
        if !used_case[ei] {
            out.fn_ += 1;
            let _ = e;
        }
    }
    out
}

fn predicted_blocking(preds: &[Predicted]) -> bool {
    preds.iter().any(|p| p.severity == "blocking")
}

fn expected_blocking(cases: &[Expected]) -> bool {
    cases
        .iter()
        .filter(|c| !c.legacy && matches!(c.source, "hand" | "adjudicated"))
        .any(|c| c.severity == "blocking")
}

/// First 8 hex chars of SHA-256 over canonical cases bytes.
fn corpus_hash8(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().take(4).map(|b| format!("{b:02x}")).collect()
}

const BAND_HEADER: &str =
    "Descriptive finder-confidence bands (gate-off: no persist/drop/downgrade semantics; `legacy` excluded)";

fn band_of(confidence: u64) -> &'static str {
    match confidence {
        90..=100 => "90-100",
        70..=89 => "70-89",
        40..=69 => "40-69",
        _ => "0-39",
    }
}

/// Band counts over all predictions; per-category×band only
/// where the category has ≥5 predictions (small cells are
/// noise, suppressed).
type BandCounts = (
    BTreeMap<&'static str, usize>,
    BTreeMap<String, BTreeMap<&'static str, usize>>,
);

fn band_counts(preds: &[Predicted]) -> BandCounts {
    let mut total: BTreeMap<&str, usize> = BTreeMap::new();
    let mut per_category: BTreeMap<&str, u64> = BTreeMap::new();
    for p in preds {
        *total.entry(band_of(p.confidence)).or_default() += 1;
        *per_category.entry(p.category.as_str()).or_default() += 1;
    }
    let mut by_category: BTreeMap<String, BTreeMap<&str, usize>> = BTreeMap::new();
    for p in preds {
        if per_category[p.category.as_str()] >= 5 {
            *by_category
                .entry(p.category.clone())
                .or_default()
                .entry(band_of(p.confidence))
                .or_default() += 1;
        }
    }
    (total, by_category)
}

#[test]
fn location_rules_symbol_window_and_bucket() {
    let mut e = expected("correctness", "src/a.rs", 100);
    e.symbol = Some("run");
    let mut same_symbol_far = predicted("p1", "correctness", "src/a.rs", 500);
    same_symbol_far.symbol = Some("run".to_string());
    assert_eq!(
        score(&[e.clone()], &[same_symbol_far]).tp,
        1,
        "symbol-equal"
    );

    let near = predicted("p2", "correctness", "src/a.rs", 104);
    assert_eq!(score(&[e.clone()], &[near]).tp, 1, "|Δline|<=5");

    let bucket = expected("correctness", "src/a.rs", 19);
    let same_bucket = predicted("p3", "correctness", "src/a.rs", 12);
    assert_eq!(
        score(std::slice::from_ref(&bucket), &[same_bucket]).tp,
        1,
        "same 10-line bucket"
    );

    let other_bucket = predicted("p4", "correctness", "src/a.rs", 9);
    let s = score(&[bucket], &[other_bucket]);
    assert_eq!((s.tp, s.fn_, s.fp), (0, 1, 1), "Δ10 across buckets misses");
}

#[test]
fn path_only_expected_matches_any_line() {
    let mut e = expected("security", "src/a.rs", 3);
    e.line = None;
    e.symbol = None;
    let p = predicted("p1", "security", "src/a.rs", 9876);
    assert_eq!(score(&[e], &[p]).tp, 1);
}

#[test]
fn category_mismatch_is_fn_plus_fp() {
    let e = expected("security", "src/a.rs", 5);
    let p = predicted("p1", "correctness", "src/a.rs", 5);
    let s = score(&[e], &[p]);
    assert_eq!((s.tp, s.fp, s.fn_), (0, 1, 1));
}

#[test]
fn greedy_tie_break_confidence_then_predicted_id() {
    let e = expected("correctness", "src/a.rs", 10);
    let mut low = predicted("a_low", "correctness", "src/a.rs", 10);
    low.confidence = 50;
    let mut high = predicted("z_high", "correctness", "src/a.rs", 10);
    high.confidence = 95;
    let s = score(std::slice::from_ref(&e), &[low, high]);
    assert_eq!((s.tp, s.fp), (1, 1), "higher confidence wins the case");

    let mut first = predicted("a_first", "correctness", "src/a.rs", 10);
    first.confidence = 80;
    let mut second = predicted("b_second", "correctness", "src/a.rs", 10);
    second.confidence = 80;
    let s = score(&[e], &[second, first]);
    assert_eq!((s.tp, s.fp), (1, 1), "id-asc breaks the tie, one TP one FP");
}

#[test]
fn severity_below_expected_is_hit_plus_severity_miss() {
    let e = expected("security", "src/a.rs", 5); // blocking
    let mut p = predicted("p1", "security", "src/a.rs", 5);
    p.severity = "warning".to_string();
    let s = score(std::slice::from_ref(&e), &[p]);
    assert_eq!(s.tp, 1);
    assert_eq!(s.severity_misses, 1);
    // Verdict correctness is scored separately from severity.
    assert!(expected_blocking(&[e]));
    assert!(!predicted_blocking(&[Predicted {
        severity: "warning".to_string(),
        ..predicted("x", "security", "src/a.rs", 5)
    }]));
}

#[test]
fn legacy_and_non_headline_sources_leave_denominators() {
    let mut legacy = expected("correctness", "src/old.rs", 1);
    legacy.legacy = true;
    let mut uncertain = expected("correctness", "src/u.rs", 1);
    uncertain.source = "uncertain";
    let mut weak = expected("correctness", "src/w.rs", 1);
    weak.source = "weak-github";
    let s = score(&[legacy, uncertain, weak], &[]);
    assert_eq!(s.fn_, 0, "no headline cases, no headline FN");
    assert_eq!(s.legacy_excluded, 1);
    assert_eq!(s.appendix_uncertain, 1);
}

#[test]
fn strata_are_never_pooled_across_finders() {
    let e = expected("security", "src/a.rs", 5);
    let mut p = predicted("p1", "security", "src/a.rs", 5);
    p.source_finder = "static:core/cloud-credential".to_string();
    let s = score(&[e], &[p]);
    assert_eq!(
        s.strata
            .get(&("static:core/cloud-credential".into(), "security".into())),
        Some(&(1, 0, 0))
    );
    assert!(!s.strata.contains_key(&("core".into(), "security".into())));
}

#[test]
fn rescore_is_deterministic_across_json_round_trip() {
    let cases = vec![
        expected("correctness", "src/a.rs", 10),
        expected("security", "src/b.rs", 20),
    ];
    let preds = vec![
        predicted("p1", "correctness", "src/a.rs", 12),
        predicted("p2", "security", "src/zz.rs", 1),
    ];
    let first = score(&cases, &preds);
    let second = score(&cases, &preds);
    assert_eq!(first, second, "rescore from recorded predictions");

    // Round-trip predictions through JSON and rescore.
    let wire: Vec<serde_json::Value> = preds
        .iter()
        .map(|p| {
            serde_json::json!({
                "id": p.id, "category": p.category, "path": p.path,
                "line": p.line, "symbol": p.symbol, "severity": p.severity,
                "confidence": p.confidence, "source_finder": p.source_finder,
            })
        })
        .collect();
    let encoded = serde_json::to_string(&wire).expect("encode predictions");
    let decoded: Vec<serde_json::Value> =
        serde_json::from_str(&encoded).expect("decode predictions");
    let reparsed: Vec<Predicted> = decoded
        .iter()
        .map(|v| Predicted {
            id: v["id"].as_str().expect("id").to_string(),
            category: v["category"].as_str().expect("cat").to_string(),
            path: v["path"].as_str().map(str::to_string),
            line: v["line"].as_i64(),
            symbol: v["symbol"].as_str().map(str::to_string),
            severity: v["severity"].as_str().expect("sev").to_string(),
            confidence: v["confidence"].as_u64().expect("conf"),
            source_finder: v["source_finder"].as_str().expect("sf").to_string(),
        })
        .collect();
    assert_eq!(
        score(&cases, &reparsed),
        first,
        "rescore from JSON-recorded predictions is identical"
    );
    assert_eq!(corpus_hash8(b""), "e3b0c442", "sha256 empty-vector prefix");
    assert_eq!(first.tp, 1);
    assert_eq!(first.fp, 1);
    assert_eq!(first.fn_, 1);
}

#[test]
fn descriptive_bands_header_counts_and_small_cell_suppression() {
    assert!(BAND_HEADER.contains("gate-off: no persist/drop/downgrade semantics"));
    assert!(BAND_HEADER.contains("`legacy` excluded"));
    let mut preds: Vec<Predicted> = Vec::new();
    for confidence in [95, 85, 75, 50, 10] {
        let mut p = predicted(&format!("s{confidence}"), "security", "src/a.rs", 1);
        p.confidence = confidence;
        preds.push(p);
    }
    // One lonely correctness prediction: its category cell is
    // suppressed (<5), totals still count it.
    let mut lone = predicted("lone", "correctness", "src/a.rs", 1);
    lone.confidence = 99;
    preds.push(lone);
    let (total, by_category) = band_counts(&preds);
    assert_eq!(total.get("90-100"), Some(&2));
    assert_eq!(total.get("70-89"), Some(&2));
    assert_eq!(total.get("40-69"), Some(&1));
    assert_eq!(total.get("0-39"), Some(&1));
    assert!(by_category.contains_key("security"));
    assert!(
        !by_category.contains_key("correctness"),
        "categories under 5 predictions are suppressed"
    );
}
