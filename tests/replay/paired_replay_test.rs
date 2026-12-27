//! Paired-replay gate harness (fixtures only — NO live replay
//! runs, NO API spend until Jake's explicit per-gate GO).
//!
//! Implements the prep design
//! `caduceus-paired-replay-harness-prep-2026-12-19.md`:
//! T1 corpus selector, T2 pair executor (fake over canned
//! captures), T3 metrics, T4 Tier-R shadow gate + leg-weight
//! stage exits + Tier-G emission. The B4 bootstrap/margin/
//! decision fns are copy-small mirrors of
//! `tests/replay/stats.rs` (sibling module shared with
//! `eval_harness_test.rs`, #740 box 2). Captures are handled as
//! `serde_json::Value` at the selector ingestion boundary
//! (schema-version gated); the metrics path parses typed
//! `CaptureRecord` (version gate retained, #740 box 2).

#[path = "../fixtures/mod.rs"]
mod fixtures;

#[allow(dead_code)]
#[path = "stats.rs"]
mod stats;

use stats::{median, tier_g_decision, TierGVerdict};

use caduceus::review::engine::capture::{CaptureRecord, CAPTURE_SCHEMA_VERSION};
use caduceus::review::{Severity, TokenUsage, Verification};

use fixtures::canonical_bytes;
use fixtures::sha256_hex;
use serde_json::{json, Value};
use std::collections::BTreeMap;

// ------------------------------------------------------------ price card

/// Per-mille leg weights from the price card (Tomas enforcemnt
/// design §1/§3). Fixture defaults = catalogue fallbacks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PriceCard {
    finder_read_milli: i64,
    finder_write_milli: i64,
    haiku_read_milli: i64,
    haiku_write_milli: i64,
}

impl PriceCard {
    fn catalogue() -> Self {
        Self {
            finder_read_milli: 20,
            finder_write_milli: 1000,
            haiku_read_milli: 100,
            haiku_write_milli: 1250,
        }
    }
    fn finder_weights(&self) -> (f64, f64) {
        (
            self.finder_read_milli as f64 / 1000.0,
            self.finder_write_milli as f64 / 1000.0,
        )
    }
    fn haiku_weights(&self) -> (f64, f64) {
        (
            self.haiku_read_milli as f64 / 1000.0,
            self.haiku_write_milli as f64 / 1000.0,
        )
    }
}

// ------------------------------------------------------------ usage estimator

/// Leg-weighted billed-equivalent for one usage row, Tomas
/// fallback ladder (keyed on reconciliation identity, never
/// `legs_complete`). Returns (weighted, blind).
fn weighted_tokens(u: &TokenUsage, w_read: f64, w_write: f64) -> (f64, bool) {
    let uncached = u.input_uncached.map(|v| v as f64);
    let read = u.cache_read.map(|v| v as f64);
    let write = u.cache_write.map(|v| v as f64);
    let prompt = u.prompt_tokens.map(|v| v as f64);
    let out = u.output_visible.unwrap_or(0) as f64;
    let reasoning = u.reasoning.unwrap_or(0) as f64;
    let completion = u.completion_tokens.unwrap_or(0) as f64;
    // Rung 1: all legs present and reconciled.
    if let (Some(unc), Some(rd), Some(wr), Some(pr)) = (uncached, read, write, prompt) {
        if unc + rd + wr == pr {
            return (unc + rd * w_read + wr * w_write + out + reasoning, false);
        }
    }
    // Rung 2: cache_read present, legs incomplete — unattributed
    // prompt at full weight.
    if let Some(rd) = read {
        let base = prompt.unwrap_or_else(|| uncached.unwrap_or(0.0) + rd + write.unwrap_or(0.0));
        return ((base - rd).max(0.0) + rd * w_read + completion, false);
    }
    // Rung 3: face-value total.
    if let Some(total) = u.total_tokens {
        return (total as f64, false);
    }
    // Rung 4: blind gateway.
    (0.0, true)
}

/// Face-value counted tokens for one usage row (headline).
fn counted_face(u: &TokenUsage) -> f64 {
    if let Some(t) = u.total_tokens {
        return t as f64;
    }
    u.prompt_tokens.unwrap_or(0) as f64 + u.completion_tokens.unwrap_or(0) as f64
}

/// Finder hit rate h = Σread / Σ(uncached+read+write) over
/// responses reporting all three legs. None when no coverage.
fn hit_rate(usages: &[Option<TokenUsage>]) -> (Option<f64>, usize, usize) {
    let (mut read_sum, mut denom, mut covered) = (0.0f64, 0.0f64, 0usize);
    for u in usages.iter().flatten() {
        if let (Some(rd), Some(unc), Some(wr)) = (u.cache_read, u.input_uncached, u.cache_write) {
            read_sum += rd as f64;
            denom += (unc + rd + wr) as f64;
            covered += 1;
        }
    }
    let h = if denom > 0.0 {
        Some(read_sum / denom)
    } else {
        None
    };
    (h, covered, usages.len())
}

// ------------------------------------------------------------ fixtures

fn usage(uncached: u64, read: u64, write: u64, out: u64, reasoning: u64) -> Option<TokenUsage> {
    let prompt = uncached + read + write;
    Some(TokenUsage {
        prompt_tokens: Some(prompt),
        completion_tokens: Some(out + reasoning),
        total_tokens: Some(prompt + out + reasoning),
        input_uncached: Some(uncached),
        cache_read: Some(read),
        cache_write: Some(write),
        output_visible: Some(out),
        reasoning: Some(reasoning),
        legs_complete: true,
        ..TokenUsage::default()
    })
}

fn cluster(
    category: &str,
    path: &str,
    line: i64,
    symbol: Option<&str>,
    severity: &str,
    verdict: Option<(&str, bool)>,
) -> Value {
    json!({
        "representative": {
            "finding_id": format!("{category}-{path}-{line}"),
            "source_finder": "core",
            "category": category,
            "title": "fixture finding",
            "path": path,
            "line": line,
            "symbol": symbol,
            "proposed_severity": severity,
            "effective_severity": severity,
            "finder_confidence": 90,
            "line_end": null,
            "evidence": [],
            "evidence_resolved": false,
            "union_n": 0,
            "verifier_error": null,
            "span_read": "not_attempted",
            "verify_attempts": 1,
            "verify_sends": 1,
            "verifier_model_reported": null,
            "verifier_effort": null,
            "gate_action": "persist",
            "gate_reason": "",
            "gate_secondary_reason": null,
            "gate_stratum": null,
            "persisted_severity": null,
            "persisted_confidence": null,
            "final_confidence": null,
            "verifier": verdict.map(|(v, agrees)| json!({
                "verdict": v,
                "confidence": 80,
                "rationale": "",
                "category_agrees": agrees,
            })),
        },
        "members": [],
        "static_tier": null,
        "representative_evidence_resolved": false,
        "evidence_union_n": 0,
    })
}

#[derive(Clone)]
struct CapSpec {
    version: u64,
    run_id: String,
    review_run_id: String,
    degraded: bool,
    bucket_wall: u64,
    finished_at: String,
    finder_usages: Vec<Option<TokenUsage>>,
    verifier_usages: Vec<Option<TokenUsage>>,
    clusters: Vec<Value>,
    lane_calls: Vec<u64>,
}

impl CapSpec {
    fn base(run_id: &str) -> Self {
        Self {
            version: u64::from(CAPTURE_SCHEMA_VERSION),
            run_id: run_id.to_string(),
            review_run_id: format!("{run_id}-claim"),
            degraded: false,
            bucket_wall: 3_100_000,
            finished_at: "2026-12-19T08:00:00Z".to_string(),
            finder_usages: vec![usage(1000, 9000, 0, 200, 50)],
            verifier_usages: vec![usage(500, 4000, 100, 100, 0)],
            clusters: vec![cluster(
                "correctness",
                "src/a.rs",
                10,
                None,
                "blocking",
                Some(("confirmed", true)),
            )],
            lane_calls: vec![40, 35, 30],
        }
    }
}

fn capture(spec: &CapSpec) -> Value {
    let lane_stats: Vec<Value> = spec
        .lane_calls
        .iter()
        .enumerate()
        .map(|(i, calls)| {
            let lane = ["correctness", "security", "performance"][i % 3];
            json!({
                "lane": lane,
                "rounds_run": 20,
                "executed_calls": calls,
                "stubbed_calls": 0,
                "break_reason": "clean",
                "first_repeat_round": null,
                "first_strike_round": null,
                "repeat_pairs_distinct": 0,
                "repeat_events_total": 0,
                "max_pair_occurrences": 0,
                "strikes_earned_total": 0,
                "stall_nudge_fired": false,
                "stall_nudge_outcome": "not_fired",
                "diet_excuses_taken": 0,
                "evidence_keys_distinct": 0,
                "paths_read_distinct": 0,
                "searches_with_hits_distinct": 0,
                "results_empty_or_error": 0,
                "results_truncated": 0,
                "token_nudge_50_fired": false,
                "token_nudge_80_fired": false,
                "pool_nudge_fired": false,
                "final_pass_ran": false,
                "final_pass_completion_tokens": null,
                "finder_tokens": 0,
            })
        })
        .collect();
    json!({
        "capture_schema_version": spec.version,
        "run_id": spec.run_id,
        "review_run_id": spec.review_run_id,
        "engine_version": "fixture-3",
        "rubric_version": 1,
        "gate_ran": true,
        "degraded": spec.degraded,
        "degraded_reason": if spec.degraded { json!("fixture-degraded") } else { Value::Null },
        "started_at": "2026-12-19T07:00:00Z",
        "finished_at": spec.finished_at,
        "finder_usage_responses": spec.finder_usages,
        "verifier_usage_responses": spec.verifier_usages,
        "clusters": spec.clusters,
        "finder_lane_loop_stats": lane_stats,
        "bucket_token_wall": spec.bucket_wall,
        "review_token_ceiling": 6_000_000u64,
        "suspect_decode_failures": 0,
        "truncated_clusters": {"count": 0, "reason": ""},
        "dropped": [],
        "finder_drops": [],
        "finder_lane_usage_responses": [],
        "lane_failures": [],
        "lane_skips": [],
        "pooled_finder_tokens": 0,
        "dominant_finder_lane": null,
        "synth_outcome": null,
        "synth_attempts": 0,
        "ceiling_pre_gate": false,
        "review_usd_ceiling_micro": 0,
        "pooled_judged_micro_usd": 0,
    })
}

#[derive(Clone, Debug)]
struct HistRow {
    pr: u64,
    head_sha: String,
    merge_base_sha: String,
    completed_at: String,
}

fn hist(pr: u64, head: &str) -> HistRow {
    HistRow {
        pr,
        head_sha: head.to_string(),
        merge_base_sha: format!("{head}-base"),
        completed_at: "2026-12-19T09:00:00Z".to_string(),
    }
}

// ------------------------------------------------------------ T1 selector

#[derive(Clone, Debug, PartialEq, Eq)]
struct SelectedPair {
    pair_id: String,
    pr: u64,
    head_sha: String,
    merge_base_sha: String,
    bucket: String,
    degraded_source: bool,
    capture_run_id: String,
    prep_hash: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Exclusion {
    run_id: String,
    reason: String,
}

#[derive(Clone, Debug)]
struct SelectionReport {
    pairs: Vec<SelectedPair>,
    excluded: Vec<Exclusion>,
    recount_at: String,
    strata_counts: BTreeMap<String, usize>,
}

fn bucket_label(wall: u64) -> &'static str {
    match wall {
        2_200_000 => "B0",
        3_100_000 => "B1",
        4_000_000 => "B2",
        5_300_000 => "B3",
        _ => "unknown",
    }
}

/// One admissible capture plus the history row its claim
/// joined to. Carrying the row (instead of re-looking it up
/// by head at dedupe time) keeps multi-claim heads honest.
#[derive(Clone)]
struct CandRow {
    finished_at: String,
    run_id: String,
    degraded: bool,
    bucket_wall: u64,
    history_row: HistRow,
}

fn select_pairs(
    captures: &[Value],
    history: &BTreeMap<String, HistRow>,
    mirror_ok: &dyn Fn(&str) -> bool,
    prep_for: &dyn Fn(&str) -> Value,
    target: usize,
    recount_at: &str,
) -> SelectionReport {
    let mut excluded: Vec<Exclusion> = Vec::new();
    // Admissible candidates keyed by (pr, head) for dedupe.
    let mut by_head: BTreeMap<(u64, String), Vec<CandRow>> = BTreeMap::new();
    for cap in captures {
        let run_id = cap
            .get("run_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let version = cap
            .get("capture_schema_version")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        if version != u64::from(CAPTURE_SCHEMA_VERSION) {
            excluded.push(Exclusion {
                run_id,
                reason: "schema!=current".to_string(),
            });
            continue;
        }
        let claim = cap
            .get("review_run_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        if claim.is_empty() {
            excluded.push(Exclusion {
                run_id,
                reason: "no-review-run-id".to_string(),
            });
            continue;
        }
        let Some(h) = history.get(claim) else {
            excluded.push(Exclusion {
                run_id,
                reason: "no-history".to_string(),
            });
            continue;
        };
        let finished = cap
            .get("finished_at")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let degraded = cap
            .get("degraded")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let wall = cap
            .get("bucket_token_wall")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        by_head
            .entry((h.pr, h.head_sha.clone()))
            .or_default()
            .push(CandRow {
                finished_at: finished,
                run_id,
                degraded,
                bucket_wall: wall,
                history_row: h.clone(),
            });
    }
    // Dedupe: latest finished_at <= completed_at per head
    // (GT1 capture-group rule); all-after rows exclude.
    let mut candidates: Vec<CandRow> = Vec::new();
    for ((_, _head), mut rows) in by_head {
        rows.sort_by(|a, b| {
            a.finished_at
                .cmp(&b.finished_at)
                .then_with(|| a.run_id.cmp(&b.run_id))
        });
        // Latest revision finished at/under its own claim's
        // completion time wins the group (GT1 rule).
        let chosen = rows
            .iter()
            .rev()
            .find(|r| r.finished_at <= r.history_row.completed_at);
        match chosen {
            Some(row) => {
                candidates.push(row.clone());
                for other in &rows {
                    if other.run_id != row.run_id {
                        // Post-claim rows finished after their own
                        // claim's completion — not superseded by
                        // the chosen (earlier) capture; label them
                        // distinctly so audit readouts stay honest.
                        let reason = if other.finished_at > other.history_row.completed_at {
                            "capture-after-claim"
                        } else {
                            "superseded-by-later-capture"
                        };
                        excluded.push(Exclusion {
                            run_id: other.run_id.clone(),
                            reason: reason.to_string(),
                        });
                    }
                }
            }
            None => {
                for row in &rows {
                    excluded.push(Exclusion {
                        run_id: row.run_id.clone(),
                        reason: "no-capture-before-completion".to_string(),
                    });
                }
            }
        }
    }
    candidates.sort_by(|a, b| {
        a.finished_at
            .cmp(&b.finished_at)
            .then_with(|| a.run_id.cmp(&b.run_id))
    });
    // Mirror availability is a counted exclusion lane.
    let mut available: Vec<CandRow> = Vec::new();
    for cand in candidates {
        if mirror_ok(&cand.history_row.head_sha) {
            available.push(cand);
        } else {
            excluded.push(Exclusion {
                run_id: cand.run_id.clone(),
                reason: "mirror-unavailable".to_string(),
            });
        }
    }
    // Stratified fill: floor pass (<=6/bucket), then round-robin.
    let mut by_bucket: BTreeMap<String, Vec<CandRow>> = BTreeMap::new();
    for cand in available {
        by_bucket
            .entry(bucket_label(cand.bucket_wall).to_string())
            .or_default()
            .push(cand);
    }
    let mut selected_idx: Vec<(usize, usize)> = Vec::new(); // (bucket_pos, row_pos)
    let bucket_names: Vec<String> = by_bucket.keys().cloned().collect();
    for (bp, name) in bucket_names.iter().enumerate() {
        // Target is a hard cap across the whole selection:
        // floors alone must never overshoot it.
        let remaining = target.saturating_sub(selected_idx.len());
        let take = by_bucket[name].len().min(6).min(remaining);
        for rp in 0..take {
            selected_idx.push((bp, rp));
        }
    }
    let mut cursor = 0usize;
    while selected_idx.len() < target {
        let mut progressed = false;
        for (bp, name) in bucket_names.iter().enumerate() {
            if selected_idx.len() >= target {
                break;
            }
            let next = by_bucket[name]
                .iter()
                .enumerate()
                .position(|(rp, _)| rp >= cursor && !selected_idx.contains(&(bp, rp)));
            if let Some(rp) = next {
                selected_idx.push((bp, rp));
                progressed = true;
            }
        }
        cursor += 1;
        if !progressed {
            break;
        }
    }
    // Degraded inclusion: if none selected but available, swap
    // in the earliest degraded unselected.
    let any_degraded = selected_idx
        .iter()
        .any(|&(bp, rp)| by_bucket[&bucket_names[bp]][rp].degraded);
    if !any_degraded {
        'outer: for (bp, name) in bucket_names.iter().enumerate() {
            for (rp, cand) in by_bucket[name].iter().enumerate() {
                if cand.degraded && !selected_idx.contains(&(bp, rp)) {
                    if let Some(last) = selected_idx.last_mut() {
                        *last = (bp, rp);
                    }
                    break 'outer;
                }
            }
        }
    }
    selected_idx.sort_by_key(|&(bp, rp)| {
        let cand = &by_bucket[&bucket_names[bp]][rp];
        (cand.finished_at.clone(), cand.run_id.clone())
    });
    let mut pairs: Vec<SelectedPair> = Vec::new();
    let mut strata_counts: BTreeMap<String, usize> = BTreeMap::new();
    for (i, &(bp, rp)) in selected_idx.iter().enumerate() {
        let cand = &by_bucket[&bucket_names[bp]][rp];
        let h = &cand.history_row;
        let prep = prep_for(&h.head_sha);
        let prep_bytes = canonical_bytes(&prep).expect("fixture prep canonical");
        *strata_counts
            .entry(bucket_label(cand.bucket_wall).to_string())
            .or_default() += 1;
        pairs.push(SelectedPair {
            pair_id: format!("pair-{i:02}-pr{}", h.pr),
            pr: h.pr,
            head_sha: h.head_sha.clone(),
            merge_base_sha: h.merge_base_sha.clone(),
            bucket: bucket_label(cand.bucket_wall).to_string(),
            degraded_source: cand.degraded,
            capture_run_id: cand.run_id.clone(),
            prep_hash: sha256_hex(&prep_bytes),
        });
    }
    SelectionReport {
        pairs,
        excluded,
        recount_at: recount_at.to_string(),
        strata_counts,
    }
}

// ------------------------------------------------------------ T2 executor

#[derive(Clone, Debug)]
enum ArmOutcome {
    Complete(Value),
    Degraded { reason: String, capture: Value },
    Error { message: String },
}

impl ArmOutcome {
    fn capture(&self) -> Option<&Value> {
        match self {
            ArmOutcome::Complete(c) | ArmOutcome::Degraded { capture: c, .. } => Some(c),
            ArmOutcome::Error { .. } => None,
        }
    }
    fn is_complete(&self) -> bool {
        matches!(self, ArmOutcome::Complete(_))
    }
    fn is_degraded(&self) -> bool {
        matches!(self, ArmOutcome::Degraded { .. })
    }
}

/// Pair execution seam. Production executor (build_prep +
/// run_engine, temperature pinned) lands behind Jake's
/// per-gate GO; fixtures drive this fake.
trait ReplayExecutor {
    fn run(&self, pair: &SelectedPair, arm: &str, prep_hash: &str) -> ArmOutcome;
}

struct FakeReplayExecutor {
    outcomes: BTreeMap<(String, String), ArmOutcome>,
    calls: std::cell::RefCell<Vec<(String, String, String)>>,
}

impl FakeReplayExecutor {
    fn new(outcomes: BTreeMap<(String, String), ArmOutcome>) -> Self {
        Self {
            outcomes,
            calls: std::cell::RefCell::new(Vec::new()),
        }
    }
    fn calls(&self) -> Vec<(String, String, String)> {
        self.calls.borrow().clone()
    }
}

impl ReplayExecutor for FakeReplayExecutor {
    fn run(&self, pair: &SelectedPair, arm: &str, prep_hash: &str) -> ArmOutcome {
        self.calls.borrow_mut().push((
            pair.pair_id.clone(),
            arm.to_string(),
            prep_hash.to_string(),
        ));
        self.outcomes
            .get(&(pair.pair_id.clone(), arm.to_string()))
            .cloned()
            .unwrap_or(ArmOutcome::Error {
                message: format!("no fixture outcome for {} arm {arm}", pair.pair_id),
            })
    }
}

#[derive(Clone, Debug)]
struct PairRun {
    pair_id: String,
    prep_hash: String,
    a: ArmOutcome,
    b: ArmOutcome,
}

fn run_pair(exec: &dyn ReplayExecutor, pair: &SelectedPair) -> PairRun {
    // Identical prep bytes for both arms by construction: the
    // hash computed once at selection is passed verbatim.
    let a = exec.run(pair, "A", &pair.prep_hash);
    let b = exec.run(pair, "B", &pair.prep_hash);
    PairRun {
        pair_id: pair.pair_id.clone(),
        prep_hash: pair.prep_hash.clone(),
        a,
        b,
    }
}

fn run_pair_aa(exec: &dyn ReplayExecutor, pair: &SelectedPair) -> PairRun {
    let a = exec.run(pair, "A", &pair.prep_hash);
    let b = exec.run(pair, "A2", &pair.prep_hash);
    PairRun {
        pair_id: pair.pair_id.clone(),
        prep_hash: pair.prep_hash.clone(),
        a,
        b,
    }
}

// ------------------------------------------------------------ T3 metrics

#[derive(Clone, Debug, PartialEq, Eq)]
struct FindingId {
    category: String,
    path: String,
    line: Option<i64>,
    symbol: Option<String>,
    severity: String,
    verdict: Option<String>,
    category_agrees: Option<bool>,
}

fn findings_of(capture: &CaptureRecord) -> Vec<FindingId> {
    capture
        .clusters
        .iter()
        .map(|c| {
            let rep = &c.representative;
            FindingId {
                category: rep.category.clone(),
                path: rep.path.clone().unwrap_or_default(),
                line: rep.line.map(i64::from),
                symbol: rep.symbol.clone(),
                severity: match rep.effective_severity {
                    Severity::Blocking => "blocking",
                    Severity::Warning => "warning",
                    Severity::Suggestion => "suggestion",
                }
                .to_string(),
                verdict: rep
                    .verifier
                    .as_ref()
                    .map(|v| match v.verdict {
                        Verification::Confirmed => "confirmed",
                        Verification::Refuted => "refuted",
                        Verification::Uncertain => "uncertain",
                    })
                    .map(str::to_string),
                category_agrees: rep.verifier.as_ref().map(|v| v.category_agrees),
            }
        })
        .collect()
}

/// Typed capture parse at the metrics boundary (box 2):
/// schema-version gated (exact current version), then strict
/// typed parse. The selector path deliberately stays on
/// schema-gated `Value` (file ingestion); metrics consume
/// only typed records.
fn parse_capture_typed(v: &Value) -> Option<CaptureRecord> {
    let version = v.get("capture_schema_version").and_then(Value::as_u64)?;
    if version != u64::from(CAPTURE_SCHEMA_VERSION) {
        return None;
    }
    Some(
        serde_json::from_value(v.clone())
            .unwrap_or_else(|e| panic!("typed capture parse failed (schema v{version}): {e}")),
    )
}

fn findings_match(a: &FindingId, b: &FindingId) -> bool {
    if a.category != b.category || a.path != b.path {
        return false;
    }
    if a.symbol.is_some() && a.symbol == b.symbol {
        return true;
    }
    match (a.line, b.line) {
        (Some(x), Some(y)) => (x - y).abs() <= 5,
        (None, None) => true,
        _ => false,
    }
}

#[derive(Clone, Debug)]
struct ArmMetrics {
    counted: f64,
    billed: f64,
    blind_responses: usize,
    h: Option<f64>,
    h_coverage: (usize, usize),
    h_read_sum: f64,
    h_denom_sum: f64,
    rounds: u64,
    tool_calls: u64,
    degraded: bool,
    findings: Vec<FindingId>,
}

fn arm_metrics(outcome: &ArmOutcome, card: &PriceCard) -> Option<ArmMetrics> {
    let capture = parse_capture_typed(outcome.capture()?)?;
    let (fwr, fww) = card.finder_weights();
    let (hwr, hww) = card.haiku_weights();
    let mut counted = 0.0;
    let mut billed = 0.0;
    let mut blind = 0usize;
    for u in capture.finder_usage_responses.iter().flatten() {
        counted += counted_face(u);
        let (w, b) = weighted_tokens(u, fwr, fww);
        billed += w;
        blind += usize::from(b);
    }
    for u in capture.verifier_usage_responses.iter().flatten() {
        counted += counted_face(u);
        let (w, b) = weighted_tokens(u, hwr, hww);
        billed += w;
        blind += usize::from(b);
    }
    let finder_typed: Vec<Option<TokenUsage>> = capture.finder_usage_responses.clone();
    let (h, covered, total) = hit_rate(&finder_typed);
    let (mut h_read_sum, mut h_denom_sum) = (0.0f64, 0.0f64);
    for u in capture.finder_usage_responses.iter().flatten() {
        if let (Some(rd), Some(unc), Some(wr)) = (u.cache_read, u.input_uncached, u.cache_write) {
            h_read_sum += rd as f64;
            h_denom_sum += (unc + rd + wr) as f64;
        }
    }
    let mut rounds = 0u64;
    let mut tool_calls = 0u64;
    for st in &capture.finder_lane_loop_stats {
        rounds += u64::from(st.rounds_run);
        tool_calls += u64::from(st.executed_calls);
    }
    Some(ArmMetrics {
        counted,
        billed,
        blind_responses: blind,
        h,
        h_coverage: (covered, total),
        h_read_sum,
        h_denom_sum,
        rounds,
        tool_calls,
        degraded: outcome.is_degraded() || capture.degraded,
        findings: findings_of(&capture),
    })
}

#[derive(Clone, Debug)]
struct PairMetrics {
    pair_id: String,
    bucket: String,
    a: Option<ArmMetrics>,
    b: Option<ArmMetrics>,
    both: usize,
    only_a: Vec<FindingId>,
    only_b: Vec<FindingId>,
    lost_blocking: usize,
    agree: usize,
    disagree: usize,
}

fn pair_metrics(pair: &SelectedPair, run: &PairRun, card: &PriceCard) -> PairMetrics {
    let a = arm_metrics(&run.a, card);
    let b = arm_metrics(&run.b, card);
    let (mut both, mut only_a, mut only_b) = (0usize, Vec::new(), Vec::new());
    let (mut agree, mut disagree) = (0usize, 0usize);
    if let (Some(am), Some(bm)) = (&a, &b) {
        let mut used = vec![false; bm.findings.len()];
        for fa in &am.findings {
            let mut hit: Option<usize> = None;
            for (i, fb) in bm.findings.iter().enumerate() {
                if !used[i] && findings_match(fa, fb) {
                    hit = Some(i);
                    break;
                }
            }
            match hit {
                Some(i) => {
                    used[i] = true;
                    both += 1;
                    let fb = &bm.findings[i];
                    if let (Some(va), Some(vb)) = (&fa.verdict, &fb.verdict) {
                        if va == vb {
                            agree += 1;
                        } else {
                            disagree += 1;
                        }
                    }
                }
                None => only_a.push(fa.clone()),
            }
        }
        for (i, fb) in bm.findings.iter().enumerate() {
            if !used[i] {
                only_b.push(fb.clone());
            }
        }
    }
    let lost_blocking = only_a.iter().filter(|f| f.severity == "blocking").count();
    PairMetrics {
        pair_id: pair.pair_id.clone(),
        bucket: pair.bucket.clone(),
        a,
        b,
        both,
        only_a,
        only_b,
        lost_blocking,
        agree,
        disagree,
    }
}

// ------------------------------------------------------------ aggregates

#[derive(Clone, Debug)]
struct Aggregates {
    pairs_total: usize,
    pairs_complete: usize,
    arm_b_runs: usize,
    counted_saving_pct: Option<f64>,
    billed_saving_pct: Option<f64>,
    lost_blocking: usize,
    baseline_blocking: usize,
    agree: usize,
    disagree: usize,
    category_disagree_b: usize,
    verifier_rows_b: usize,
    degraded_rate_a: f64,
    degraded_rate_b: f64,
    h_a: Option<f64>,
    h_b: Option<f64>,
    h_a_pooled: Option<f64>,
    h_b_pooled: Option<f64>,
    h_by_bucket: BTreeMap<String, (Option<f64>, Option<f64>)>,
    lane_collapse: bool,
    billed_delta_ci: (f64, f64),
}

fn aggregates(pairs: &[PairMetrics], seed: u64) -> Aggregates {
    let complete: Vec<&PairMetrics> = pairs
        .iter()
        .filter(|p| {
            p.a.as_ref().is_some_and(|a| !a.degraded) && p.b.as_ref().is_some_and(|b| !b.degraded)
        })
        .collect();
    let saving = |get: &dyn Fn(&ArmMetrics) -> f64| -> Option<f64> {
        let ma: Vec<f64> = complete
            .iter()
            .filter_map(|p| p.a.as_ref().map(get))
            .collect();
        let mb: Vec<f64> = complete
            .iter()
            .filter_map(|p| p.b.as_ref().map(get))
            .collect();
        match (median(&ma), median(&mb)) {
            (Some(a), Some(b)) if a > 0.0 => Some((a - b) / a * 100.0),
            _ => None,
        }
    };
    // Lost-blocking ratio pair set = complete pairs only, so
    // numerator and denominator cover the same pairs: an
    // Error (or degraded) B arm must not inflate the baseline
    // it can never lose against.
    let lost: usize = complete.iter().map(|p| p.lost_blocking).sum();
    let baseline_blocking: usize = complete
        .iter()
        .filter_map(|p| p.a.as_ref())
        .map(|a| {
            a.findings
                .iter()
                .filter(|f| f.severity == "blocking")
                .count()
        })
        .sum();
    let (mut agree, mut disagree, mut rows_b) = (0usize, 0usize, 0usize);
    let category_disagree_b: usize = complete
        .iter()
        .filter_map(|p| p.b.as_ref())
        .flat_map(|b| b.findings.iter())
        .filter(|f| f.category_agrees == Some(false))
        .count();
    for p in pairs {
        agree += p.agree;
        disagree += p.disagree;
        if let Some(b) = &p.b {
            rows_b += b.findings.iter().filter(|f| f.verdict.is_some()).count();
        }
    }
    let degraded = |idx: u8| -> f64 {
        let (mut n, mut d) = (0usize, 0usize);
        for p in pairs {
            let m = if idx == 0 { &p.a } else { &p.b };
            if let Some(m) = m {
                n += 1;
                d += usize::from(m.degraded);
            }
        }
        if n == 0 {
            0.0
        } else {
            d as f64 / n as f64
        }
    };
    let h_of = |which: u8| -> Option<f64> {
        let vals: Vec<f64> = pairs
            .iter()
            .filter_map(|p| {
                let m = if which == 0 { &p.a } else { &p.b };
                m.as_ref().and_then(|m| m.h)
            })
            .collect();
        median(&vals)
    };
    // Pooled h (token-weighted over the same pair set as the
    // median h_of above): Jake-directed gate statistic (#740
    // box 2) — the stage-factor identity is token-weighted,
    // so the gate reads pooled; median stays as side-readout.
    let pooled_of = |which: u8| -> Option<f64> {
        let (mut read, mut denom) = (0.0f64, 0.0f64);
        for p in pairs {
            let m = if which == 0 { &p.a } else { &p.b };
            if let Some(m) = m {
                read += m.h_read_sum;
                denom += m.h_denom_sum;
            }
        }
        if denom > 0.0 {
            Some(read / denom)
        } else {
            None
        }
    };
    let mut bucket_sums: BTreeMap<String, (f64, f64, f64, f64)> = BTreeMap::new();
    for p in pairs {
        let e = bucket_sums.entry(p.bucket.clone()).or_default();
        if let Some(m) = &p.a {
            e.0 += m.h_read_sum;
            e.1 += m.h_denom_sum;
        }
        if let Some(m) = &p.b {
            e.2 += m.h_read_sum;
            e.3 += m.h_denom_sum;
        }
    }
    let h_by_bucket: BTreeMap<String, (Option<f64>, Option<f64>)> = bucket_sums
        .into_iter()
        .map(|(bucket, (ar, ad, br, bd))| {
            (
                bucket,
                (
                    if ad > 0.0 { Some(ar / ad) } else { None },
                    if bd > 0.0 { Some(br / bd) } else { None },
                ),
            )
        })
        .collect();
    // Lane collapse: a category with >=3 lost blockings and
    // zero gained blockings.
    let mut per_cat: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    for p in complete.iter() {
        for f in p.only_a.iter().filter(|f| f.severity == "blocking") {
            per_cat.entry(f.category.as_str()).or_default().0 += 1;
        }
        for f in p.only_b.iter().filter(|f| f.severity == "blocking") {
            per_cat.entry(f.category.as_str()).or_default().1 += 1;
        }
    }
    let lane_collapse = per_cat
        .values()
        .any(|&(lost_c, gained_c)| lost_c >= 3 && gained_c == 0);
    // PR-cluster bootstrap over per-pair billed deltas
    // (mirror of B4 paired_cluster_bootstrap, f64 deltas).
    let clusters: Vec<(String, Vec<f64>)> = pairs
        .iter()
        .filter_map(|p| match (&p.a, &p.b) {
            (Some(a), Some(b)) => Some((p.pair_id.clone(), vec![a.billed - b.billed])),
            _ => None,
        })
        .collect();
    Aggregates {
        pairs_total: pairs.len(),
        pairs_complete: complete.len(),
        arm_b_runs: pairs.iter().filter(|p| p.b.is_some()).count(),
        counted_saving_pct: saving(&|m: &ArmMetrics| m.counted),
        billed_saving_pct: saving(&|m: &ArmMetrics| m.billed),
        lost_blocking: lost,
        baseline_blocking,
        agree,
        disagree,
        category_disagree_b,
        verifier_rows_b: rows_b,
        degraded_rate_a: degraded(0),
        degraded_rate_b: degraded(1),
        h_a: h_of(0),
        h_b: h_of(1),
        h_a_pooled: pooled_of(0),
        h_b_pooled: pooled_of(1),
        h_by_bucket,
        lane_collapse,
        billed_delta_ci: paired_delta_bootstrap(&clusters, 2000, seed),
    }
}

// SplitMix64 + cluster bootstrap: copy-small mirror of the B4
// machinery in eval_harness_test.rs (f64 deltas here vs bool
// hit-pairs there); PRNG shared via `stats` (#740 box 2).
fn paired_delta_bootstrap(
    clusters: &[(String, Vec<f64>)],
    iterations: usize,
    seed: u64,
) -> (f64, f64) {
    if clusters.is_empty() || iterations == 0 {
        return (f64::NEG_INFINITY, f64::INFINITY);
    }
    let mut rng = stats::SplitMix64(seed);
    let mut means: Vec<f64> = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let (mut sum, mut n) = (0.0f64, 0usize);
        for _ in 0..clusters.len() {
            let idx = (rng.next_u64() % clusters.len() as u64) as usize;
            for v in &clusters[idx].1 {
                sum += v;
                n += 1;
            }
        }
        if n > 0 {
            means.push(sum / n as f64);
        }
    }
    if means.is_empty() {
        return (f64::NEG_INFINITY, f64::INFINITY);
    }
    means.sort_by(|x, y| x.partial_cmp(y).expect("finite"));
    stats::percentile_bounds(&means)
}

// ------------------------------------------------------------ T4 gates

/// B4 adoption rule (no carve-out arm here): adopt iff both
/// lower bounds > -M(N) and saving proven; reject iff recall
/// upper bound < 0; else no-decision. N=0 never adopts.
#[derive(Clone, Copy, Debug)]
struct StageSpec {
    stage: &'static str,
    cushion_milli: u64,
    read_weight: f64,
    claim_saving_pct: f64,
    claim_on_counted: bool,
    is_legweight: bool,
}

impl StageSpec {
    fn s1() -> Self {
        Self {
            stage: "S1",
            cushion_milli: 480,
            read_weight: 0.5,
            claim_saving_pct: 42.0,
            claim_on_counted: true,
            is_legweight: true,
        }
    }
    fn s2() -> Self {
        Self {
            stage: "S2",
            cushion_milli: 230,
            read_weight: 0.25,
            claim_saving_pct: 63.0,
            claim_on_counted: true,
            is_legweight: true,
        }
    }
    fn s3() -> Self {
        Self {
            stage: "S3",
            cushion_milli: 0,
            read_weight: 0.02,
            claim_saving_pct: 82.0,
            claim_on_counted: true,
            is_legweight: true,
        }
    }
    fn sent_trim(claim_billed_pct: f64) -> Self {
        Self {
            stage: "sent-trim",
            cushion_milli: 0,
            read_weight: 0.02,
            claim_saving_pct: claim_billed_pct,
            claim_on_counted: false,
            is_legweight: false,
        }
    }
}

const H_REF: f64 = 0.841;

#[derive(Clone, Debug)]
struct Criterion {
    name: &'static str,
    pass: bool,
    detail: String,
}

#[derive(Clone, Debug)]
struct GateReport {
    stage: String,
    cushion_milli: u64,
    criteria: Vec<Criterion>,
    tier_r_pass: bool,
    h_a: Option<f64>,
    h_b: Option<f64>,
    h_a_pooled: Option<f64>,
    h_b_pooled: Option<f64>,
    category_disagree_b: usize,
    headroom_multiple: Option<f64>,
    counted_saving_pct: Option<f64>,
    degraded_delta_pt: f64,
}

fn fmt_opt(v: Option<f64>, prec: usize) -> String {
    match v {
        Some(x) => format!("{x:.prec$}"),
        None => "n/a".to_string(),
    }
}

fn evaluate_tier_r(
    agg: &Aggregates,
    stage: &StageSpec,
    payback_ok: bool,
    aa_discordance: Option<f64>,
) -> GateReport {
    let mut criteria: Vec<Criterion> = Vec::new();
    let measured = if stage.claim_on_counted {
        agg.counted_saving_pct
    } else {
        agg.billed_saving_pct
    };
    let saving_ok = measured.is_some_and(|m| m >= 0.8 * stage.claim_saving_pct);
    criteria.push(Criterion {
        name: "saving>=80%ofclaim",
        pass: saving_ok,
        detail: format!(
            "measured {} {:.1}% vs claim {:.0}% on {}",
            if stage.claim_on_counted {
                "counted"
            } else {
                "billed"
            },
            measured.unwrap_or(f64::NAN),
            stage.claim_saving_pct,
            if stage.claim_on_counted {
                "counted"
            } else {
                "billed"
            }
        ),
    });
    let lost_frac = if agg.baseline_blocking == 0 {
        0.0
    } else {
        agg.lost_blocking as f64 / agg.baseline_blocking as f64
    };
    criteria.push(Criterion {
        name: "lost-blockings<=5%",
        pass: lost_frac <= 0.05,
        detail: format!(
            "lost {} of {} baseline blockings ({:.1}%)",
            agg.lost_blocking,
            agg.baseline_blocking,
            lost_frac * 100.0
        ),
    });
    let agree_total = agg.agree + agg.disagree;
    let agree_rate = if agree_total == 0 {
        0.0
    } else {
        agg.agree as f64 / agree_total as f64
    };
    let rows_ok = agg.verifier_rows_b >= 100;
    criteria.push(Criterion {
        name: "verifier-agreement",
        pass: rows_ok && agree_rate >= 0.90,
        detail: if rows_ok {
            format!(
                "concordance {:.1}% over {} rows",
                agree_rate * 100.0,
                agg.verifier_rows_b
            )
        } else {
            format!("insufficient verifier rows: {} < 100", agg.verifier_rows_b)
        },
    });
    if let Some(d_aa) = aa_discordance {
        // Direct division, not 1.0 - agree_rate: cancellation
        // puts 1.0 - 0.95 a hair above the 0.05 literal.
        let cand_disc = if agree_total == 0 {
            0.0
        } else {
            agg.disagree as f64 / agree_total as f64
        };
        criteria.push(Criterion {
            name: "aa-floor",
            pass: cand_disc > d_aa,
            detail: format!(
                "candidate discordance {:.3} vs A/A floor {:.3}",
                cand_disc, d_aa
            ),
        });
    }
    let degraded_delta = (agg.degraded_rate_b - agg.degraded_rate_a) * 100.0;
    criteria.push(Criterion {
        name: "degraded-delta<=+5pt",
        pass: degraded_delta <= 5.0,
        detail: format!(
            "degraded A {:.1}% B {:.1}% delta {:+.1}pt",
            agg.degraded_rate_a * 100.0,
            agg.degraded_rate_b * 100.0,
            degraded_delta
        ),
    });
    criteria.push(Criterion {
        name: "no-lane-collapse",
        pass: !agg.lane_collapse,
        detail: if agg.lane_collapse {
            "a category lost >=3 blockings with zero gained".to_string()
        } else {
            "no category collapse signature".to_string()
        },
    });
    criteria.push(Criterion {
        name: "payback",
        pass: payback_ok,
        detail: format!("payback_ok={payback_ok} (ledger-owned)"),
    });
    if stage.is_legweight {
        let h_ok =
            agg.h_b_pooled.is_some_and(|h| (h - H_REF).abs() <= 0.05) && agg.arm_b_runs >= 30;
        criteria.push(Criterion {
            name: "h-stability",
            pass: h_ok,
            detail: format!(
                "h_B pooled={} median={} (h_ref={H_REF}, band ±5pt) over {} arm runs",
                fmt_opt(agg.h_b_pooled, 3),
                fmt_opt(agg.h_b, 3),
                agg.arm_b_runs
            ),
        });
    }
    let headroom = agg.h_b_pooled.map(|h| {
        let k = stage.read_weight;
        ((1.0 - H_REF) + k * H_REF) / ((1.0 - h) + k * h)
    });
    let tier_r_pass = criteria.iter().all(|c| c.pass);
    GateReport {
        stage: stage.stage.to_string(),
        cushion_milli: stage.cushion_milli,
        criteria,
        tier_r_pass,
        h_a: agg.h_a,
        h_b: agg.h_b,
        h_a_pooled: agg.h_a_pooled,
        h_b_pooled: agg.h_b_pooled,
        category_disagree_b: agg.category_disagree_b,
        headroom_multiple: headroom,
        counted_saving_pct: agg.counted_saving_pct,
        degraded_delta_pt: degraded_delta,
    }
}

/// Tomas stage exits on top of a Tier-R report.
fn stage_exit(
    from_stage: &str,
    report: &GateReport,
    gold_n: usize,
    price_card_reverified: bool,
) -> (bool, Vec<String>) {
    let mut unmet: Vec<String> = Vec::new();
    if !report.tier_r_pass {
        unmet.push("tier-r failed".to_string());
    }
    match from_stage {
        "S1" => {}
        "S2" => {
            if gold_n < 25 {
                unmet.push(format!("golds N={gold_n} < 25 required for price stage"));
            }
            if !price_card_reverified {
                unmet.push("price card not re-verified".to_string());
            }
        }
        "S3" => unmet.push("terminal stage S3: no further stage exit".to_string()),
        other => unmet.push(format!("unknown stage {other}")),
    }
    (unmet.is_empty(), unmet)
}

fn render_readout(report: &GateReport, card: &PriceCard, recount_at: &str) -> String {
    let mut lines = vec![
        format!(
            "h finder: A={} B={} (h_ref={H_REF:.3}, band ±5pt)",
            fmt_opt(report.h_a_pooled, 3),
            fmt_opt(report.h_b_pooled, 3)
        ),
        format!(
            "h finder median (side-readout): A={} B={}",
            fmt_opt(report.h_a, 3),
            fmt_opt(report.h_b, 3)
        ),
        format!("category disagreements (B): {}", report.category_disagree_b),
        format!(
            "implied headroom multiple @h_B: x{}",
            fmt_opt(report.headroom_multiple, 2)
        ),
        format!(
            "stage {} cushion {}milli counted-saving {}% degraded-delta {:+.1}pt",
            report.stage,
            report.cushion_milli,
            fmt_opt(report.counted_saving_pct, 1),
            report.degraded_delta_pt
        ),
        format!(
            "price card per-mille: finder read {} write {}, haiku read {} write {}",
            card.finder_read_milli,
            card.finder_write_milli,
            card.haiku_read_milli,
            card.haiku_write_milli
        ),
    ];
    for c in &report.criteria {
        lines.push(format!(
            "[{}] {}: {}",
            if c.pass { "PASS" } else { "FAIL" },
            c.name,
            c.detail
        ));
    }
    lines.push(format!(
        "verdict: {} (replay-native Tier-R; Tier-G separate)",
        if report.tier_r_pass { "PASS" } else { "FAIL" }
    ));
    lines.push(format!("recount: {recount_at}"));
    lines.join("\n")
}

// ------------------------------------------------------------ tests: T1

fn cap_with(run_id: &str, claim: &str, bucket_wall: u64, finished: &str) -> Value {
    let mut spec = CapSpec::base(run_id);
    spec.review_run_id = claim.to_string();
    spec.bucket_wall = bucket_wall;
    spec.finished_at = finished.to_string();
    capture(&spec)
}

fn prep_fixture(head: &str) -> Value {
    json!({
        "schema_version": 1,
        "target": {"head_sha": head},
        "changed_files": [{"path": "src/a.rs", "diff": "@@ -1 +1 @@\n+x\n"}],
    })
}

#[test]
fn selector_filters_dedupe_and_mirror() {
    let mut history: BTreeMap<String, HistRow> = BTreeMap::new();
    history.insert("c-good".to_string(), hist(1, "head-good"));
    history.insert("c-mirror".to_string(), hist(2, "head-mirror"));
    history.insert("c-early".to_string(), hist(3, "head-dupe"));
    history.insert("c-late".to_string(), hist(3, "head-dupe"));
    let mut old = CapSpec::base("r-old");
    old.version = 0;
    let mut no_claim = CapSpec::base("r-noclaim");
    no_claim.review_run_id = String::new();
    let captures = vec![
        capture(&old),
        capture(&no_claim),
        cap_with("r-nohist", "c-unknown", 3_100_000, "2026-12-19T08:00:00Z"),
        cap_with("r-mirror", "c-mirror", 3_100_000, "2026-12-19T08:00:00Z"),
        cap_with("r-early", "c-early", 3_100_000, "2026-12-19T08:30:00Z"),
        cap_with("r-after", "c-early", 3_100_000, "2026-12-19T09:30:00Z"),
        cap_with("r-late", "c-late", 3_100_000, "2026-12-19T08:45:00Z"),
        cap_with("r-good", "c-good", 2_200_000, "2026-12-19T08:00:00Z"),
    ];
    let report = select_pairs(
        &captures,
        &history,
        &|head: &str| head != "head-mirror",
        &|head: &str| prep_fixture(head),
        10,
        "2026-12-19T10:00:00Z",
    );
    let reasons: Vec<&str> = report.excluded.iter().map(|e| e.reason.as_str()).collect();
    assert!(reasons.contains(&"schema!=current"), "{reasons:?}");
    assert!(reasons.contains(&"no-review-run-id"), "{reasons:?}");
    assert!(reasons.contains(&"no-history"), "{reasons:?}");
    assert!(reasons.contains(&"mirror-unavailable"), "{reasons:?}");
    // Dedupe exclusions: the earlier same-head capture is
    // superseded by the chosen later one; the post-claim
    // capture (finished after the 09:00 completion) is
    // labelled distinctly, never as superseded.
    let excluded_run = |reason: &str| -> Vec<&str> {
        report
            .excluded
            .iter()
            .filter(|e| e.reason == reason)
            .map(|e| e.run_id.as_str())
            .collect()
    };
    assert_eq!(excluded_run("superseded-by-later-capture"), vec!["r-early"]);
    assert_eq!(excluded_run("capture-after-claim"), vec!["r-after"]);
    // Dedupe kept the latest capture at/under completion (08:45
    // is <= 09:00 completed_at) for head-dupe; good selected.
    let runs: Vec<&str> = report
        .pairs
        .iter()
        .map(|p| p.capture_run_id.as_str())
        .collect();
    assert!(runs.contains(&"r-late"), "{runs:?}");
    assert!(!runs.contains(&"r-early"), "{runs:?}");
    assert!(runs.contains(&"r-good"), "{runs:?}");
    assert_eq!(report.recount_at, "2026-12-19T10:00:00Z");
}

#[test]
fn selector_stratified_deterministic() {
    let mut history: BTreeMap<String, HistRow> = BTreeMap::new();
    let mut captures = Vec::new();
    let walls = [2_200_000u64, 3_100_000, 4_000_000];
    for i in 0..36u64 {
        let run = format!("r-{i:02}");
        let claim = format!("c-{i:02}");
        let head = format!("head-{i:02}");
        history.insert(claim.clone(), hist(100 + i, &head));
        let mut spec = CapSpec::base(&run);
        spec.review_run_id = claim;
        spec.bucket_wall = walls[(i % 3) as usize];
        spec.finished_at = format!("2026-12-19T08:{:02}:00Z", i % 60);
        spec.degraded = i == 5;
        captures.push(capture(&spec));
    }
    let run_sel = || {
        select_pairs(
            &captures,
            &history,
            &|_| true,
            &|h: &str| prep_fixture(h),
            30,
            "2026-12-19T10:00:00Z",
        )
    };
    let r1 = run_sel();
    let r2 = run_sel();
    assert_eq!(r1.pairs.len(), 30);
    assert_eq!(r1.pairs, r2.pairs, "deterministic selection");
    for b in ["B0", "B1", "B2"] {
        assert!(
            r1.strata_counts.get(b).copied().unwrap_or(0) >= 6,
            "bucket {b} floor: {:?}",
            r1.strata_counts
        );
    }
    assert!(
        r1.pairs.iter().any(|p| p.degraded_source),
        "degraded source included"
    );
    // Prep hash is content-derived: same head fixture → same hash.
    let p = &r1.pairs[0];
    let expect = sha256_hex(&canonical_bytes(&prep_fixture(&p.head_sha)).expect("canonical"));
    assert_eq!(p.prep_hash, expect);
}

#[test]
fn selector_target_cap_degraded_swap_and_late_exclusion() {
    fn add(
        history: &mut BTreeMap<String, HistRow>,
        captures: &mut Vec<Value>,
        run: &str,
        finished: &str,
        degraded: bool,
        wall: u64,
    ) {
        history.insert(format!("c-{run}"), hist(200, &format!("head-{run}")));
        let mut spec = CapSpec::base(run);
        spec.review_run_id = format!("c-{run}");
        spec.finished_at = finished.to_string();
        spec.degraded = degraded;
        spec.bucket_wall = wall;
        captures.push(capture(&spec));
    }
    let sel = |captures: &Vec<Value>, history: &BTreeMap<String, HistRow>, target: usize| {
        select_pairs(
            captures,
            history,
            &|_| true,
            &|h: &str| prep_fixture(h),
            target,
            "2026-12-19T10:00:00Z",
        )
    };

    // (a) Target is a hard cap: floors alone would take
    // 6 x 3 buckets = 18, target 12 must win exactly.
    let mut history = BTreeMap::new();
    let mut captures = Vec::new();
    for (b, wall) in [2_200_000u64, 3_100_000, 4_000_000].iter().enumerate() {
        for i in 0..6 {
            add(
                &mut history,
                &mut captures,
                &format!("r-cap{b}-{i}"),
                "2026-12-19T08:00:00Z",
                false,
                *wall,
            );
        }
    }
    let report = sel(&captures, &history, 12);
    assert_eq!(report.pairs.len(), 12, "target caps floor pass");

    // (b) Degraded swap: the only degraded capture sorts
    // beyond the 6-row floor (finished last), target 6, so
    // the swap branch must bring it in.
    let mut history = BTreeMap::new();
    let mut captures = Vec::new();
    for i in 0..8 {
        add(
            &mut history,
            &mut captures,
            &format!("r-swap{i}"),
            &format!("2026-12-19T08:0{i}:00Z"),
            i == 7,
            3_100_000,
        );
    }
    let report = sel(&captures, &history, 6);
    assert_eq!(report.pairs.len(), 6);
    assert!(
        report
            .pairs
            .iter()
            .any(|p| p.capture_run_id == "r-swap7" && p.degraded_source),
        "degraded swapped in: {:?}",
        report
            .pairs
            .iter()
            .map(|p| &p.capture_run_id)
            .collect::<Vec<_>>()
    );

    // (c) All captures for a head finish after completion:
    // excluded as no-capture-before-completion, never selected.
    let mut history = BTreeMap::new();
    let mut captures = Vec::new();
    add(
        &mut history,
        &mut captures,
        "r-late",
        "2026-12-19T10:30:00Z",
        false,
        3_100_000,
    );
    let report = sel(&captures, &history, 30);
    assert!(report.pairs.is_empty());
    assert!(
        report
            .excluded
            .iter()
            .any(|e| e.run_id == "r-late" && e.reason == "no-capture-before-completion"),
        "{:?}",
        report.excluded
    );
}

// ------------------------------------------------------------ tests: T2/T3

#[test]
fn executor_pair_integrity_and_states() {
    let pair = SelectedPair {
        pair_id: "pair-x".to_string(),
        pr: 7,
        head_sha: "head-x".to_string(),
        merge_base_sha: "base-x".to_string(),
        bucket: "B1".to_string(),
        degraded_source: false,
        capture_run_id: "r-x".to_string(),
        prep_hash: "hash-x".to_string(),
    };
    let mut spec = CapSpec::base("r-x");
    spec.clusters = vec![cluster(
        "security",
        "src/b.rs",
        5,
        None,
        "blocking",
        Some(("confirmed", true)),
    )];
    let mut outcomes = BTreeMap::new();
    outcomes.insert(
        ("pair-x".to_string(), "A".to_string()),
        ArmOutcome::Complete(capture(&spec)),
    );
    outcomes.insert(
        ("pair-x".to_string(), "B".to_string()),
        ArmOutcome::Error {
            message: "boom".to_string(),
        },
    );
    let exec = FakeReplayExecutor::new(outcomes);
    let run = run_pair(&exec, &pair);
    let calls = exec.calls();
    assert_eq!(calls.len(), 2);
    assert!(
        calls.iter().all(|c| c.2 == "hash-x"),
        "both arms got identical prep hash: {calls:?}"
    );
    let card = PriceCard::catalogue();
    let pm = pair_metrics(&pair, &run, &card);
    assert!(pm.a.is_some());
    assert!(pm.b.is_none(), "error arm recorded, not dropped");
    match &run.b {
        ArmOutcome::Error { message } => assert_eq!(message, "boom"),
        other => panic!("error arm retained, got {other:?}"),
    }
    assert_eq!(run.pair_id, "pair-x");
    assert_eq!(run.prep_hash, "hash-x");
    let am = pm.a.expect("arm A metrics");
    assert_eq!(am.blind_responses, 0);
    assert_eq!(am.h_coverage, (1, 1));
    assert_eq!(am.rounds, 60);
    assert_eq!(am.tool_calls, 105);

    // Degraded arm: capture retained and flagged, not dropped.
    let mut pair_y = pair.clone();
    pair_y.pair_id = "pair-y".to_string();
    let mut outcomes2 = BTreeMap::new();
    outcomes2.insert(
        ("pair-y".to_string(), "A".to_string()),
        ArmOutcome::Complete(capture(&spec)),
    );
    outcomes2.insert(
        ("pair-y".to_string(), "B".to_string()),
        ArmOutcome::Degraded {
            reason: "fixture-degraded".to_string(),
            capture: capture(&spec),
        },
    );
    let exec2 = FakeReplayExecutor::new(outcomes2);
    let run2 = run_pair(&exec2, &pair_y);
    match &run2.b {
        ArmOutcome::Degraded { reason, .. } => assert_eq!(reason, "fixture-degraded"),
        other => panic!("degraded arm retained, got {other:?}"),
    }
    assert!(run2.b.is_degraded());
    assert!(run2.b.capture().is_some());
    let pm2 = pair_metrics(&pair_y, &run2, &card);
    assert!(pm2.b.expect("degraded arm metrics").degraded);
}

#[test]
fn error_arm_excluded_from_lost_ratio() {
    let pair = SelectedPair {
        pair_id: "pair-lost".to_string(),
        pr: 11,
        head_sha: "head-lost".to_string(),
        merge_base_sha: "base-lost".to_string(),
        bucket: "B1".to_string(),
        degraded_source: false,
        capture_run_id: "r-lost".to_string(),
        prep_hash: "hash-lost".to_string(),
    };
    let mut spec = CapSpec::base("r-lost");
    spec.clusters = vec![
        cluster(
            "security",
            "src/c.rs",
            3,
            None,
            "blocking",
            Some(("confirmed", true)),
        ),
        cluster(
            "correctness",
            "src/d.rs",
            9,
            None,
            "blocking",
            Some(("confirmed", true)),
        ),
    ];
    let card = PriceCard::catalogue();
    let cap = capture(&spec);

    // Complete pair: baseline counts both blockings, none lost.
    let ok_run = PairRun {
        pair_id: pair.pair_id.clone(),
        prep_hash: pair.prep_hash.clone(),
        a: ArmOutcome::Complete(cap.clone()),
        b: ArmOutcome::Complete(cap.clone()),
    };
    let agg = aggregates(&[pair_metrics(&pair, &ok_run, &card)], 42);
    assert_eq!(agg.baseline_blocking, 2);
    assert_eq!(agg.lost_blocking, 0);

    // Error B arm: neither baseline nor lost may count it.
    let err_run = PairRun {
        pair_id: pair.pair_id.clone(),
        prep_hash: pair.prep_hash.clone(),
        a: ArmOutcome::Complete(cap.clone()),
        b: ArmOutcome::Error {
            message: "boom".to_string(),
        },
    };
    let agg = aggregates(&[pair_metrics(&pair, &err_run, &card)], 42);
    assert_eq!(agg.baseline_blocking, 0);
    assert_eq!(agg.lost_blocking, 0);

    // Degraded B arm: same exclusion from the ratio pair set.
    let deg_run = PairRun {
        pair_id: pair.pair_id.clone(),
        prep_hash: pair.prep_hash.clone(),
        a: ArmOutcome::Complete(cap.clone()),
        b: ArmOutcome::Degraded {
            reason: "fixture-degraded".to_string(),
            capture: cap,
        },
    };
    let agg = aggregates(&[pair_metrics(&pair, &deg_run, &card)], 42);
    assert_eq!(agg.baseline_blocking, 0);
    assert_eq!(agg.lost_blocking, 0);
}

#[test]
fn estimator_fallback_ladder() {
    let (fwr, fww) = PriceCard::catalogue().finder_weights();
    // Rung 1: reconciled legs.
    let u = usage(1000, 9000, 0, 200, 50).expect("usage row");
    let (w, blind) = weighted_tokens(&u, fwr, fww);
    assert!(!blind);
    assert!((w - 1430.0).abs() < 1e-9, "rung1={w}");
    // Rung 2 vs rung 1 differ on Haiku write weight: remove the
    // write leg so identity breaks; write still exists inside
    // (prompt - read) at full weight 1.0, not 1.25.
    let (hwr, hww) = PriceCard::catalogue().haiku_weights();
    let mut u2 = usage(1000, 9000, 500, 200, 50).expect("usage row");
    u2.cache_write = None;
    let (w1, _) = weighted_tokens(
        &usage(1000, 9000, 500, 200, 50).expect("usage row"),
        hwr,
        hww,
    );
    let (w2, _) = weighted_tokens(&u2, hwr, hww);
    // rung1: 1000 + 900 + 625 + 250; rung2: (10500-9000)+900+250.
    assert!((w1 - 2775.0).abs() < 1e-9, "rung1 haiku={w1}");
    assert!((w2 - 2650.0).abs() < 1e-9, "rung2={w2}");
    // Rung 3: face value.
    let (w3, b3) = weighted_tokens(
        &TokenUsage {
            total_tokens: Some(777),
            ..TokenUsage::default()
        },
        fwr,
        fww,
    );
    assert_eq!(w3, 777.0);
    assert!(!b3);
    // Rung 4: blind.
    let (w4, b4) = weighted_tokens(&TokenUsage::default(), fwr, fww);
    assert_eq!(w4, 0.0);
    assert!(b4);
}

#[test]
fn hit_rate_and_headroom() {
    // h = 841/1000 exactly.
    let usages = vec![usage(159, 841, 0, 10, 0)];
    let (h, covered, total) = hit_rate(&usages);
    assert_eq!((covered, total), (1, 1));
    assert!((h.expect("h") - 0.841).abs() < 1e-12);
    // Headroom multiple at S3 with h=0.90: f_ref/f(0.9) ≈ 1.49.
    let agg_h = 0.90f64;
    let mult = ((1.0 - H_REF) + 0.02 * H_REF) / ((1.0 - agg_h) + 0.02 * agg_h);
    assert!((mult - 1.49).abs() < 0.01, "mult={mult}");
}

#[test]
fn findings_matching_rules() {
    let f = |line: i64, symbol: Option<&str>, cat: &str| FindingId {
        category: cat.to_string(),
        path: "src/a.rs".to_string(),
        line: Some(line),
        symbol: symbol.map(str::to_string),
        severity: "blocking".to_string(),
        verdict: None,
        category_agrees: None,
    };
    assert!(findings_match(
        &f(10, None, "correctness"),
        &f(15, None, "correctness")
    ));
    assert!(!findings_match(
        &f(10, None, "correctness"),
        &f(16, None, "correctness")
    ));
    assert!(findings_match(
        &f(10, Some("run"), "correctness"),
        &f(99, Some("run"), "correctness")
    ));
    assert!(!findings_match(
        &f(10, None, "correctness"),
        &f(10, None, "security")
    ));
}

// ------------------------------------------------------------ tests: T4

fn agg_base() -> Aggregates {
    Aggregates {
        pairs_total: 30,
        pairs_complete: 30,
        arm_b_runs: 30,
        counted_saving_pct: Some(40.0),
        billed_saving_pct: Some(1.0),
        lost_blocking: 0,
        baseline_blocking: 20,
        agree: 95,
        disagree: 5,
        category_disagree_b: 0,
        verifier_rows_b: 100,
        degraded_rate_a: 0.0,
        degraded_rate_b: 0.0,
        h_a: Some(0.841),
        h_b: Some(0.841),
        h_a_pooled: Some(0.841),
        h_b_pooled: Some(0.841),
        h_by_bucket: BTreeMap::new(),
        lane_collapse: false,
        billed_delta_ci: (0.0, 0.0),
    }
}

fn crit<'a>(report: &'a GateReport, name: &str) -> &'a Criterion {
    report
        .criteria
        .iter()
        .find(|c| c.name == name)
        .unwrap_or_else(|| panic!("criterion {name} present"))
}

#[test]
fn tier_r_decision_table() {
    let s1 = StageSpec::s1();
    let ok = evaluate_tier_r(&agg_base(), &s1, true, None);
    assert!(ok.tier_r_pass, "{:?}", ok.criteria);

    let mut a = agg_base();
    a.counted_saving_pct = Some(33.5);
    let r = evaluate_tier_r(&a, &s1, true, None);
    assert!(!crit(&r, "saving>=80%ofclaim").pass);
    assert!(!r.tier_r_pass);

    let mut a = agg_base();
    a.lost_blocking = 2; // 2/20 = 10% > 5%
    let r = evaluate_tier_r(&a, &s1, true, None);
    assert!(!crit(&r, "lost-blockings<=5%").pass);

    let mut a = agg_base();
    a.verifier_rows_b = 99;
    let r = evaluate_tier_r(&a, &s1, true, None);
    assert!(!crit(&r, "verifier-agreement").pass);
    assert!(crit(&r, "verifier-agreement")
        .detail
        .contains("insufficient"));

    let mut a = agg_base();
    a.degraded_rate_b = 0.10;
    let r = evaluate_tier_r(&a, &s1, true, None);
    assert!(!crit(&r, "degraded-delta<=+5pt").pass);

    let mut a = agg_base();
    a.lane_collapse = true;
    let r = evaluate_tier_r(&a, &s1, true, None);
    assert!(!crit(&r, "no-lane-collapse").pass);

    // h band boundaries: 0.791 passes (±5pt), 0.79 fails, runs<30 fails.
    let mut a = agg_base();
    a.h_b_pooled = Some(0.791);
    a.h_b = Some(0.791);
    assert!(crit(&evaluate_tier_r(&a, &s1, true, None), "h-stability").pass);
    a.h_b_pooled = Some(0.79);
    a.h_b = Some(0.79);
    assert!(!crit(&evaluate_tier_r(&a, &s1, true, None), "h-stability").pass);
    a.h_b_pooled = Some(0.841);
    a.h_b = Some(0.841);
    a.arm_b_runs = 29;
    assert!(!crit(&evaluate_tier_r(&a, &s1, true, None), "h-stability").pass);

    // A/A floor: candidate discordance 5% > floor 3% passes;
    // equal to floor (5%) fails.
    let a = agg_base();
    assert!(crit(&evaluate_tier_r(&a, &s1, true, Some(0.03)), "aa-floor").pass);
    assert!(!crit(&evaluate_tier_r(&a, &s1, true, Some(0.05)), "aa-floor").pass);
}

#[test]
fn stage_exit_rules() {
    let s1 = StageSpec::s1();
    let report = evaluate_tier_r(&agg_base(), &s1, true, None);
    assert!(report.tier_r_pass);
    let (pass, unmet) = stage_exit("S1", &report, 0, false);
    assert!(pass && unmet.is_empty(), "{unmet:?}");

    // S2->S3 blocked by golds, then by price card. Report is
    // evaluated under the S2 spec (60% counted clears the
    // S2 63%-claim bar at 80% = 50.4%).
    let mut agg_s2 = agg_base();
    agg_s2.counted_saving_pct = Some(60.0);
    let report_s2 = evaluate_tier_r(&agg_s2, &StageSpec::s2(), true, None);
    assert!(report_s2.tier_r_pass);
    let (pass, unmet) = stage_exit("S2", &report_s2, 24, true);
    assert!(!pass);
    assert!(unmet.iter().any(|u| u.contains("N=24")), "{unmet:?}");
    let (pass, unmet) = stage_exit("S2", &report_s2, 25, false);
    assert!(!pass);
    assert!(unmet.iter().any(|u| u.contains("price card")), "{unmet:?}");
    let (pass, unmet) = stage_exit("S2", &report_s2, 25, true);
    assert!(pass && unmet.is_empty(), "{unmet:?}");

    // S3 is terminal: cushion zero, no stage exit beyond it.
    let s3 = StageSpec::s3();
    assert_eq!(s3.cushion_milli, 0);
    let report_s3 = evaluate_tier_r(&agg_base(), &s3, true, None);
    let (pass, unmet) = stage_exit("S3", &report_s3, 99, true);
    assert!(!pass);
    assert!(
        unmet.iter().any(|u| u.contains("terminal stage S3")),
        "{unmet:?}"
    );
}

#[test]
fn tier_g_mirror_pins() {
    // N=25, M=20pt: recall LB -15 inside band → Adopt.
    assert_eq!(
        tier_g_decision((-15.0, 5.0), (-3.0, 4.0), 25, true),
        TierGVerdict::Adopt
    );
    // Same CI at N=100 (M=10pt): outside band, UB positive → NoDecision.
    assert_eq!(
        tier_g_decision((-15.0, 5.0), (-3.0, 4.0), 100, true),
        TierGVerdict::NoDecision
    );
    // Reject on negative upper bound at any saving.
    assert_eq!(
        tier_g_decision((-20.0, -1.0), (-3.0, 4.0), 25, true),
        TierGVerdict::Reject
    );
    // N=0 never adopts.
    assert_eq!(
        tier_g_decision((0.0, 0.0), (0.0, 0.0), 0, true),
        TierGVerdict::NoDecision
    );
    // Precision companion blocks adoption.
    assert_eq!(
        tier_g_decision((-15.0, 5.0), (-25.0, 4.0), 25, true),
        TierGVerdict::NoDecision
    );
}

#[test]
fn pooled_vs_median_h_diverge_on_skewed_runs() {
    fn arm(h: f64, read: f64, denom: f64) -> ArmMetrics {
        ArmMetrics {
            counted: denom,
            billed: denom,
            blind_responses: 0,
            h: Some(h),
            h_coverage: (1, 1),
            h_read_sum: read,
            h_denom_sum: denom,
            rounds: 1,
            tool_calls: 0,
            degraded: false,
            findings: Vec::new(),
        }
    }
    let mk = |id: &str, b: ArmMetrics| PairMetrics {
        pair_id: id.to_string(),
        bucket: "B1".to_string(),
        a: Some(b.clone()),
        b: Some(b),
        both: 0,
        only_a: Vec::new(),
        only_b: Vec::new(),
        lost_blocking: 0,
        agree: 0,
        disagree: 0,
    };
    let pairs = vec![
        mk("p1", arm(0.9, 90.0, 100.0)),
        mk("p2", arm(0.01, 10.0, 1000.0)),
    ];
    let agg = aggregates(&pairs, 7);
    // Median of per-run h: (0.9 + 0.01) / 2 = 0.455.
    assert!((agg.h_b.expect("median h") - 0.455).abs() < 1e-12);
    // Pooled (gate statistic): 100 / 1100.
    assert!((agg.h_b_pooled.expect("pooled h") - 100.0 / 1100.0).abs() < 1e-12);
    let bucket_pooled_b = agg.h_by_bucket["B1"].1.expect("bucket pooled h");
    assert!((bucket_pooled_b - 100.0 / 1100.0).abs() < 1e-12);
}

#[test]
fn category_disagreement_carried_from_captures() {
    fn finding(agrees: Option<bool>) -> FindingId {
        FindingId {
            category: "security".to_string(),
            path: "src/a.rs".to_string(),
            line: Some(3),
            symbol: None,
            severity: "blocking".to_string(),
            verdict: Some("confirmed".to_string()),
            category_agrees: agrees,
        }
    }
    fn arm(findings: Vec<FindingId>) -> ArmMetrics {
        ArmMetrics {
            counted: 0.0,
            billed: 0.0,
            blind_responses: 0,
            h: Some(0.841),
            h_coverage: (1, 1),
            h_read_sum: 841.0,
            h_denom_sum: 1000.0,
            rounds: 1,
            tool_calls: 0,
            degraded: false,
            findings,
        }
    }
    let pair = PairMetrics {
        pair_id: "p1".to_string(),
        bucket: "B1".to_string(),
        a: Some(arm(vec![finding(Some(true))])),
        b: Some(arm(vec![finding(Some(false)), finding(None)])),
        both: 0,
        only_a: Vec::new(),
        only_b: Vec::new(),
        lost_blocking: 0,
        agree: 0,
        disagree: 0,
    };
    let agg = aggregates(&[pair], 7);
    assert_eq!(agg.category_disagree_b, 1);
}

#[test]
fn readout_headline_h_and_headroom() {
    let report = evaluate_tier_r(&agg_base(), &StageSpec::s1(), true, None);
    let out = render_readout(&report, &PriceCard::catalogue(), "2026-12-19T10:00:00Z");
    let first = out.lines().next().expect("first line");
    assert!(first.starts_with("h finder:"), "{first}");
    assert!(out.contains("implied headroom multiple"), "{out}");
    assert!(out.contains("x1.00"), "{out}");
    assert!(out.contains("recount: 2026-12-19T10:00:00Z"), "{out}");
}

// ------------------------------------------------------------ end-to-end fixture

fn scenario_capture(pair_idx: usize, arm_b: bool) -> Value {
    let mut spec = CapSpec::base(&format!("scen-{pair_idx}"));
    // A: prompt 10000 (1590+8410), counted face 10250, h=0.841.
    // B: prompt 6000 (954+5046), counted face 6150, h=0.841,
    // counted saving 40%.
    spec.finder_usages = vec![if arm_b {
        usage(954, 5046, 0, 120, 30)
    } else {
        usage(1590, 8410, 0, 200, 50)
    }];
    // Verifier counted face scales with the arm too (A 4700,
    // B 2820) so total counted saving is exactly 40.0%:
    // A 10250+4700=14950, B 6150+2820=8970 = 0.6 * 14950.
    spec.verifier_usages = vec![if arm_b {
        usage(300, 2400, 60, 60, 0)
    } else {
        usage(500, 4000, 100, 100, 0)
    }];
    spec.clusters = vec![
        cluster(
            "correctness",
            "src/a.rs",
            10,
            None,
            "blocking",
            Some(("confirmed", true)),
        ),
        cluster(
            "security",
            "src/b.rs",
            5,
            None,
            "blocking",
            Some(("uncertain", true)),
        ),
        cluster(
            "performance",
            "src/c.rs",
            7,
            None,
            "warning",
            Some(("refuted", true)),
        ),
        cluster(
            "correctness",
            "src/d.rs",
            3,
            None,
            "warning",
            Some(("confirmed", true)),
        ),
    ];
    capture(&spec)
}

#[test]
fn end_to_end_fixture_scenario() {
    // 34-capture corpus → select 30 → fake-execute both arms →
    // metrics → Tier-R (S1) pass + stage exit S1->S2 pass.
    let walls = [2_200_000u64, 3_100_000, 4_000_000];
    let mut history: BTreeMap<String, HistRow> = BTreeMap::new();
    let mut captures = Vec::new();
    for i in 0..34u64 {
        let run = format!("scen-src-{i:02}");
        let claim = format!("scen-c-{i:02}");
        let head = format!("scen-head-{i:02}");
        history.insert(claim.clone(), hist(300 + i, &head));
        let mut spec = CapSpec::base(&run);
        spec.review_run_id = claim;
        spec.bucket_wall = walls[(i % 3) as usize];
        spec.finished_at = format!("2026-12-19T08:{:02}:00Z", i % 60);
        captures.push(capture(&spec));
    }
    let report = select_pairs(
        &captures,
        &history,
        &|_| true,
        &|h: &str| prep_fixture(h),
        30,
        "2026-12-19T10:00:00Z",
    );
    assert_eq!(report.pairs.len(), 30);
    let mut outcomes: BTreeMap<(String, String), ArmOutcome> = BTreeMap::new();
    for (i, pair) in report.pairs.iter().enumerate() {
        outcomes.insert(
            (pair.pair_id.clone(), "A".to_string()),
            ArmOutcome::Complete(scenario_capture(i, false)),
        );
        outcomes.insert(
            (pair.pair_id.clone(), "B".to_string()),
            ArmOutcome::Complete(scenario_capture(i, true)),
        );
    }
    let exec = FakeReplayExecutor::new(outcomes);
    let card = PriceCard::catalogue();
    let mut metrics = Vec::new();
    for pair in &report.pairs {
        let run = run_pair(&exec, pair);
        metrics.push(pair_metrics(pair, &run, &card));
    }
    assert!(metrics.iter().all(|m| m.both == 4));
    assert!(metrics
        .iter()
        .zip(&report.pairs)
        .all(|(m, p)| m.bucket == p.bucket));
    let agg = aggregates(&metrics, 42);
    assert_eq!(agg.pairs_total, 30);
    assert_eq!(agg.pairs_complete, 30);
    assert_eq!(agg.verifier_rows_b, 120);
    assert!(
        agg.billed_delta_ci.0 > 0.0,
        "B billed lower (a-b delta CI): {:?}",
        agg.billed_delta_ci
    );
    assert_eq!(agg.lost_blocking, 0);
    assert!(
        (agg.counted_saving_pct.expect("saving") - 40.0).abs() < 0.01,
        "counted saving {:?}",
        agg.counted_saving_pct
    );
    assert!((agg.h_b.expect("h_b") - 0.841).abs() < 1e-9);
    let gate = evaluate_tier_r(&agg, &StageSpec::s1(), true, None);
    assert!(gate.tier_r_pass, "{:?}", gate.criteria);
    let (exit_ok, unmet) = stage_exit("S1", &gate, 0, false);
    assert!(exit_ok && unmet.is_empty(), "{unmet:?}");
    let out = render_readout(&gate, &card, &report.recount_at);
    assert!(
        out.lines()
            .next()
            .expect("headline")
            .starts_with("h finder:"),
        "{out}"
    );
    assert!(out.contains("verdict: PASS"), "{out}");
}

#[test]
fn aa_control_and_sent_trim_basis() {
    let pair = SelectedPair {
        pair_id: "pair-aa".to_string(),
        pr: 9,
        head_sha: "head-aa".to_string(),
        merge_base_sha: "base-aa".to_string(),
        bucket: "B1".to_string(),
        degraded_source: false,
        capture_run_id: "r-aa".to_string(),
        prep_hash: "hash-aa".to_string(),
    };
    let mut outcomes = BTreeMap::new();
    outcomes.insert(
        ("pair-aa".to_string(), "A".to_string()),
        ArmOutcome::Complete(capture(&CapSpec::base("r-aa"))),
    );
    outcomes.insert(
        ("pair-aa".to_string(), "A2".to_string()),
        ArmOutcome::Complete(capture(&CapSpec::base("r-aa"))),
    );
    let exec = FakeReplayExecutor::new(outcomes);
    let run = run_pair_aa(&exec, &pair);
    let calls = exec.calls();
    let arms: Vec<&str> = calls.iter().map(|c| c.1.as_str()).collect();
    assert_eq!(arms, vec!["A", "A2"]);
    assert!(run.a.is_complete() && run.b.is_complete());

    // Sent-trim stage: saving claim reads the billed basis.
    let mut a = agg_base();
    a.counted_saving_pct = Some(1.0);
    a.billed_saving_pct = Some(8.0);
    let r = evaluate_tier_r(&a, &StageSpec::sent_trim(10.0), true, None);
    assert!(crit(&r, "saving>=80%ofclaim").pass, "{:?}", r.criteria);
    // h-stability criterion absent for non-legweight stages.
    assert!(r.criteria.iter().all(|c| c.name != "h-stability"));
}
