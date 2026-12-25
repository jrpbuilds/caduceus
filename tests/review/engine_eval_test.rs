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
//! `source ∈ {hand, adjudicated}` with `origin: real` only
//! (GT1 B1: synthetic-origin gold is appendix-only, keyed on
//! provenance `source_kind` agreement enforced in
//! `score_checked`).
//!
//! Slice A C12 (D7-21 named deltas M1–M5): `score` gains the
//! persist filter, the excluded-match pass (uncertain /
//! weak-github / disputed-pending never FP), FN-by-expected-
//! category, lane recall by the landed category partition,
//! and blocking-precision counts; `score_checked` is the
//! stamp-pooling refusal boundary. Shipped Phase-1 pins keep
//! their names and expectations.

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
    /// GT1 B1: `real` | `synthetic-seeded` (expected.json shape).
    origin: &'static str,
    /// Row-local projection of meta provenance `source_kind`
    /// (`gt2-escape` | `postmerge-fix` | `synthetic-seeded`);
    /// `score_checked` refuses origin/provenance disagreement.
    source_kind: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GateDecision {
    Persist,
    Dropped,
    ErrorPersist,
}

/// GT1 B3 8-field run stamp tuple: {finder_model,
/// verifier_model, synth_model, rubric_version, band_pair,
/// budget_preset, binary_tree_sha, corpus_hash8 +
/// corpus_label_version}. `cases_sha256` rides along as the
/// binding-internal full hash. Scores are comparable only
/// within one uniform tuple (StampMismatch) bound to one
/// corpus (StaleBinding).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Stamps {
    finder_model: String,
    verifier_model: String,
    synth_model: String,
    rubric_version: u32,
    band_pair: String,
    budget_preset: String,
    binary_tree_sha: String,
    corpus_hash8: String,
    cases_sha256: String,
    corpus_label_version: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CorpusBinding {
    corpus_hash8: String,
    cases_sha256: String,
    corpus_label_version: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum MatcherError {
    UnknownSource(String),
    MissingStamp,
    StampMismatch,
    StaleBinding,
    DuplicatePredictedId(String),
    UnknownSeverity(String),
    UnknownOrigin(String),
    UnknownSourceKind(String),
    OriginProvenanceMismatch,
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
    /// Consumed, never computed, by the matcher.
    gate_decision: GateDecision,
    stamps: Option<Stamps>,
    /// False only for synthesised error-persist rows in
    /// `score_band_pair` (sweep-side band-fit exclusion).
    fitted: bool,
}

/// Uniform stamps for shipped Phase-1 fixture rows.
fn test_stamps() -> Stamps {
    Stamps {
        finder_model: "f-test".to_string(),
        verifier_model: "m-test".to_string(),
        synth_model: "s-test".to_string(),
        rubric_version: 1,
        band_pair: "test".to_string(),
        budget_preset: "test".to_string(),
        binary_tree_sha: "1".repeat(40),
        corpus_hash8: "abcd1234".to_string(),
        cases_sha256: "0".repeat(64),
        corpus_label_version: "v1".to_string(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BandPair {
    persist_at: u8,
    blocking_at: u8,
}

/// Sweep-side capture-row input shape for `score_band_pair`.
#[derive(Clone, Debug, PartialEq)]
struct SweepCaptureRow {
    id: String,
    category: String,
    path: Option<String>,
    line: Option<i64>,
    symbol: Option<String>,
    proposed_severity: String,
    final_confidence: Option<u8>,
    source_finder: String,
    recorded_gate_decision: GateDecision,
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
        origin: "real",
        source_kind: "gt2-escape",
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
        gate_decision: GateDecision::Persist,
        stamps: Some(test_stamps()),
        fitted: true,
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
    /// D7-21 M2: unmatched headline counts by expected category.
    fn_by_category: BTreeMap<String, usize>,
    /// (owning lane, category) -> (tp, headline total); the
    /// owning lane is the landed category partition.
    lane_recall: BTreeMap<(String, String), (usize, usize)>,
    /// D7-21 M1/M3: persist matches against excluded sources.
    excluded_match: BTreeMap<&'static str, usize>,
    pending_count: usize,
    tp_blocking: usize,
    predicted_blocking: usize,
    /// GT1 B1: synthetic-origin golds (appendix stratum) and
    /// predictions matched against them; never headline TP/FN
    /// and never FP (consumed like excluded matches).
    synthetic_excluded: usize,
    synthetic_match: usize,
}

fn owning_lane(category: &str) -> &'static str {
    match category {
        "correctness" | "tests" | "other" => "correctness",
        "security" => "security",
        "performance" | "api_compat" | "style" | "docs" => "performance",
        _ => "unassigned",
    }
}

fn greedy_order(pairs: &mut [(usize, usize)], preds: &[Predicted]) {
    pairs.sort_by(|&(pa, ea), &(pb, eb)| {
        preds[pb]
            .confidence
            .cmp(&preds[pa].confidence)
            .then(preds[pa].id.cmp(&preds[pb].id))
            .then(ea.cmp(&eb))
    });
}

fn score(cases: &[Expected], preds: &[Predicted]) -> Score {
    // GT1 B1: synthetic-origin gold is appendix-only. The matcher
    // `source` field cannot carry this exclusion (seed synthetic
    // golds carry source "hand"), so headline keys on `origin`
    // plus provenance `source_kind`; agreement between the two is
    // enforced at the checked boundary (`score_checked`).
    let headline: Vec<&Expected> = cases
        .iter()
        .filter(|c| {
            !c.legacy
                && matches!(c.source, "hand" | "adjudicated")
                && c.origin == "real"
                && c.source_kind != "synthetic-seeded"
        })
        .collect();
    let synthetic: Vec<&Expected> = cases
        .iter()
        .filter(|c| {
            !c.legacy && (c.origin == "synthetic-seeded" || c.source_kind == "synthetic-seeded")
        })
        .collect();
    let excluded: Vec<&Expected> = cases
        .iter()
        .filter(|c| {
            !c.legacy
                && matches!(c.source, "uncertain" | "weak-github" | "disputed-pending")
                && c.origin != "synthetic-seeded"
                && c.source_kind != "synthetic-seeded"
        })
        .collect();
    // Persist filter (D7-21 M4): dropped rows are invisible.
    let live: Vec<usize> = preds
        .iter()
        .enumerate()
        .filter(|(_, p)| p.gate_decision != GateDecision::Dropped)
        .map(|(i, _)| i)
        .collect();
    let mut pairs: Vec<(usize, usize)> = Vec::new(); // (pred idx, headline idx)
    for &pi in &live {
        let p = &preds[pi];
        for (ei, e) in headline.iter().enumerate() {
            if e.category == p.category && e.path == p.path.as_deref() && location_matches(e, p) {
                pairs.push((pi, ei));
            }
        }
    }
    greedy_order(&mut pairs, preds);
    let mut used_pred = vec![false; preds.len()];
    let mut used_case = vec![false; headline.len()];
    let mut excluded_used_pred = vec![false; preds.len()];
    let mut out = Score {
        legacy_excluded: cases.iter().filter(|c| c.legacy).count(),
        appendix_uncertain: cases
            .iter()
            .filter(|c| !c.legacy && c.source == "uncertain")
            .count(),
        pending_count: cases
            .iter()
            .filter(|c| !c.legacy && c.source == "disputed-pending")
            .count(),
        synthetic_excluded: synthetic.len(),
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
        if preds[pi].severity == "blocking" {
            out.tp_blocking += 1;
        }
        let key = (preds[pi].source_finder.clone(), preds[pi].category.clone());
        out.strata.entry(key).or_default().0 += 1;
        let lane = owning_lane(headline[ei].category);
        if lane != "unassigned" {
            out.lane_recall
                .entry((lane.to_string(), headline[ei].category.to_string()))
                .or_default()
                .0 += 1;
        }
    }
    // Excluded-match pass (D7-21 M1/M3): same greedy order;
    // a match buckets by source and consumes the prediction.
    let mut epairs: Vec<(usize, usize)> = Vec::new(); // (pred idx, excluded idx)
    for &pi in &live {
        if used_pred[pi] {
            continue;
        }
        let p = &preds[pi];
        for (ei, e) in excluded.iter().enumerate() {
            if e.category == p.category && e.path == p.path.as_deref() && location_matches(e, p) {
                epairs.push((pi, ei));
            }
        }
    }
    greedy_order(&mut epairs, preds);
    let mut used_excluded = vec![false; excluded.len()];
    for (pi, ei) in epairs {
        if used_pred[pi] || used_excluded[ei] {
            continue;
        }
        used_pred[pi] = true;
        used_excluded[ei] = true;
        excluded_used_pred[pi] = true;
        *out.excluded_match.entry(excluded[ei].source).or_default() += 1;
    }
    // Synthetic-appendix pass (GT1 B1): same greedy consumption
    // as the excluded pass — a prediction matching synthetic gold
    // is consumed (appendix hit), never FP, and stays out of the
    // blocking-precision terms exactly like excluded matches.
    let mut spairs: Vec<(usize, usize)> = Vec::new(); // (pred idx, synthetic idx)
    for &pi in &live {
        if used_pred[pi] {
            continue;
        }
        let p = &preds[pi];
        for (ei, e) in synthetic.iter().enumerate() {
            if e.category == p.category && e.path == p.path.as_deref() && location_matches(e, p) {
                spairs.push((pi, ei));
            }
        }
    }
    greedy_order(&mut spairs, preds);
    let mut used_synthetic = vec![false; synthetic.len()];
    for (pi, ei) in spairs {
        if used_pred[pi] || used_synthetic[ei] {
            continue;
        }
        used_pred[pi] = true;
        used_synthetic[ei] = true;
        excluded_used_pred[pi] = true;
        out.synthetic_match += 1;
    }
    for &pi in &live {
        let p = &preds[pi];
        if !excluded_used_pred[pi] && p.severity == "blocking" {
            out.predicted_blocking += 1;
        }
        if !used_pred[pi] {
            out.fp += 1;
            out.strata
                .entry((p.source_finder.clone(), p.category.clone()))
                .or_default()
                .1 += 1;
        }
    }
    for (ei, e) in headline.iter().enumerate() {
        let lane = owning_lane(e.category);
        if lane != "unassigned" {
            out.lane_recall
                .entry((lane.to_string(), e.category.to_string()))
                .or_default()
                .1 += 1;
        }
        if !used_case[ei] {
            out.fn_ += 1;
            *out.fn_by_category
                .entry(e.category.to_string())
                .or_default() += 1;
        }
    }
    out
}

/// Stamp-pooling refusal boundary (D7-21/sweep W11 twin):
/// validates sources, severities, duplicate ids, and stamp
/// uniformity/binding before delegating to `score`; never
/// emits a partial score. An empty prediction set carries
/// no stamps to contradict the binding.
///
/// Procedural corpus barrier (#571 item 2): scoring entry
/// points take raw rows, not the validated corpus type
/// (`OpenedCorpus` lives in the eval-harness binary; this
/// matcher binary cannot consume it). Corpus-level refusal
/// therefore happens at open time in that binary, and this
/// seam re-validates everything row-local. The empty-
/// prediction case is intended behaviour, not an accident:
/// with no predictions there are no stamps to contradict
/// the binding, so the binding check is vacuous while
/// expected-side validation (source/severity) still runs.
/// Pinned by
/// `matcher_score_checked_empty_predictions_semantics_are_intended`.
fn score_checked(
    expected: &[Expected],
    predicted: &[Predicted],
    binding: &CorpusBinding,
) -> Result<Score, MatcherError> {
    for e in expected {
        if !matches!(
            e.source,
            "hand" | "adjudicated" | "uncertain" | "weak-github" | "disputed-pending"
        ) {
            return Err(MatcherError::UnknownSource(e.source.to_string()));
        }
        if !matches!(e.severity, "blocking" | "warning" | "suggestion") {
            return Err(MatcherError::UnknownSeverity(e.severity.to_string()));
        }
        // GT1 B1 freeze-time agreement (expected-side, runs even
        // with zero predictions): matcher `origin` and provenance
        // `source_kind` must agree — synthetic on one side means
        // synthetic on the other — or the checked boundary refuses
        // rather than scoring a mislabelled gold into headline.
        if !matches!(e.origin, "real" | "synthetic-seeded") {
            return Err(MatcherError::UnknownOrigin(e.origin.to_string()));
        }
        if !matches!(
            e.source_kind,
            "gt2-escape" | "postmerge-fix" | "synthetic-seeded"
        ) {
            return Err(MatcherError::UnknownSourceKind(e.source_kind.to_string()));
        }
        if (e.origin == "synthetic-seeded") != (e.source_kind == "synthetic-seeded") {
            return Err(MatcherError::OriginProvenanceMismatch);
        }
    }
    let mut seen_ids = std::collections::BTreeSet::new();
    let mut first: Option<&Stamps> = None;
    for p in predicted {
        if !matches!(p.severity.as_str(), "blocking" | "warning" | "suggestion") {
            return Err(MatcherError::UnknownSeverity(p.severity.clone()));
        }
        if !seen_ids.insert(p.id.clone()) {
            return Err(MatcherError::DuplicatePredictedId(p.id.clone()));
        }
        let Some(stamps) = &p.stamps else {
            return Err(MatcherError::MissingStamp);
        };
        match first {
            None => first = Some(stamps),
            Some(f) if f != stamps => return Err(MatcherError::StampMismatch),
            Some(_) => {}
        }
    }
    if let Some(f) = first {
        if f.corpus_hash8 != binding.corpus_hash8
            || f.cases_sha256 != binding.cases_sha256
            || f.corpus_label_version != binding.corpus_label_version
        {
            return Err(MatcherError::StaleBinding);
        }
    }
    Ok(score(expected, predicted))
}

/// Scoring-side band-pair synthesis over capture rows:
/// persist iff `final_confidence >= persist_at` or the row
/// is error-persist; severity upgrades to blocking iff
/// `final_confidence >= blocking_at`, otherwise the row's
/// `proposed_severity` is preserved (error-persist rows
/// carry no confidence and persist at proposed severity).
/// Synthesised rows are never written back.
fn score_band_pair(expected: &[Expected], captures: &[SweepCaptureRow], pair: BandPair) -> Score {
    let preds: Vec<Predicted> = captures
        .iter()
        .map(|c| {
            let error_persist = c.recorded_gate_decision == GateDecision::ErrorPersist;
            let persist = error_persist || c.final_confidence.is_some_and(|f| f >= pair.persist_at);
            let severity = if c.final_confidence.is_some_and(|f| f >= pair.blocking_at) {
                "blocking".to_string()
            } else {
                c.proposed_severity.clone()
            };
            Predicted {
                id: c.id.clone(),
                category: c.category.clone(),
                path: c.path.clone(),
                line: c.line,
                symbol: c.symbol.clone(),
                severity,
                confidence: u64::from(c.final_confidence.unwrap_or(0)),
                source_finder: c.source_finder.clone(),
                gate_decision: if !persist {
                    GateDecision::Dropped
                } else if error_persist {
                    GateDecision::ErrorPersist
                } else {
                    GateDecision::Persist
                },
                stamps: None,
                fitted: !error_persist,
            }
        })
        .collect();
    score(expected, &preds)
}

/// (tp_blocking, predicted_blocking) counts over the cut
/// stratum; a zero denominator is suppression, never 0/0
/// quoted as a rate (sweep-side rendering owns that call).
fn blocking_precision(score: &Score) -> (usize, usize) {
    (score.tp_blocking, score.predicted_blocking)
}

/// (expected_fail, predicted_fail): any headline blocking
/// expected; any persist blocking prediction.
fn verdict_row(expected: &[Expected], predicted: &[Predicted]) -> (bool, bool) {
    let expected_fail = expected.iter().any(|e| {
        !e.legacy
            && matches!(e.source, "hand" | "adjudicated")
            && e.origin == "real"
            && e.severity == "blocking"
    });
    let predicted_fail = predicted
        .iter()
        .any(|p| p.gate_decision != GateDecision::Dropped && p.severity == "blocking");
    (expected_fail, predicted_fail)
}

fn predicted_blocking(preds: &[Predicted]) -> bool {
    preds.iter().any(|p| p.severity == "blocking")
}

fn expected_blocking(cases: &[Expected]) -> bool {
    cases
        .iter()
        .filter(|c| !c.legacy && matches!(c.source, "hand" | "adjudicated") && c.origin == "real")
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
    // Winner identity is observable only through severity: the
    // expected case is blocking, so a warning-severity winner
    // tallies a severity miss the blocking winner does not
    // (counts alone are winner-invariant).
    let e = expected("correctness", "src/a.rs", 10);
    let mut low = predicted("a_low", "correctness", "src/a.rs", 10);
    low.confidence = 50;
    let mut high = predicted("z_high", "correctness", "src/a.rs", 10);
    high.confidence = 95;
    high.severity = "warning".to_string();
    let s = score(std::slice::from_ref(&e), &[low, high]);
    assert_eq!(
        (s.tp, s.fp, s.severity_misses),
        (1, 1, 1),
        "higher confidence wins the case (warning winner = severity miss)"
    );

    let mut first = predicted("a_first", "correctness", "src/a.rs", 10);
    first.confidence = 80;
    let mut second = predicted("b_second", "correctness", "src/a.rs", 10);
    second.confidence = 80;
    second.severity = "warning".to_string();
    let s = score(std::slice::from_ref(&e), &[second, first]);
    assert_eq!(
        (s.tp, s.fp, s.severity_misses),
        (1, 1, 0),
        "id-asc breaks the tie: a_first (blocking) wins, no severity miss"
    );

    // Expected-index asc: one warning prediction matches two
    // expecteds; index 0 (blocking) must win the prediction.
    let mut e_warn = expected("correctness", "src/a.rs", 10);
    e_warn.severity = "warning";
    let mut only = predicted("p_only", "correctness", "src/a.rs", 10);
    only.severity = "warning".to_string();
    let s = score(&[e, e_warn], &[only]);
    assert_eq!(
        (s.tp, s.fp, s.fn_, s.severity_misses),
        (1, 0, 1, 1),
        "expected-index asc: the blocking case at index 0 wins"
    );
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
            gate_decision: GateDecision::Persist,
            stamps: Some(test_stamps()),
            fitted: true,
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

fn leak_str(s: &str) -> &'static str {
    Box::leak(s.to_string().into_boxed_str())
}

fn binding_of(stamps: &Stamps) -> CorpusBinding {
    CorpusBinding {
        corpus_hash8: stamps.corpus_hash8.clone(),
        cases_sha256: stamps.cases_sha256.clone(),
        corpus_label_version: stamps.corpus_label_version.clone(),
    }
}

#[test]
fn matcher_m1_excluded_match_never_fp_per_source() {
    for source in ["uncertain", "weak-github", "disputed-pending"] {
        let mut e = expected("correctness", "src/a.rs", 10);
        e.source = source;
        let p = predicted("p1", "correctness", "src/a.rs", 12);
        let s = score(&[e], &[p]);
        assert_eq!(
            (s.tp, s.fp, s.fn_),
            (0, 0, 0),
            "excluded {source} never scores"
        );
        assert_eq!(s.excluded_match.get(source), Some(&1));
    }
}

#[test]
fn matcher_m2_fn_by_expected_category_and_lane_recall() {
    let cases = [
        expected("correctness", "src/a.rs", 10),
        expected("security", "src/b.rs", 20),
    ];
    let wrong = predicted("p1", "performance", "src/zz.rs", 1);
    let s = score(&cases, &[wrong]);
    assert_eq!(s.fn_, 2);
    assert_eq!(s.fn_by_category.get("correctness"), Some(&1));
    assert_eq!(s.fn_by_category.get("security"), Some(&1));
    assert_eq!(
        s.lane_recall
            .get(&("performance".to_string(), "performance".to_string())),
        None,
        "no performance headline, no performance lane row"
    );
    assert_eq!(
        s.lane_recall
            .get(&("correctness".to_string(), "correctness".to_string())),
        Some(&(0, 1))
    );
    assert_eq!(owning_lane("tests"), "correctness");
    assert_eq!(owning_lane("other"), "correctness");
    assert_eq!(owning_lane("api_compat"), "performance");
    assert_eq!(owning_lane("style"), "performance");
    assert_eq!(owning_lane("docs"), "performance");
    assert_eq!(owning_lane("bogus"), "unassigned");
}

#[test]
fn matcher_m3_disputed_pending_counts_and_never_fns() {
    let mut pending = expected("security", "src/b.rs", 5);
    pending.source = "disputed-pending";
    let s = score(std::slice::from_ref(&pending), &[]);
    assert_eq!(s.pending_count, 1);
    assert_eq!(s.fn_, 0, "unmatched pending is appendix, never FN");
    let binding = binding_of(&test_stamps());
    assert!(score_checked(&[pending.clone()], &[], &binding).is_ok());
    let mut typo = pending;
    typo.source = "disputed_pending";
    assert_eq!(
        score_checked(&[typo], &[], &binding),
        Err(MatcherError::UnknownSource("disputed_pending".to_string()))
    );
}

#[test]
fn matcher_m4_gate_dropped_invisible_error_persist_scores() {
    let cases = [
        expected("correctness", "src/a.rs", 10),
        expected("security", "src/b.rs", 5),
    ];
    let mut dropped = predicted("p1", "correctness", "src/a.rs", 10);
    dropped.gate_decision = GateDecision::Dropped;
    let mut err = predicted("p2", "security", "src/b.rs", 5);
    err.gate_decision = GateDecision::ErrorPersist;
    err.severity = "warning".to_string();
    let s = score(&cases, &[dropped, err]);
    assert_eq!((s.tp, s.fp, s.fn_), (1, 0, 1));
    assert_eq!(s.severity_misses, 1);
    assert_eq!(s.fn_by_category.get("correctness"), Some(&1));
}

#[test]
fn matcher_m5_blocking_precision_and_verdict_known_answers() {
    let mut unc = expected("correctness", "src/c.rs", 10);
    unc.source = "uncertain";
    let cases = [
        expected("correctness", "src/a.rs", 10),
        expected("correctness", "src/b.rs", 10),
        unc,
    ];
    let mut warn_tp = predicted("p4", "correctness", "src/b.rs", 10);
    warn_tp.severity = "warning".to_string();
    let preds = [
        predicted("p1", "correctness", "src/a.rs", 10),
        predicted("p2", "correctness", "src/zz.rs", 1),
        predicted("p3", "correctness", "src/c.rs", 10),
        warn_tp,
    ];
    let s = score(&cases, &preds);
    assert_eq!(
        blocking_precision(&s),
        (1, 2),
        "excluded match in neither term"
    );
    assert_eq!(verdict_row(&cases, &preds), (true, true));
    assert_eq!(blocking_precision(&Score::default()), (0, 0));
}

#[test]
fn matcher_score_checked_refusals() {
    let cases = [expected("correctness", "src/a.rs", 10)];
    let binding = binding_of(&test_stamps());
    let good = predicted("p1", "correctness", "src/a.rs", 10);
    assert!(score_checked(&cases, std::slice::from_ref(&good), &binding).is_ok());

    let mut no_stamp = good.clone();
    no_stamp.stamps = None;
    assert_eq!(
        score_checked(&cases, &[no_stamp], &binding),
        Err(MatcherError::MissingStamp)
    );

    let mut other_stamp = good.clone();
    other_stamp.id = "p2".to_string();
    other_stamp.stamps = Some(Stamps {
        verifier_model: "other".to_string(),
        ..test_stamps()
    });
    assert_eq!(
        score_checked(&cases, &[good.clone(), other_stamp], &binding),
        Err(MatcherError::StampMismatch)
    );

    let wrong_binding = CorpusBinding {
        corpus_hash8: "deadbeef".to_string(),
        cases_sha256: "0".repeat(64),
        corpus_label_version: "v1".to_string(),
    };
    assert_eq!(
        score_checked(&cases, std::slice::from_ref(&good), &wrong_binding),
        Err(MatcherError::StaleBinding)
    );

    assert_eq!(
        score_checked(&cases, &[good.clone(), good], &binding),
        Err(MatcherError::DuplicatePredictedId("p1".to_string()))
    );

    let mut bad_sev = predicted("p9", "correctness", "src/a.rs", 10);
    bad_sev.severity = "critical".to_string();
    assert_eq!(
        score_checked(&cases, &[bad_sev], &binding),
        Err(MatcherError::UnknownSeverity("critical".to_string()))
    );
}

#[test]
fn matcher_score_checked_empty_predictions_semantics_are_intended() {
    // #571 item 2 (procedural branch): empty-prediction
    // semantics pinned as intended behaviour, not an accident
    // of the loop shape. The binding check is vacuous with no
    // predictions; expected-side validation is not.
    let cases = [expected("correctness", "src/a.rs", 10)];
    let binding = binding_of(&test_stamps());
    let wrong_binding = CorpusBinding {
        corpus_hash8: "deadbeef".to_string(),
        cases_sha256: "0".repeat(64),
        corpus_label_version: "v1".to_string(),
    };
    // No predictions -> no stamps -> nothing contradicts even
    // a wrong binding: the sole expected case scores as FN.
    let s = score_checked(&cases, &[], &wrong_binding).expect("vacuous binding on empty preds");
    assert_eq!((s.tp, s.fp, s.fn_), (0, 0, 1));
    let s = score_checked(&cases, &[], &binding).expect("empty preds, right binding");
    assert_eq!((s.tp, s.fp, s.fn_), (0, 0, 1));
    // Expected-side validation still runs with zero preds.
    let mut bad = expected("correctness", "src/a.rs", 10);
    bad.severity = "critical";
    assert_eq!(
        score_checked(&[bad], &[], &wrong_binding),
        Err(MatcherError::UnknownSeverity("critical".to_string()))
    );
    // Contrast: one stamped prediction against the wrong
    // binding refuses — vacuity is driven by prediction count.
    let good = predicted("p1", "correctness", "src/a.rs", 10);
    assert_eq!(
        score_checked(&cases, std::slice::from_ref(&good), &wrong_binding),
        Err(MatcherError::StaleBinding)
    );
}

#[test]
fn matcher_synthetic_origin_is_appendix_only_never_headline() {
    // GT1 B1: synthetic gold (even source "hand", the seed shape
    // that leaks past a source-only filter) never enters headline
    // denominators; a matching prediction is an appendix hit,
    // never TP and never FP.
    let mut synth = expected("security", "src/a.rs", 10);
    synth.origin = "synthetic-seeded";
    synth.source_kind = "synthetic-seeded";
    let p = predicted("p1", "security", "src/a.rs", 12);
    let s = score(std::slice::from_ref(&synth), std::slice::from_ref(&p));
    assert_eq!(
        (s.tp, s.fp, s.fn_),
        (0, 0, 0),
        "synthetic match never scores headline"
    );
    assert_eq!(s.synthetic_excluded, 1);
    assert_eq!(s.synthetic_match, 1);
    let s = score(std::slice::from_ref(&synth), &[]);
    assert_eq!(s.fn_, 0, "unmatched synthetic is appendix, never FN");
    assert_eq!(s.synthetic_match, 0);
    assert!(
        !expected_blocking(&[synth]),
        "synthetic blocking is not headline"
    );
}

#[test]
fn matcher_mixed_real_and_synthetic_headline_denominator() {
    let real = expected("correctness", "src/a.rs", 10);
    let mut synth = expected("security", "src/b.rs", 5);
    synth.origin = "synthetic-seeded";
    synth.source_kind = "synthetic-seeded";
    let p = predicted("p1", "correctness", "src/a.rs", 10);
    let s = score(&[real, synth], &[p]);
    assert_eq!((s.tp, s.fp, s.fn_), (1, 0, 0));
    assert_eq!(s.synthetic_excluded, 1);
    assert_eq!(s.synthetic_match, 0);
}

#[test]
fn matcher_verdict_row_synthetic_origin_never_expected_fail() {
    // Gen-1 warning on #647: verdict_row's origin exclusion must
    // be pinned directly — removing `e.origin == "real"` from its
    // predicate must turn this red.
    let mut synth = expected("security", "src/a.rs", 10); // blocking
    synth.origin = "synthetic-seeded";
    synth.source_kind = "synthetic-seeded";
    assert_eq!(
        verdict_row(std::slice::from_ref(&synth), &[]),
        (false, false),
        "synthetic blocking gold never reads as expected-fail"
    );
    let real = expected("security", "src/b.rs", 10); // blocking, real origin
    assert_eq!(
        verdict_row(&[synth, real], &[]),
        (true, false),
        "real blocking gold still reads as expected-fail"
    );
}

#[test]
fn matcher_origin_provenance_agreement_refusals() {
    // GT1 B1 freeze-time agreement at the checked boundary:
    // origin and provenance source_kind must agree on synthetic.
    let binding = binding_of(&test_stamps());
    let mut mis_labelled = expected("correctness", "src/a.rs", 10);
    mis_labelled.origin = "synthetic-seeded"; // source_kind stays gt2-escape
    assert_eq!(
        score_checked(&[mis_labelled], &[], &binding),
        Err(MatcherError::OriginProvenanceMismatch)
    );
    let mut mis_provenanced = expected("correctness", "src/a.rs", 10);
    mis_provenanced.source_kind = "synthetic-seeded"; // origin stays real
    assert_eq!(
        score_checked(&[mis_provenanced], &[], &binding),
        Err(MatcherError::OriginProvenanceMismatch)
    );
    let mut bogus_origin = expected("correctness", "src/a.rs", 10);
    bogus_origin.origin = "partner";
    assert_eq!(
        score_checked(&[bogus_origin], &[], &binding),
        Err(MatcherError::UnknownOrigin("partner".to_string()))
    );
    let mut bogus_kind = expected("correctness", "src/a.rs", 10);
    bogus_kind.source_kind = "partner";
    assert_eq!(
        score_checked(&[bogus_kind], &[], &binding),
        Err(MatcherError::UnknownSourceKind("partner".to_string()))
    );
    for (origin, source_kind) in [
        ("real", "gt2-escape"),
        ("real", "postmerge-fix"),
        ("synthetic-seeded", "synthetic-seeded"),
    ] {
        let mut e = expected("correctness", "src/a.rs", 10);
        e.origin = origin;
        e.source_kind = source_kind;
        assert!(
            score_checked(&[e], &[], &binding).is_ok(),
            "{origin}/{source_kind} agrees"
        );
    }
}

#[test]
fn matcher_band_pair_synthetic_never_fn() {
    let mut synth = expected("correctness", "src/a.rs", 10);
    synth.origin = "synthetic-seeded";
    synth.source_kind = "synthetic-seeded";
    let s = score_band_pair(
        &[synth],
        &[],
        BandPair {
            persist_at: 70,
            blocking_at: 70,
        },
    );
    assert_eq!(s.fn_, 0);
    assert_eq!(s.synthetic_excluded, 1);
}

#[test]
fn matcher_band_pair_synthesis_thresholds_and_error_rows() {
    let cases = [
        expected("correctness", "src/a.rs", 10),
        expected("security", "src/b.rs", 5),
        expected("performance", "src/c.rs", 7),
    ];
    let captures = [
        SweepCaptureRow {
            id: "c1".to_string(),
            category: "correctness".to_string(),
            path: Some("src/a.rs".to_string()),
            line: Some(10),
            symbol: None,
            proposed_severity: "warning".to_string(),
            final_confidence: Some(80),
            source_finder: "core".to_string(),
            recorded_gate_decision: GateDecision::Persist,
        },
        SweepCaptureRow {
            id: "c2".to_string(),
            category: "security".to_string(),
            path: Some("src/b.rs".to_string()),
            line: Some(5),
            symbol: None,
            proposed_severity: "blocking".to_string(),
            final_confidence: None,
            source_finder: "core".to_string(),
            recorded_gate_decision: GateDecision::ErrorPersist,
        },
        SweepCaptureRow {
            id: "c3".to_string(),
            category: "performance".to_string(),
            path: Some("src/c.rs".to_string()),
            line: Some(7),
            symbol: None,
            proposed_severity: "blocking".to_string(),
            final_confidence: Some(50),
            source_finder: "core".to_string(),
            recorded_gate_decision: GateDecision::Persist,
        },
    ];
    // persist_at 70 / blocking_at 70: c1 persists blocking
    // (synthesised), c2 persists at proposed blocking, c3
    // (50) is dropped-side: FN, never FP.
    let s = score_band_pair(
        &cases,
        &captures,
        BandPair {
            persist_at: 70,
            blocking_at: 70,
        },
    );
    assert_eq!((s.tp, s.fp, s.fn_), (2, 0, 1));
    assert_eq!(s.tp_blocking, 2);
    assert_eq!(s.fn_by_category.get("performance"), Some(&1));
}

#[test]
fn matcher_parity_fixtures() {
    let path = format!(
        "{}/tests/eval/matcher_fixtures.json",
        env!("CARGO_MANIFEST_DIR")
    );
    let raw = std::fs::read_to_string(&path).expect("read matcher fixtures");
    let doc: serde_json::Value = serde_json::from_str(&raw).expect("parse fixtures");
    for entry in doc["entries"].as_array().expect("entries") {
        let name = entry["name"].as_str().expect("name");
        let cases: Vec<Expected> = entry["expected"]
            .as_array()
            .expect("expected array")
            .iter()
            .map(|e| Expected {
                category: leak_str(e["category"].as_str().expect("category")),
                path: e["path"].as_str().map(leak_str),
                line: e["line"].as_i64(),
                symbol: e["symbol"].as_str().map(leak_str),
                severity: leak_str(e["severity"].as_str().expect("severity")),
                source: leak_str(e["source"].as_str().expect("source")),
                legacy: e["legacy"].as_bool().expect("legacy"),
                // GT1 B1: pre-origin fixtures are real gold by
                // construction; new entries may pin origin fields.
                origin: leak_str(e["origin"].as_str().unwrap_or("real")),
                source_kind: leak_str(e["source_kind"].as_str().unwrap_or("gt2-escape")),
            })
            .collect();
        let preds: Vec<Predicted> = entry["predicted"]
            .as_array()
            .expect("predicted array")
            .iter()
            .map(|p| Predicted {
                id: p["id"].as_str().expect("id").to_string(),
                category: p["category"].as_str().expect("category").to_string(),
                path: p["path"].as_str().map(str::to_string),
                line: p["line"].as_i64(),
                symbol: p["symbol"].as_str().map(str::to_string),
                severity: p["severity"].as_str().expect("severity").to_string(),
                confidence: p["confidence"].as_u64().expect("confidence"),
                source_finder: p["source_finder"]
                    .as_str()
                    .expect("source_finder")
                    .to_string(),
                gate_decision: match p["gate_decision"].as_str().expect("gate_decision") {
                    "persist" => GateDecision::Persist,
                    "dropped" => GateDecision::Dropped,
                    "error-persist" => GateDecision::ErrorPersist,
                    other => panic!("unknown gate_decision {other}"),
                },
                stamps: if p["stamps"].is_null() {
                    None
                } else {
                    Some(Stamps {
                        finder_model: p["stamps"]["finder_model"]
                            .as_str()
                            .unwrap_or("f-test")
                            .to_string(),
                        verifier_model: p["stamps"]["verifier_model"]
                            .as_str()
                            .expect("verifier_model")
                            .to_string(),
                        rubric_version: p["stamps"]["rubric_version"]
                            .as_u64()
                            .expect("rubric_version")
                            as u32,
                        synth_model: p["stamps"]["synth_model"]
                            .as_str()
                            .unwrap_or("s-test")
                            .to_string(),
                        band_pair: p["stamps"]["band_pair"]
                            .as_str()
                            .expect("band_pair")
                            .to_string(),
                        budget_preset: p["stamps"]["budget_preset"]
                            .as_str()
                            .unwrap_or("test")
                            .to_string(),
                        binary_tree_sha: p["stamps"]["binary_tree_sha"]
                            .as_str()
                            .unwrap_or("1111111111111111111111111111111111111111")
                            .to_string(),
                        corpus_hash8: p["stamps"]["corpus_hash8"]
                            .as_str()
                            .expect("corpus_hash8")
                            .to_string(),
                        cases_sha256: p["stamps"]["cases_sha256"]
                            .as_str()
                            .expect("cases_sha256")
                            .to_string(),
                        corpus_label_version: p["stamps"]["corpus_label_version"]
                            .as_str()
                            .unwrap_or("v1")
                            .to_string(),
                    })
                },
                fitted: true,
            })
            .collect();
        let expect = &entry["expect"];
        if let Some(error_name) = expect["error"].as_str() {
            let b = &entry["binding"];
            let binding = CorpusBinding {
                corpus_hash8: b["corpus_hash8"]
                    .as_str()
                    .expect("binding hash8")
                    .to_string(),
                cases_sha256: b["cases_sha256"].as_str().expect("binding sha").to_string(),
                corpus_label_version: b["corpus_label_version"]
                    .as_str()
                    .unwrap_or("v1")
                    .to_string(),
            };
            let err = score_checked(&cases, &preds, &binding).expect_err("refusal expected");
            let got = match err {
                MatcherError::StampMismatch => "StampMismatch",
                MatcherError::MissingStamp => "MissingStamp",
                MatcherError::StaleBinding => "StaleBinding",
                MatcherError::UnknownSeverity(_) => "UnknownSeverity",
                MatcherError::UnknownSource(_) => "UnknownSource",
                MatcherError::DuplicatePredictedId(_) => "DuplicatePredictedId",
                MatcherError::UnknownOrigin(_) => "UnknownOrigin",
                MatcherError::UnknownSourceKind(_) => "UnknownSourceKind",
                MatcherError::OriginProvenanceMismatch => "OriginProvenanceMismatch",
            };
            assert_eq!(got, error_name, "fixture {name}");
            continue;
        }
        let s = score(&cases, &preds);
        let num = |key: &str| expect[key].as_u64().expect("expect count") as usize;
        assert_eq!(s.tp, num("tp"), "fixture {name} tp");
        assert_eq!(s.fp, num("fp"), "fixture {name} fp");
        assert_eq!(s.fn_, num("fn_"), "fixture {name} fn");
        assert_eq!(
            s.severity_misses,
            num("severity_misses"),
            "fixture {name} severity_misses"
        );
        assert_eq!(
            s.legacy_excluded,
            num("legacy_excluded"),
            "fixture {name} legacy"
        );
        assert_eq!(
            s.appendix_uncertain,
            num("appendix_uncertain"),
            "fixture {name} appendix"
        );
        assert_eq!(
            s.pending_count,
            num("pending_count"),
            "fixture {name} pending"
        );
        assert_eq!(
            s.tp_blocking,
            num("tp_blocking"),
            "fixture {name} tp_blocking"
        );
        assert_eq!(
            s.predicted_blocking,
            num("predicted_blocking"),
            "fixture {name} predicted_blocking"
        );
        let fn_by: BTreeMap<String, usize> = expect["fn_by_category"]
            .as_object()
            .expect("fn_by_category")
            .iter()
            .map(|(k, v)| (k.clone(), v.as_u64().expect("fn count") as usize))
            .collect();
        assert_eq!(s.fn_by_category, fn_by, "fixture {name} fn_by_category");
        let excl: BTreeMap<&str, usize> = expect["excluded_match"]
            .as_object()
            .expect("excluded_match")
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_u64().expect("excl count") as usize))
            .collect();
        let got_excl: BTreeMap<&str, usize> =
            s.excluded_match.iter().map(|(k, v)| (*k, *v)).collect();
        assert_eq!(got_excl, excl, "fixture {name} excluded_match");
        let lane_got: Vec<(String, String, usize, usize)> = s
            .lane_recall
            .iter()
            .map(|((lane, cat), &(tp, total))| (lane.clone(), cat.clone(), tp, total))
            .collect();
        let lane_expect: Vec<(String, String, usize, usize)> = expect["lane_recall"]
            .as_array()
            .expect("lane_recall")
            .iter()
            .map(|r| {
                (
                    r[0].as_str().expect("lane").to_string(),
                    r[1].as_str().expect("category").to_string(),
                    r[2].as_u64().expect("tp") as usize,
                    r[3].as_u64().expect("total") as usize,
                )
            })
            .collect();
        let mut lane_sorted = lane_expect;
        lane_sorted.sort();
        assert_eq!(lane_got, lane_sorted, "fixture {name} lane_recall");
        // Uniform-stamp entries also pass the checked boundary.
        if let Some(first) = preds.first().and_then(|p| p.stamps.as_ref()) {
            let binding = binding_of(first);
            assert_eq!(
                score_checked(&cases, &preds, &binding).expect("checked ok"),
                s,
                "fixture {name} checked parity"
            );
        }
    }
}

#[test]
fn gt1_b3_stamp_tuple_mixed_fields_refuse_and_rescore_is_free() {
    // GT1 B3: any mixed field of the 8-field stamp tuple
    // refuses pooling; label-version drift against the
    // binding refuses as stale.
    let cases = [expected("correctness", "src/a.rs", 10)];
    let binding = binding_of(&test_stamps());
    let good = predicted("p1", "correctness", "src/a.rs", 10);
    assert!(
        score_checked(&cases, std::slice::from_ref(&good), &binding).is_ok(),
        "uniform 8-field tuple scores"
    );

    let mutators: Vec<fn(&mut Stamps)> = vec![
        |s| s.finder_model = "other-finder".to_string(),
        |s| s.verifier_model = "other-verifier".to_string(),
        |s| s.synth_model = "other-synth".to_string(),
        |s| s.rubric_version = 99,
        |s| s.band_pair = "other-band".to_string(),
        |s| s.budget_preset = "other-preset".to_string(),
        |s| s.binary_tree_sha = "2".repeat(40),
        |s| s.corpus_hash8 = "deadbeef".to_string(),
        |s| s.corpus_label_version = "v-other".to_string(),
    ];
    for mutate in mutators {
        let mut other = good.clone();
        other.id = "p2".to_string();
        let mut stamps = test_stamps();
        mutate(&mut stamps);
        other.stamps = Some(stamps);
        assert_eq!(
            score_checked(&cases, &[good.clone(), other], &binding),
            Err(MatcherError::StampMismatch)
        );
    }

    let mut wrong_label = binding_of(&test_stamps());
    wrong_label.corpus_label_version = "v-other".to_string();
    assert_eq!(
        score_checked(&cases, std::slice::from_ref(&good), &wrong_label),
        Err(MatcherError::StaleBinding)
    );

    // Free rescore: persisted capture rows rescore under any
    // band pair with zero model calls (score_band_pair is pure
    // over the rows); a JSON round-trip in the CaptureRecord
    // cluster-row shape rescores identically.
    let cases = [
        expected("correctness", "src/a.rs", 10),
        expected("performance", "src/c.rs", 7),
    ];
    let captures = [
        SweepCaptureRow {
            id: "c1".to_string(),
            category: "correctness".to_string(),
            path: Some("src/a.rs".to_string()),
            line: Some(10),
            symbol: None,
            proposed_severity: "warning".to_string(),
            final_confidence: Some(80),
            source_finder: "core".to_string(),
            recorded_gate_decision: GateDecision::Persist,
        },
        SweepCaptureRow {
            id: "c2".to_string(),
            category: "performance".to_string(),
            path: Some("src/c.rs".to_string()),
            line: Some(7),
            symbol: None,
            proposed_severity: "blocking".to_string(),
            final_confidence: Some(50),
            source_finder: "core".to_string(),
            recorded_gate_decision: GateDecision::Persist,
        },
    ];
    let narrow = BandPair {
        persist_at: 70,
        blocking_at: 70,
    };
    let wide = BandPair {
        persist_at: 40,
        blocking_at: 40,
    };
    let s_narrow = score_band_pair(&cases, &captures, narrow);
    let s_wide = score_band_pair(&cases, &captures, wide);
    assert_eq!((s_narrow.tp, s_narrow.fp, s_narrow.fn_), (1, 0, 1));
    assert_eq!((s_wide.tp, s_wide.fp, s_wide.fn_), (2, 0, 0));
    // Deterministic: same persisted rows + pair, same score.
    let s_wide_again = score_band_pair(&cases, &captures, wide);
    assert_eq!(
        (s_wide_again.tp, s_wide_again.fp, s_wide_again.fn_),
        (s_wide.tp, s_wide.fp, s_wide.fn_)
    );

    // Persisted-shape round-trip: rows as CaptureRecord-shaped
    // JSON (cluster-row keys) rescore identically.
    let persisted_json = serde_json::json!([
        {"id": "c1", "category": "correctness", "path": "src/a.rs", "line": 10,
         "symbol": null, "proposed_severity": "warning", "final_confidence": 80,
         "source_finder": "core", "recorded_gate_decision": "persist"},
        {"id": "c2", "category": "performance", "path": "src/c.rs", "line": 7,
         "symbol": null, "proposed_severity": "blocking", "final_confidence": 50,
         "source_finder": "core", "recorded_gate_decision": "persist"},
    ]);
    let persisted: Vec<SweepCaptureRow> = persisted_json
        .as_array()
        .expect("rows array")
        .iter()
        .map(|r| SweepCaptureRow {
            id: r["id"].as_str().expect("id").to_string(),
            category: r["category"].as_str().expect("category").to_string(),
            path: r["path"].as_str().map(str::to_string),
            line: r["line"].as_i64(),
            symbol: r["symbol"].as_str().map(str::to_string),
            proposed_severity: r["proposed_severity"]
                .as_str()
                .expect("proposed_severity")
                .to_string(),
            final_confidence: r["final_confidence"].as_u64().map(|v| v as u8),
            source_finder: r["source_finder"]
                .as_str()
                .expect("source_finder")
                .to_string(),
            recorded_gate_decision: match r["recorded_gate_decision"]
                .as_str()
                .expect("recorded_gate_decision")
            {
                "persist" => GateDecision::Persist,
                "dropped" => GateDecision::Dropped,
                other => panic!("unknown recorded_gate_decision {other}"),
            },
        })
        .collect();
    let s_persisted = score_band_pair(&cases, &persisted, wide);
    assert_eq!(
        (s_persisted.tp, s_persisted.fp, s_persisted.fn_),
        (s_wide.tp, s_wide.fp, s_wide.fn_)
    );
}
