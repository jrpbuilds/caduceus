//! H0-AGG capture aggregator (CAD-192 / issue #854): the
//! measurement half of Phase 4 Train H. Pure projection and
//! estimation over exported capture JSON plus operator inputs
//! (regime timeline, prerequisite boundaries, gate parameters);
//! no production behaviour depends on this module.
//!
//! Placement: test-side module per the Phase 4 spec H0-AGG row
//! ("`tests/unit/` aggregator") and the aggregator design §8.
//! The sibling `h0_aggregator_test.rs` includes this file via
//! `#[path]` (the `tests/replay/stats.rs` precedent) and carries
//! every pin; the env-gated `h0_tool_run` test in that file is
//! the runnable tool entrance over real capture dirs.
//!
//! Normative design: `internal/phase4-design-h0-aggregator-2026-12-21.md`
//! (estimators E1–E8, segmentation §2, N-table §5, bootstrap §6,
//! gates §7, pins §9). Jake's 2026-12-21 rulings recorded in the
//! spec H0-AGG/H2 rows pin: `N_min_gate = 20`, the CI-bound rule
//! (pass ⇔ CI95 lower ≥ threshold; decline ⇔ CI95 upper <
//! threshold; straddle ⇒ `unmeasurable:ci_straddle`), thresholds
//! as labelled priors (B3 10%, HP 15%, HPREP 1%, HV 20%), the
//! {5,10,15,25}% sensitivity sweep, and the H2 trigger
//! (Δ CI95 lower > 0 AND Δ ≥ 10% of the lane-0 median first-send
//! `cache_read`).
//!
//! Field-name reality on the stacked base (capture schema v15,
//! `cursor/h0-echo-bf3b`): per-lane `tool_exec_ms`/`model_send_ms`/
//! `batch_saving_ms` (Option) + `tool_rounds`, per-run
//! `prep_ms`/`prep_listing_ms`/`prep_fetch_ms`/`verifier_ms`/
//! `synth_ms` (Option), per-response `http_attempts`/
//! `retry_sleep_ms`, and the closed-set `route_class` echo
//! (`"local" | "private" | "public"`, empty = unstamped — never a
//! raw origin). Schema v15 ships the `system_template_sha256`
//! (record) and per-lane `system_message_sha256` stamps
//! (J-7d), so the template axis reads `hash_unavailable`
//! only for pre-stamp (empty-hash) rows; the aggregator
//! reads the fields when present and never recomputes
//! them. There is no per-lane
//! `retry_sleep_ms` aggregate on the stats row, so E8b sums the
//! per-response stamps over the lane split.
//!
//! Prerequisite state (design §1.2.2 / probe H-P2): #745/#746/
//! #748 are draft PRs, not on this base, and #835/S4 is a
//! local-only stack. The aggregator therefore measures the
//! current-main regime (`evict_rewrite@160k`, single-entry blob
//! cache, unraced sends — stamped in every report header via
//! [`ShapeAxes`]) and supports the prerequisite boundary table
//! as an operator input that is empty until a merge+deploy
//! lands. Any gate whose estimator a boundary touches is
//! expiry-filtered by deploy instant and flags the exclusion.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;

// ---------------------------------------------------------------------------
// Statistics primitives. Verbatim copies of the `tests/replay/stats.rs`
// mirrors (repo precedent: copy-small with seeded pins proving
// equivalence; this module cannot import a test crate). The §9
// pin 8 exact-CI test proves the semantics match.
// ---------------------------------------------------------------------------

struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

/// Percentile 95% bounds of an already-sorted sample: lo at
/// floor(0.025·(n−1)), hi at ceil(0.975·(n−1)) — verbatim
/// precedent indexing. Caller guarantees non-empty input.
fn percentile_bounds(sorted: &[f64]) -> (f64, f64) {
    let lo = sorted[(0.025 * (sorted.len() - 1) as f64).floor() as usize];
    let hi = sorted[(0.975 * (sorted.len() - 1) as f64).ceil() as usize];
    (lo, hi)
}

fn median(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut v: Vec<f64> = values.iter().filter(|x| x.is_finite()).copied().collect();
    if v.is_empty() {
        return None;
    }
    v.sort_by(|x, y| x.partial_cmp(y).expect("finite"));
    let n = v.len();
    Some(if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / 2.0
    })
}

fn mean(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    Some(values.iter().sum::<f64>() / values.len() as f64)
}

fn percentile(sorted: &[f64], q: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }
    let idx = (q * (sorted.len() - 1) as f64).round() as usize;
    Some(sorted[idx.min(sorted.len() - 1)])
}

// ---------------------------------------------------------------------------
// Parameters (design §1.2.4 gate parameter block, echoed verbatim
// into every report header so a verdict reproduces from the
// report alone).
// ---------------------------------------------------------------------------

/// Gate thresholds. The four priors are Jake-confirmed labelled
/// priors (2026-12-21); `h2_delta_frac` is the spec H2 trigger
/// fraction of the lane-0 median.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct GateThresholds {
    pub b3_expected_saving: f64,
    pub hp_tool_wall: f64,
    pub hprep_fetch_share: f64,
    pub hv_verifier_tail: f64,
    pub h2_delta_frac: f64,
}

impl Default for GateThresholds {
    fn default() -> Self {
        Self {
            b3_expected_saving: 0.10,
            hp_tool_wall: 0.15,
            hprep_fetch_share: 0.01,
            hv_verifier_tail: 0.20,
            h2_delta_frac: 0.10,
        }
    }
}

/// The measured base's shape axes (design §1.2.2(d)): no single
/// branch combines all prerequisites yet, so the header stamps
/// what was actually measured instead of a bare gate SHA.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ShapeAxes {
    pub blob_cache: String,
    pub diet_plateau: String,
    pub deadline_raced: bool,
}

impl Default for ShapeAxes {
    /// Current-main regime on the stacked base: single-entry
    /// blob cache, rewriting diet at the 160 KiB plateau,
    /// no deadline-raced sends (#748/#745/#746/#835 not landed).
    fn default() -> Self {
        Self {
            blob_cache: "single-entry (current main; #748 not landed)".to_string(),
            diet_plateau: "evict_rewrite@160k (current main; #745/#746 not landed)".to_string(),
            deadline_raced: false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct AggregatorParams {
    /// Gate/base SHA the baselines were measured at (header stamp).
    pub gate_sha: String,
    /// Bootstrap seed; one fresh `SplitMix64(seed)` stream per
    /// cell-statistic (design §6 discipline pin).
    pub seed: u64,
    /// Bootstrap replicates B (design pins 2000).
    pub bootstrap_b: usize,
    /// Gate-cell min runs (Jake ruling: 20).
    pub n_min_gate: usize,
    /// Below this many runs a cell prints counts only (5).
    pub descriptive_floor: usize,
    /// Cache coverage floor (spec-pinned 0.50; 0.80 sensitivity).
    pub coverage_floor: f64,
    /// Measurable-response floor for cache reads (100).
    pub cache_measurable_floor: usize,
    /// First-send floor per ordinal read (20 lane-runs).
    pub first_send_floor: usize,
    pub thresholds: GateThresholds,
    pub shape_axes: ShapeAxes,
    /// Core-pack token reference for the E6 ceiling read (§1.2.3).
    /// A reference input, not a measurement; labelled as such.
    pub core_pack_tokens: Option<u64>,
    pub core_pack_bytes: Option<u64>,
    /// Configured capture retention (days), when supplied.
    pub retention_days: Option<u32>,
    /// #835/S4 deadline-raced sends deployed? HV caps at
    /// `unmeasurable:prereq_835` until this is true (design §7.2).
    pub prereq_835_deployed: bool,
    /// HP re-gate basis: the S statistic must be measured
    /// post-H1. Pre-H1 S prints as a labelled screen only.
    pub hp_baseline_post_h1: bool,
    /// PR-HP-SHADOW net-positive leg, when the shadow slice has
    /// produced a verdict on the batched baseline.
    pub hp_shadow_net_positive: Option<bool>,
}

impl Default for AggregatorParams {
    fn default() -> Self {
        Self {
            gate_sha: String::new(),
            seed: 20261221,
            bootstrap_b: 2000,
            n_min_gate: 20,
            descriptive_floor: 5,
            coverage_floor: 0.50,
            cache_measurable_floor: 100,
            first_send_floor: 20,
            thresholds: GateThresholds::default(),
            shape_axes: ShapeAxes::default(),
            core_pack_tokens: None,
            core_pack_bytes: None,
            retention_days: None,
            prereq_835_deployed: false,
            hp_baseline_post_h1: false,
            hp_shadow_net_positive: None,
        }
    }
}

#[derive(Clone, Debug)]
pub enum AggregateError {
    InvalidTimeline(String),
    InvalidParams(String),
    AccountingIdentity(String),
}

impl std::fmt::Display for AggregateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidTimeline(msg) => write!(f, "invalid regime timeline: {msg}"),
            Self::InvalidParams(msg) => write!(f, "invalid aggregator parameters: {msg}"),
            Self::AccountingIdentity(msg) => write!(f, "accounting identity violated: {msg}"),
        }
    }
}

impl std::error::Error for AggregateError {}

fn validate_params(params: &AggregatorParams) -> Result<(), AggregateError> {
    let bad = |msg: &str| Err(AggregateError::InvalidParams(msg.to_string()));
    if params.bootstrap_b < 200 {
        return bad("bootstrap_b must be >= 200");
    }
    if params.n_min_gate == 0 {
        return bad("n_min_gate must be >= 1");
    }
    if params.descriptive_floor == 0 {
        return bad("descriptive_floor must be >= 1");
    }
    for (name, value) in [
        ("b3_expected_saving", params.thresholds.b3_expected_saving),
        ("hp_tool_wall", params.thresholds.hp_tool_wall),
        ("hprep_fetch_share", params.thresholds.hprep_fetch_share),
        ("hv_verifier_tail", params.thresholds.hv_verifier_tail),
        ("h2_delta_frac", params.thresholds.h2_delta_frac),
        ("coverage_floor", params.coverage_floor),
    ] {
        if !(value.is_finite() && value > 0.0 && value < 1.0) {
            return Err(AggregateError::InvalidParams(format!(
                "{name} must be finite and in (0, 1)"
            )));
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Operator inputs: regime timeline (deploy instants, design §1.2.1)
// and prerequisite boundary table (§1.2.2), validated fail-hard.
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct RegimeEntry {
    /// RFC3339 UTC instant the regime went live (deploy instant:
    /// first capture produced by the new binary/config).
    pub effective_from: String,
    pub engine_regime: String,
    /// Endpoint-class route value (echo vocabulary; may be empty
    /// = unspecified, then capture echoes / `route_unknown` rule).
    pub route_class: String,
    /// `<diet>@<plateau>`, e.g. `append_only@80k`.
    pub diet_plateau: String,
    pub evidence_ref: String,
}

/// Which estimators a prerequisite boundary expires.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppliesTo {
    ToolWall,
    Cache,
    Verifier,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
pub struct PrereqBoundary {
    pub effective_from: String,
    pub applies_to: AppliesTo,
    pub reference: String,
}

fn parse_ts(text: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|dt| dt.timestamp_millis())
}

fn validate_timeline(timeline: &[RegimeEntry]) -> Result<Vec<i64>, AggregateError> {
    let mut stamps = Vec::with_capacity(timeline.len());
    for (idx, entry) in timeline.iter().enumerate() {
        let Some(ts) = parse_ts(&entry.effective_from) else {
            return Err(AggregateError::InvalidTimeline(format!(
                "entry {idx} effective_from is not RFC3339: {:?}",
                entry.effective_from
            )));
        };
        if let Some(prev) = stamps.last() {
            if ts <= *prev {
                return Err(AggregateError::InvalidTimeline(
                    "entries must be strictly increasing by effective_from (overlap or unsorted)"
                        .to_string(),
                ));
            }
        }
        stamps.push(ts);
    }
    Ok(stamps)
}

/// Timeline entry in force at `ts`: the last entry whose deploy
/// instant is ≤ ts. Gaps before the first entry are unsegmented.
fn timeline_lookup<'a>(
    timeline: &'a [RegimeEntry],
    stamps: &[i64],
    ts: Option<i64>,
) -> Option<&'a RegimeEntry> {
    let ts = ts?;
    let mut current = None;
    for (entry, stamp) in timeline.iter().zip(stamps) {
        if *stamp <= ts {
            current = Some(entry);
        } else {
            break;
        }
    }
    current
}

fn timeline_sha256(timeline: &[RegimeEntry]) -> String {
    use sha2::Digest;
    let canonical = serde_json::to_string(timeline).unwrap_or_default();
    let digest = sha2::Sha256::digest(canonical.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

// ---------------------------------------------------------------------------
// Lab entrance (design §1.4, §8.1): ordered.tap rows are mechanics
// evidence only. The aggregator consumes the duration shape for
// the modelled E2 fallback and prints batch mechanics; lab
// numbers are structurally barred from gate verdicts.
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct LabTapRow {
    pub lane: String,
    pub round: u32,
    pub duration_ms: u64,
    /// Running-binary digest for the digest→diet-regime table.
    pub binary_sha256: String,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct LabMechanics {
    pub n_rows: usize,
    /// Duration shape normalised to unit mean (median/p95/max).
    pub unit_mean_median: Option<f64>,
    pub unit_mean_p95: Option<f64>,
    pub unit_mean_max: Option<f64>,
    /// Batch-size histogram from (lane, round) groupings.
    /// Keys are batch sizes as strings ("1","2","3","4","5+").
    pub batch_histogram: BTreeMap<String, usize>,
    pub n_unsegmented_digest: usize,
    pub note: String,
}

fn lab_mechanics(taps: &[LabTapRow], digest_regimes: &[(String, String)]) -> LabMechanics {
    if taps.is_empty() {
        return LabMechanics {
            note: "no H0-TAP rows supplied; mechanics section empty and modelled E2 unavailable"
                .to_string(),
            ..LabMechanics::default()
        };
    }
    let total: f64 = taps.iter().map(|t| t.duration_ms as f64).sum();
    let shape: Vec<f64> = if total > 0.0 {
        let unit = taps.len() as f64 / total;
        taps.iter().map(|t| t.duration_ms as f64 * unit).collect()
    } else {
        Vec::new()
    };
    let mut sorted = shape.clone();
    sorted.sort_by(|x, y| x.partial_cmp(y).expect("finite"));
    let mut rounds: BTreeMap<(String, u32), usize> = BTreeMap::new();
    for tap in taps {
        *rounds.entry((tap.lane.clone(), tap.round)).or_insert(0) += 1;
    }
    let mut histogram: BTreeMap<String, usize> = BTreeMap::new();
    for count in rounds.values() {
        let key = if *count >= 5 {
            "5+".to_string()
        } else {
            count.to_string()
        };
        *histogram.entry(key).or_insert(0) += 1;
    }
    let mapped: BTreeSet<&str> = digest_regimes.iter().map(|(d, _)| d.as_str()).collect();
    let unsegmented = taps
        .iter()
        .filter(|t| !t.binary_sha256.is_empty() && !mapped.contains(t.binary_sha256.as_str()))
        .count();
    LabMechanics {
        n_rows: taps.len(),
        unit_mean_median: median(&shape),
        unit_mean_p95: percentile(&sorted, 0.95),
        unit_mean_max: sorted.last().copied(),
        batch_histogram: histogram,
        n_unsegmented_digest: unsegmented,
        note: "mechanics only: lab rows never feed production gate verdicts".to_string(),
    }
}

/// Modelled E2 fallback (design §3.3): Monte-Carlo over the
/// cell's production batch distribution and the unit-mean TAP
/// shape rescaled to the cell per-call mean μ. Deterministic
/// (own fixed stream); labelled modelled everywhere and barred
/// from passing PR-H1-ON (`unmeasurable:modelled_only`).
fn modelled_expected_saving_share(
    batch_sizes: &[u32],
    tap_durations_ms: &[u64],
    per_call_mean_ms: f64,
    model_send_per_tool_round_ms: f64,
    seed: u64,
) -> Option<f64> {
    if batch_sizes.is_empty() || tap_durations_ms.is_empty() || per_call_mean_ms <= 0.0 {
        return None;
    }
    let shape_total: f64 = tap_durations_ms.iter().map(|d| *d as f64).sum();
    if shape_total <= 0.0 {
        return None;
    }
    let unit = tap_durations_ms.len() as f64 / shape_total;
    let shape: Vec<f64> = tap_durations_ms
        .iter()
        .map(|d| *d as f64 * unit * per_call_mean_ms)
        .collect();
    let mut rng = SplitMix64(seed ^ 0xE22A_0001);
    let draws = 2000usize;
    let mut saving_sum = 0.0f64;
    for _ in 0..draws {
        let k = batch_sizes[(rng.next_u64() % batch_sizes.len() as u64) as usize] as usize;
        let mut sum = 0.0f64;
        let mut max = 0.0f64;
        for _ in 0..k.max(1) {
            let d = shape[(rng.next_u64() % shape.len() as u64) as usize];
            sum += d;
            if d > max {
                max = d;
            }
        }
        saving_sum += sum - max;
    }
    let expected_saving = saving_sum / draws as f64;
    let expected_round_wall = model_send_per_tool_round_ms + per_call_mean_ms;
    if expected_round_wall <= 0.0 {
        None
    } else {
        Some(expected_saving / expected_round_wall)
    }
}

// ---------------------------------------------------------------------------
// Generic-JSON projection (design §1.1 decoding rule): unknown
// fields ignored, never `deny_unknown_fields`. A file that is
// not a JSON object, lacks `run_id`, or lacks
// `finder_lane_usage_responses` is `parse_excluded`, never fatal.
// ---------------------------------------------------------------------------

fn get_arr<'a>(value: &'a Value, key: &str) -> Vec<&'a Value> {
    value
        .as_object()
        .and_then(|obj| obj.get(key))
        .and_then(Value::as_array)
        .map(|arr| arr.iter().collect())
        .unwrap_or_default()
}

fn get_str(value: &Value, key: &str) -> String {
    value
        .as_object()
        .and_then(|obj| obj.get(key))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn get_u64(value: &Value, key: &str) -> u64 {
    value
        .as_object()
        .and_then(|obj| obj.get(key))
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

/// `Some(v)` only when the key is present and numeric; absent or
/// JSON null reads as not-echoed (`None`), never as measured 0.
fn get_opt_u64(value: &Value, key: &str) -> Option<u64> {
    value.as_object()?.get(key)?.as_u64()
}

fn get_opt_str(value: &Value, key: &str) -> Option<String> {
    value
        .as_object()?
        .get(key)?
        .as_str()
        .map(ToString::to_string)
}

/// One projected per-response usage row (design §4.1 inputs).
/// Only the fields the estimators read are projected.
#[derive(Clone, Copy, Debug, Default)]
struct UsageRow {
    prompt_tokens: Option<u64>,
    cache_read: Option<u64>,
    cache_write: Option<u64>,
    input_uncached: Option<u64>,
    tool_calls: u32,
    http_attempts: u32,
    retry_sleep_ms: u64,
    prompt_prime_bytes: Option<u32>,
}

fn project_usage(value: &Value) -> Option<UsageRow> {
    if value.is_null() {
        return None;
    }
    // A non-object element is a malformed blind row, counted via
    // the blind bucket rather than failing the whole file.
    let obj = value.as_object()?;
    let get = |key: &str| obj.get(key).and_then(Value::as_u64);
    Some(UsageRow {
        prompt_tokens: get("prompt_tokens"),
        cache_read: get("cache_read"),
        cache_write: get("cache_write"),
        input_uncached: get("input_uncached"),
        tool_calls: obj
            .get("tool_calls")
            .and_then(Value::as_u64)
            .map_or(0, |v| {
                u32::try_from(v.min(u64::from(u32::MAX))).unwrap_or(u32::MAX)
            }),
        http_attempts: obj
            .get("http_attempts")
            .and_then(Value::as_u64)
            .map_or(0, |v| {
                u32::try_from(v.min(u64::from(u32::MAX))).unwrap_or(u32::MAX)
            }),
        retry_sleep_ms: get("retry_sleep_ms").unwrap_or(0),
        prompt_prime_bytes: obj
            .get("prompt_prime_bytes")
            .and_then(Value::as_u64)
            .map(|v| u32::try_from(v.min(u64::from(u32::MAX))).unwrap_or(u32::MAX)),
    })
}

/// Per-response cache classification (design §4.1), recomputed;
/// stamps are never trusted for the headline ratio.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RespClass {
    Measurable {
        prompt: u64,
        cache_read: u64,
        legs_present_sum: u64,
    },
    InvalidLegs,
    LegsOnly {
        legs_present_sum: u64,
    },
    BlindNone,
    BlindNoCacheRead,
}

fn legs_present_sum(row: &UsageRow) -> u64 {
    row.input_uncached
        .unwrap_or(0)
        .saturating_add(row.cache_read.unwrap_or(0))
        .saturating_add(row.cache_write.unwrap_or(0))
}

fn classify(row: Option<&UsageRow>) -> RespClass {
    let Some(row) = row else {
        return RespClass::BlindNone;
    };
    let legs = legs_present_sum(row);
    let any_leg =
        row.input_uncached.is_some() || row.cache_read.is_some() || row.cache_write.is_some();
    match (row.cache_read, row.prompt_tokens) {
        (Some(read), Some(prompt)) if prompt > 0 && read <= prompt => RespClass::Measurable {
            prompt,
            cache_read: read,
            legs_present_sum: legs,
        },
        (Some(_), _) => RespClass::InvalidLegs,
        (None, None) if any_leg => RespClass::LegsOnly {
            legs_present_sum: legs,
        },
        (None, _) => RespClass::BlindNoCacheRead,
    }
}

/// Token sums for one stage matrix (finder / verifier / synth).
#[derive(Clone, Copy, Debug, Default)]
struct CacheSums {
    all_sends: u64,
    measurable: u64,
    invalid_legs: u64,
    legs_only: u64,
    blind_none: u64,
    blind_no_cache_read: u64,
    subset_mismatch: u64,
    measurable_cache_read: u64,
    measurable_prompt: u64,
    legs_cache_read: u64,
    legs_denom: u64,
    /// Both-present sums including invalid rows, for the
    /// disjoint-legs provider-shape anomaly check (design §4.1:
    /// the headline R over measurable rows cannot exceed 1 by
    /// construction, so the anomaly is read off the raw sums).
    anomaly_cache_read: u64,
    anomaly_prompt: u64,
}

impl CacheSums {
    fn add(&mut self, row: Option<&UsageRow>) {
        self.all_sends += 1;
        if let Some(row) = row {
            if let (Some(read), Some(prompt)) = (row.cache_read, row.prompt_tokens) {
                self.anomaly_cache_read = self.anomaly_cache_read.saturating_add(read);
                self.anomaly_prompt = self.anomaly_prompt.saturating_add(prompt);
            }
        }
        match classify(row) {
            RespClass::Measurable {
                prompt,
                cache_read,
                legs_present_sum,
            } => {
                self.measurable += 1;
                if legs_present_sum != prompt {
                    self.subset_mismatch += 1;
                }
                self.measurable_cache_read = self.measurable_cache_read.saturating_add(cache_read);
                self.measurable_prompt = self.measurable_prompt.saturating_add(prompt);
                self.legs_cache_read = self.legs_cache_read.saturating_add(cache_read);
                self.legs_denom = self.legs_denom.saturating_add(legs_present_sum);
            }
            RespClass::InvalidLegs => self.invalid_legs += 1,
            RespClass::LegsOnly { legs_present_sum } => {
                self.legs_only += 1;
                self.legs_denom = self.legs_denom.saturating_add(legs_present_sum);
            }
            RespClass::BlindNone => self.blind_none += 1,
            RespClass::BlindNoCacheRead => self.blind_no_cache_read += 1,
        }
    }

    /// Headline R: token-weighted share of prompt served from
    /// prefix cache over measurable responses (design §4.1).
    fn headline_ratio(&self) -> Option<f64> {
        if self.measurable_prompt == 0 {
            None
        } else {
            Some(self.measurable_cache_read as f64 / self.measurable_prompt as f64)
        }
    }

    /// Present-legs sensitivity column R_legs (never gates).
    fn legs_ratio(&self) -> Option<f64> {
        if self.legs_denom == 0 {
            None
        } else {
            Some(self.legs_cache_read as f64 / self.legs_denom as f64)
        }
    }

    fn coverage(&self) -> Option<f64> {
        if self.all_sends == 0 {
            None
        } else {
            Some(self.measurable as f64 / self.all_sends as f64)
        }
    }

    fn ratio_anomaly(&self) -> bool {
        self.anomaly_prompt > 0 && self.anomaly_cache_read > self.anomaly_prompt
    }
}

#[derive(Clone, Debug)]
struct LaneStats {
    rounds_run: u64,
    executed_calls: u64,
    cache_read_stamp: Option<u64>,
    input_leg_stamp: Option<u64>,
    tool_exec_ms: Option<u64>,
    model_send_ms: Option<u64>,
    batch_saving_ms: Option<u64>,
    tool_rounds: u64,
}

fn project_lane_stats(value: &Value) -> LaneStats {
    LaneStats {
        rounds_run: get_u64(value, "rounds_run"),
        executed_calls: get_u64(value, "executed_calls"),
        cache_read_stamp: get_opt_u64(value, "cache_read_tokens"),
        input_leg_stamp: get_opt_u64(value, "input_leg_tokens"),
        tool_exec_ms: get_opt_u64(value, "tool_exec_ms"),
        model_send_ms: get_opt_u64(value, "model_send_ms"),
        batch_saving_ms: get_opt_u64(value, "batch_saving_ms"),
        tool_rounds: get_u64(value, "tool_rounds"),
    }
}

#[derive(Clone, Debug)]
struct ProjectedLane {
    lane_id: String,
    model_used: String,
    /// Projected responses in capture order (`None` = blind row).
    responses: Vec<Option<UsageRow>>,
    /// Raw elements for the lane-concat cross-check (§3.4).
    raw_responses: Vec<Value>,
    stats: Option<LaneStats>,
    /// Per-lane system hash when a future slice stamps it.
    system_message_sha256: String,
    /// True when the lane arrived via a usage row (launched);
    /// stats-only lanes never launched a send split.
    launched_usage: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Bucket {
    B0,
    B1,
    B2,
    B3,
    Unstamped,
}

impl Bucket {
    fn as_str(self) -> &'static str {
        match self {
            Self::B0 => "B0",
            Self::B1 => "B1",
            Self::B2 => "B2",
            Self::B3 => "B3",
            Self::Unstamped => "unstamped",
        }
    }
}

/// Production bucket edges (`LoopBudgets::bucketed` in
/// `src/review/engine/loop.rs`): B0 F≤5∧C≤250; else B1
/// F≤15∧C≤1500; else B2 F≤60∧C≤6000; else B3. Zero prep facts
/// (partial captures) read `unstamped`, never B0-by-default.
fn bucket_of(reviewable_files: u64, total_churn: u64, changed_files: u64) -> Bucket {
    if changed_files == 0 && reviewable_files == 0 && total_churn == 0 {
        return Bucket::Unstamped;
    }
    if reviewable_files <= 5 && total_churn <= 250 {
        Bucket::B0
    } else if reviewable_files <= 15 && total_churn <= 1500 {
        Bucket::B1
    } else if reviewable_files <= 60 && total_churn <= 6000 {
        Bucket::B2
    } else {
        Bucket::B3
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ClusterBucket {
    Zero,
    OneToTwo,
    ThreeToNine,
    TenToTwentyFour,
    TwentyFivePlus,
}

impl ClusterBucket {
    fn from_count(n: usize) -> Self {
        match n {
            0 => Self::Zero,
            1..=2 => Self::OneToTwo,
            3..=9 => Self::ThreeToNine,
            10..=24 => Self::TenToTwentyFour,
            _ => Self::TwentyFivePlus,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Zero => "0",
            Self::OneToTwo => "1-2",
            Self::ThreeToNine => "3-9",
            Self::TenToTwentyFour => "10-24",
            Self::TwentyFivePlus => "25+",
        }
    }
}

/// Lane ordinal from the shipped lane table (definition order,
/// never completion order). Unknown lanes take their capture
/// position and flag a table mismatch (design §2.7).
fn lane_ordinal(lane_id: &str, position: usize) -> (usize, bool) {
    let table = caduceus::review::engine::lanes::LANES;
    match table.iter().position(|def| def.id == lane_id) {
        Some(idx) => (idx, idx != position),
        None => (position, true),
    }
}

#[derive(Clone, Debug)]
struct ProjectedRun {
    run_id: String,
    started_ts: Option<i64>,
    finished_ts: Option<i64>,
    partial: bool,
    lanes: Vec<ProjectedLane>,
    route_echo: String,
    template_hash: String,
    prep_ms: Option<u64>,
    prep_listing_ms: Option<u64>,
    prep_fetch_ms: Option<u64>,
    verifier_ms: Option<u64>,
    synth_ms: Option<u64>,
    verifier_responses: Vec<Option<UsageRow>>,
    synth_responses: Vec<Option<UsageRow>>,
    cluster_count: usize,
    reviewable_files: u64,
    total_churn: u64,
    changed_files: u64,
    skip_lane_ids: Vec<String>,
    failure_lane_ids: Vec<String>,
    finder_concat_raw: Vec<Value>,
    capture_schema_version: u64,
    worker_binary_sha256: Option<String>,
    image_digest: Option<String>,
    image_repo_digest: Option<String>,
    image_pin_digest: Option<String>,
    execution_regime: Option<String>,
}

fn project_run(value: &Value) -> Option<ProjectedRun> {
    let obj = value.as_object()?;
    let run_id = obj
        .get("run_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?
        .to_string();
    let lane_usage_values = get_arr(value, "finder_lane_usage_responses");
    if !obj.contains_key("finder_lane_usage_responses") {
        return None;
    }
    let stats_values = get_arr(value, "finder_lane_loop_stats");
    // Pair lane usage and stats rows by lane id, never position
    // (the capture assembly precedent): a stats-less lane cannot
    // misattribute its stamps to a neighbour.
    let mut order: Vec<String> = Vec::new();
    let mut by_lane: BTreeMap<String, ProjectedLane> = BTreeMap::new();
    for entry in lane_usage_values.iter().copied() {
        let lane_id = get_str(entry, "lane");
        if by_lane.contains_key(&lane_id) {
            continue;
        }
        let raw = entry
            .as_object()
            .and_then(|o| o.get("usage_responses"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let responses = raw.iter().map(project_usage).collect();
        by_lane.insert(
            lane_id.clone(),
            ProjectedLane {
                lane_id: lane_id.clone(),
                model_used: get_str(entry, "model_used"),
                responses,
                raw_responses: raw,
                stats: None,
                system_message_sha256: String::new(),
                launched_usage: true,
            },
        );
        order.push(lane_id);
    }
    for entry in stats_values.iter().copied() {
        let lane_id = get_str(entry, "lane");
        let stats = project_lane_stats(entry);
        match by_lane.get_mut(&lane_id) {
            Some(lane) => {
                if lane.stats.is_none() {
                    lane.stats = Some(stats);
                }
            }
            None => {
                by_lane.insert(
                    lane_id.clone(),
                    ProjectedLane {
                        lane_id: lane_id.clone(),
                        model_used: String::new(),
                        responses: Vec::new(),
                        raw_responses: Vec::new(),
                        stats: Some(stats),
                        system_message_sha256: String::new(),
                        launched_usage: false,
                    },
                );
                order.push(lane_id);
            }
        }
    }
    // Per-lane system hashes, when present, ride the stats rows
    // in current captures' future shape; read defensively from
    // either row kind.
    for entry in stats_values.iter().chain(lane_usage_values.iter()) {
        let lane_id = get_str(entry, "lane");
        if let Some(hash) = get_opt_str(entry, "system_message_sha256") {
            if let Some(lane) = by_lane.get_mut(&lane_id) {
                if lane.system_message_sha256.is_empty() {
                    lane.system_message_sha256 = hash;
                }
            }
        }
    }
    let lanes: Vec<ProjectedLane> = order.iter().filter_map(|id| by_lane.remove(id)).collect();
    let verifier_responses: Vec<Option<UsageRow>> = get_arr(value, "verifier_usage_responses")
        .iter()
        .map(|v| project_usage(v))
        .collect();
    let synth_responses: Vec<Option<UsageRow>> = get_arr(value, "synth_usage_responses")
        .iter()
        .map(|v| project_usage(v))
        .collect();
    let changed_files = get_u64(value, "changed_files");
    let reviewable_files = get_u64(value, "reviewable_files");
    let total_churn = get_u64(value, "total_churn");
    let synth_outcome_absent = obj.get("synth_outcome").is_none_or(|v| v.is_null());
    let partial = synth_outcome_absent
        && verifier_responses.is_empty()
        && changed_files == 0
        && reviewable_files == 0
        && total_churn == 0;
    let skip_lane_ids = get_arr(value, "lane_skips")
        .iter()
        .map(|v| get_str(v, "lane"))
        .collect();
    let failure_lane_ids = get_arr(value, "lane_failures")
        .iter()
        .map(|v| get_str(v, "lane"))
        .collect();
    let finder_concat_raw = obj
        .get("finder_usage_responses")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let cluster_count = get_arr(value, "clusters").len() + get_arr(value, "dropped").len();
    Some(ProjectedRun {
        run_id,
        started_ts: get_opt_str(value, "started_at").and_then(|s| parse_ts(&s)),
        finished_ts: get_opt_str(value, "finished_at").and_then(|s| parse_ts(&s)),
        partial,
        lanes,
        route_echo: get_str(value, "route_class"),
        template_hash: get_str(value, "system_template_sha256"),
        prep_ms: get_opt_u64(value, "prep_ms"),
        prep_listing_ms: get_opt_u64(value, "prep_listing_ms"),
        prep_fetch_ms: get_opt_u64(value, "prep_fetch_ms"),
        verifier_ms: get_opt_u64(value, "verifier_ms"),
        synth_ms: get_opt_u64(value, "synth_ms"),
        verifier_responses,
        synth_responses,
        cluster_count,
        reviewable_files,
        total_churn,
        changed_files,
        skip_lane_ids,
        failure_lane_ids,
        finder_concat_raw,
        capture_schema_version: get_u64(value, "capture_schema_version"),
        worker_binary_sha256: get_opt_str(value, "worker_binary_sha256").filter(|s| !s.is_empty()),
        image_digest: get_opt_str(value, "image_digest").filter(|s| !s.is_empty()),
        image_repo_digest: get_opt_str(value, "image_repo_digest").filter(|s| !s.is_empty()),
        image_pin_digest: get_opt_str(value, "image_pin_digest").filter(|s| !s.is_empty()),
        execution_regime: get_opt_str(value, "execution_regime").filter(|s| !s.is_empty()),
    })
}

/// Unanimous lane model, or `None` for mixed-model runs.
/// Stats-only lanes carry no model and do not vote.
fn unanimous_model(run: &ProjectedRun) -> Option<String> {
    let mut models: BTreeSet<&str> = BTreeSet::new();
    for lane in &run.lanes {
        if !lane.launched_usage {
            continue;
        }
        models.insert(lane.model_used.as_str());
    }
    match models.len() {
        0 => Some("model_unknown".to_string()),
        1 => Some(models.into_iter().next().unwrap_or_default().to_string()),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Segmentation (design §2) and per-cell accumulation (§8 steps
// 4–6). Sufficient statistics accumulate only into full-key
// cells; no code path sums across an axis value into a verdict.
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct RunCellKey {
    pub engine_regime: String,
    pub route_class: String,
    pub model_id: String,
    pub system_template_sha256: String,
    pub diet_plateau: String,
}

fn segment_run(
    run: &ProjectedRun,
    timeline: &[RegimeEntry],
    stamps: &[i64],
    model_id: &str,
) -> RunCellKey {
    let entry = timeline_lookup(timeline, stamps, run.started_ts);
    let engine = entry
        .map(|e| e.engine_regime.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unsegmented".to_string());
    let route = if !run.route_echo.is_empty() {
        run.route_echo.clone()
    } else {
        entry
            .map(|e| e.route_class.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "route_unknown".to_string())
    };
    let diet = entry
        .map(|e| e.diet_plateau.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unsegmented".to_string());
    let template = if run.template_hash.is_empty() {
        "hash_unavailable".to_string()
    } else {
        run.template_hash.clone()
    };
    RunCellKey {
        engine_regime: engine,
        route_class: route,
        model_id: model_id.to_string(),
        system_template_sha256: template,
        diet_plateau: diet,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EchoState {
    Exact,
    Partial,
    NoEcho,
}

#[derive(Clone, Copy, Debug)]
struct TimingRec {
    tool_ms: Option<u64>,
    wall_ms: Option<u64>,
    saving_ms: Option<u64>,
    tool_rounds: u64,
    executed_calls: u64,
    rounds_run: u64,
}

impl TimingRec {
    fn echo_state(&self, n_lanes: usize) -> EchoState {
        if n_lanes == 0 {
            return EchoState::NoEcho;
        }
        if self.tool_ms.is_some() && self.wall_ms.is_some() && self.saving_ms.is_some() {
            EchoState::Exact
        } else if self.tool_ms.is_some() || self.wall_ms.is_some() || self.saving_ms.is_some() {
            EchoState::Partial
        } else {
            EchoState::NoEcho
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct PrepRec {
    prep_ms: u64,
    fetch_ms: u64,
    listing_ms: u64,
    run_wall_ms: u64,
}

#[derive(Clone, Copy, Debug)]
struct TailRec {
    verifier_ms: u64,
    synth_ms: u64,
}

#[derive(Clone, Debug)]
struct RunRec {
    run_id: String,
    bucket: Bucket,
    started_ts: Option<i64>,
    partial: bool,
    timing: TimingRec,
    echo: EchoState,
    prep: Option<PrepRec>,
    tail: Option<TailRec>,
    cluster_bucket: ClusterBucket,
    verifier_sends_non_none: usize,
    retry_sleep_sum: u64,
    worker_binary_sha256: Option<String>,
    execution_regime: Option<String>,
}

#[derive(Clone, Debug)]
struct LaneAccum {
    lane_id: String,
    ordinal: usize,
    system_message_sha256: String,
    launched: usize,
    first_measurable: usize,
    first_blind: usize,
    first_invalid: usize,
    first_no_response: usize,
    skipped: usize,
    failed: usize,
    first_cache_read: Vec<u64>,
    first_prompt: Vec<u64>,
    first_prime_bytes: Vec<u64>,
    /// (started_ts, first cache_read, first prompt, kind) per
    /// first-response event: 0 measurable, 1 blind, 2 invalid.
    /// Carries timestamps so cache-family expiry (§7.3) can
    /// filter the H2 Δ groups and blind rates per run.
    first_events: Vec<(Option<i64>, u64, u64, u8)>,
}

impl LaneAccum {
    fn new(lane_id: String, ordinal: usize, hash: String) -> Self {
        Self {
            lane_id,
            ordinal,
            system_message_sha256: hash,
            launched: 0,
            first_measurable: 0,
            first_blind: 0,
            first_invalid: 0,
            first_no_response: 0,
            skipped: 0,
            failed: 0,
            first_cache_read: Vec::new(),
            first_prompt: Vec::new(),
            first_prime_bytes: Vec::new(),
            first_events: Vec::new(),
        }
    }

    fn blind_first_rate(&self) -> Option<f64> {
        let denom = self.first_measurable + self.first_blind + self.first_invalid;
        if denom == 0 {
            None
        } else {
            Some(self.first_blind as f64 / denom as f64)
        }
    }
}

#[derive(Clone, Debug)]
struct CellAccum {
    key: RunCellKey,
    runs: Vec<RunRec>,
    finder: CacheSums,
    verifier: CacheSums,
    synth: CacheSums,
    batch_sizes: Vec<u32>,
    batch_zero_call: usize,
    batch_final_proxy: usize,
    retry_attempts_sum: u64,
    retry_attempts_rows: u64,
    retry_attempts_unknown_rows: u64,
    retry_sleep_sum: u64,
    stamp_mismatches: usize,
    concat_mismatches: usize,
    reconcile_violations: Vec<String>,
    lane_table_mismatch: bool,
    lanes: BTreeMap<(String, usize, String), LaneAccum>,
    schema_versions: BTreeMap<u64, usize>,
    provenance_unavailable: usize,
    provenance_timeline_mismatch: usize,
    worker_stamp_missing: usize,
    in_process_with_image_anomaly: usize,
    image_digests: BTreeMap<String, usize>,
    pin_matches: usize,
    pin_stamped: usize,
    straddle: bool,
}

impl CellAccum {
    fn new(key: RunCellKey) -> Self {
        Self {
            key,
            runs: Vec::new(),
            finder: CacheSums::default(),
            verifier: CacheSums::default(),
            synth: CacheSums::default(),
            batch_sizes: Vec::new(),
            batch_zero_call: 0,
            batch_final_proxy: 0,
            retry_attempts_sum: 0,
            retry_attempts_rows: 0,
            retry_attempts_unknown_rows: 0,
            retry_sleep_sum: 0,
            stamp_mismatches: 0,
            concat_mismatches: 0,
            reconcile_violations: Vec::new(),
            lane_table_mismatch: false,
            lanes: BTreeMap::new(),
            schema_versions: BTreeMap::new(),
            provenance_unavailable: 0,
            provenance_timeline_mismatch: 0,
            worker_stamp_missing: 0,
            in_process_with_image_anomaly: 0,
            image_digests: BTreeMap::new(),
            pin_matches: 0,
            pin_stamped: 0,
            straddle: false,
        }
    }

    fn lane_mut(&mut self, lane_id: &str, ordinal: usize, hash: &str) -> &mut LaneAccum {
        self.lanes
            .entry((lane_id.to_string(), ordinal, hash.to_string()))
            .or_insert_with(|| LaneAccum::new(lane_id.to_string(), ordinal, hash.to_string()))
    }
}

/// Recomputed per-lane cache-leg sums (design §4.3 cross-check
/// against the stamped aggregates; present legs only).
fn recomputed_lane_legs(lane: &ProjectedLane) -> (u64, u64) {
    let mut read = 0u64;
    let mut legs = 0u64;
    for row in lane.responses.iter().filter_map(|r| r.as_ref()) {
        read = read.saturating_add(row.cache_read.unwrap_or(0));
        legs = legs.saturating_add(legs_present_sum(row));
    }
    (read, legs)
}

/// Accumulate one segmented run. Returns whether the run hits
/// a zero-denominator timing pair (counted in accounting) and
/// its echo state.
fn accumulate_run(cell: &mut CellAccum, run: &ProjectedRun, bucket: Bucket) -> (bool, EchoState) {
    // Timing sums: each aggregate is Some only when every lane
    // row echoes it (design §1.3 presence rule; None is never 0,
    // except echoed Some(0) which sums legitimately).
    let n_lanes = run.lanes.len();
    let sum_all = |pick: &dyn Fn(&LaneStats) -> Option<u64>| -> Option<u64> {
        if n_lanes == 0 {
            return None;
        }
        let mut total = 0u64;
        for lane in &run.lanes {
            let stats = lane.stats.as_ref()?;
            total = total.saturating_add(pick(stats)?);
        }
        Some(total)
    };
    let tool_ms = sum_all(&|s| s.tool_exec_ms);
    let model_ms = sum_all(&|s| s.model_send_ms);
    let saving_ms = sum_all(&|s| s.batch_saving_ms);
    let wall_ms = match (tool_ms, model_ms) {
        (Some(tool), Some(model)) => Some(tool.saturating_add(model)),
        _ => None,
    };
    let timing = TimingRec {
        tool_ms,
        wall_ms,
        saving_ms,
        tool_rounds: run
            .lanes
            .iter()
            .filter_map(|l| l.stats.as_ref().map(|s| s.tool_rounds))
            .sum(),
        executed_calls: run
            .lanes
            .iter()
            .filter_map(|l| l.stats.as_ref().map(|s| s.executed_calls))
            .sum(),
        rounds_run: run
            .lanes
            .iter()
            .filter_map(|l| l.stats.as_ref().map(|s| s.rounds_run))
            .sum(),
    };
    let zero_denominator = wall_ms == Some(0) && (tool_ms.is_some() || saving_ms.is_some());

    let prep = match (
        run.prep_ms,
        run.prep_listing_ms,
        run.prep_fetch_ms,
        wall_ms,
        run.verifier_ms,
        run.synth_ms,
    ) {
        (Some(prep), Some(listing), Some(fetch), Some(wall), Some(verifier), Some(synth)) => {
            Some(PrepRec {
                prep_ms: prep,
                fetch_ms: fetch,
                listing_ms: listing,
                run_wall_ms: prep
                    .saturating_add(wall)
                    .saturating_add(verifier)
                    .saturating_add(synth),
            })
        }
        _ => None,
    };
    let tail = match (run.verifier_ms, run.synth_ms) {
        (Some(verifier), Some(synth)) => Some(TailRec {
            verifier_ms: verifier,
            synth_ms: synth,
        }),
        _ => None,
    };

    // Cache matrices + batch distribution + retry accounting.
    let mut concat_raw: Vec<Value> = Vec::new();
    let mut run_retry_sleep_sum = 0u64;
    for (position, lane) in run.lanes.iter().enumerate() {
        concat_raw.extend(lane.raw_responses.iter().cloned());
        for row in &lane.responses {
            cell.finder.add(row.as_ref());
        }
        let mut last_some_tool_calls: Option<u32> = None;
        for row in lane.responses.iter().filter_map(|r| r.as_ref()) {
            if row.tool_calls >= 1 {
                cell.batch_sizes.push(row.tool_calls);
            } else {
                cell.batch_zero_call += 1;
            }
            last_some_tool_calls = Some(row.tool_calls);
            if row.http_attempts > 0 {
                cell.retry_attempts_sum = cell
                    .retry_attempts_sum
                    .saturating_add(u64::from(row.http_attempts));
                cell.retry_attempts_rows += 1;
            } else {
                cell.retry_attempts_unknown_rows += 1;
            }
            cell.retry_sleep_sum = cell.retry_sleep_sum.saturating_add(row.retry_sleep_ms);
            run_retry_sleep_sum = run_retry_sleep_sum.saturating_add(row.retry_sleep_ms);
        }
        if last_some_tool_calls == Some(0) {
            cell.batch_final_proxy += 1;
        }
        if let Some(stats) = &lane.stats {
            let (read, legs) = recomputed_lane_legs(lane);
            let read_mismatch = stats.cache_read_stamp.is_some_and(|stamp| stamp != read);
            let legs_mismatch = stats.input_leg_stamp.is_some_and(|stamp| stamp != legs);
            if read_mismatch || legs_mismatch {
                cell.stamp_mismatches += 1;
            }
        }
        let (ordinal, mismatch) = lane_ordinal(&lane.lane_id, position);
        if mismatch {
            cell.lane_table_mismatch = true;
        }
        let accum = cell.lane_mut(&lane.lane_id, ordinal, &lane.system_message_sha256);
        if lane.launched_usage {
            accum.launched += 1;
            match lane.responses.first() {
                None => accum.first_no_response += 1,
                Some(first) => match classify(first.as_ref()) {
                    RespClass::Measurable {
                        prompt, cache_read, ..
                    } => {
                        accum.first_measurable += 1;
                        accum.first_cache_read.push(cache_read);
                        accum.first_prompt.push(prompt);
                        accum
                            .first_events
                            .push((run.started_ts, cache_read, prompt, 0));
                        if let Some(row) = first.as_ref() {
                            if let Some(prime) = row.prompt_prime_bytes {
                                accum.first_prime_bytes.push(u64::from(prime));
                            }
                        }
                    }
                    RespClass::InvalidLegs => {
                        accum.first_invalid += 1;
                        accum.first_events.push((run.started_ts, 0, 0, 2));
                    }
                    _ => {
                        accum.first_blind += 1;
                        accum.first_events.push((run.started_ts, 0, 0, 1));
                    }
                },
            }
        }
    }
    for row in &run.verifier_responses {
        cell.verifier.add(row.as_ref());
    }
    for row in &run.synth_responses {
        cell.synth.add(row.as_ref());
    }
    if concat_raw != run.finder_concat_raw {
        cell.concat_mismatches += 1;
    }
    // Skipped / failed lanes: counted from the capture arrays,
    // never invented as sends (design §4.4).
    for (idx, lane_id) in run.skip_lane_ids.iter().enumerate() {
        let (ordinal, _) = lane_ordinal(lane_id, CADUCEUS_LANE_FALLBACK_BASE + idx);
        if lane_id.is_empty() {
            continue;
        }
        cell.lane_mut(lane_id, ordinal, "").skipped += 1;
    }
    for (idx, lane_id) in run.failure_lane_ids.iter().enumerate() {
        let (ordinal, _) = lane_ordinal(lane_id, CADUCEUS_LANE_FALLBACK_BASE + idx);
        if lane_id.is_empty() {
            continue;
        }
        cell.lane_mut(lane_id, ordinal, "").failed += 1;
    }
    // Sum-of-parts reconciliation (design §3.4), concurrency-
    // corrected: finder lanes run concurrently, so their
    // walls overlap and a serial sum routinely exceeds the
    // run wall on healthy captures. The impossible-echo
    // bound is therefore per part — no single lane wall, and
    // neither serial tail stage, may exceed the run window —
    // plus the original serial-sum check in the single-lane
    // regime where the parts genuinely are sequential.
    // Prep precedes started_at and stays out of the comparison.
    if let (Some(start), Some(finish)) = (run.started_ts, run.finished_ts) {
        let total_ms = i128::from(finish.saturating_sub(start).max(0));
        let mut serial_parts: i128 = 0;
        let mut lanes_with_stats = 0usize;
        let mut impossible = false;
        for lane in &run.lanes {
            if let Some(stats) = &lane.stats {
                if let (Some(tool), Some(model)) = (stats.tool_exec_ms, stats.model_send_ms) {
                    let lane_wall = i128::from(tool).saturating_add(i128::from(model));
                    serial_parts += lane_wall;
                    lanes_with_stats += 1;
                    if lane_wall > total_ms {
                        impossible = true;
                    }
                }
            }
        }
        if let Some(v) = run.verifier_ms {
            serial_parts += i128::from(v);
            if i128::from(v) > total_ms {
                impossible = true;
            }
        }
        if let Some(s) = run.synth_ms {
            serial_parts += i128::from(s);
            if i128::from(s) > total_ms {
                impossible = true;
            }
        }
        if impossible || (lanes_with_stats <= 1 && serial_parts > total_ms) {
            cell.reconcile_violations.push(run.run_id.clone());
        }
    }
    // PR-H5a full (AGG-1..7): provenance is read as stamped,
    // never recomputed. Absent binary joins the
    // provenance_unavailable cohort; a stamped regime that
    // contradicts the timeline segment is a mismatch (the
    // run still accumulates; the cohort count surfaces it);
    // image fields cross-tabulate per cell, never key it.
    *cell
        .schema_versions
        .entry(run.capture_schema_version)
        .or_insert(0) += 1;
    let stamped_regime = run.execution_regime.as_deref();
    let effective_regime = stamped_regime.unwrap_or(cell.key.engine_regime.as_str());
    let image_present = run.image_digest.is_some()
        || run.image_repo_digest.is_some()
        || run.image_pin_digest.is_some();
    if run.worker_binary_sha256.is_none() {
        cell.provenance_unavailable += 1;
        if effective_regime == "oci_binary" && image_present {
            cell.worker_stamp_missing += 1;
        }
    }
    if effective_regime == "in_process" && image_present {
        cell.in_process_with_image_anomaly += 1;
    }
    if let Some(regime) = stamped_regime {
        if cell.key.engine_regime != "unsegmented" && regime != cell.key.engine_regime {
            cell.provenance_timeline_mismatch += 1;
        }
    }
    if let Some(digest) = &run.image_digest {
        *cell.image_digests.entry(digest.clone()).or_insert(0) += 1;
    }
    if let (Some(repo), Some(pin)) = (&run.image_repo_digest, &run.image_pin_digest) {
        cell.pin_stamped += 1;
        let suffix = repo.rsplit_once('@').map(|(_, rest)| rest);
        if suffix.is_some_and(|rest| rest.eq_ignore_ascii_case(pin)) {
            cell.pin_matches += 1;
        }
    }
    let echo = timing.echo_state(n_lanes);
    cell.runs.push(RunRec {
        run_id: run.run_id.clone(),
        bucket,
        started_ts: run.started_ts,
        partial: run.partial,
        timing,
        echo,
        prep,
        tail,
        cluster_bucket: ClusterBucket::from_count(run.cluster_count),
        verifier_sends_non_none: run
            .verifier_responses
            .iter()
            .filter(|r| r.is_some())
            .count(),
        retry_sleep_sum: run_retry_sleep_sum,
        worker_binary_sha256: run.worker_binary_sha256.clone(),
        execution_regime: run.execution_regime.clone(),
    });
    (zero_denominator, echo)
}

/// Ordinal base for skip/fail-only unknown lanes (after the
/// shipped table); known lanes resolve to their table index.
const CADUCEUS_LANE_FALLBACK_BASE: usize = 1000;

// ---------------------------------------------------------------------------
// Estimators (design §3, §6). Ratio-of-sums over runs is the only
// gating aggregation; medians are continuity descriptives.
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, Serialize)]
pub struct RatioStat {
    pub point: Option<f64>,
    pub ci_lo: Option<f64>,
    pub ci_hi: Option<f64>,
    pub n: usize,
    pub zero_denominator: usize,
}

/// Bootstrap replicates for a ratio-of-sums statistic over runs
/// (design §6): resample runs with replacement, `idx =
/// next_u64() % n`, fresh stream per call so (cell, statistic)
/// results are independent of iteration order. Runs are sorted
/// by `run_id` by the collectors.
fn ratio_replicates(pairs: &[(u64, u64)], seed: u64, replicates: usize) -> Vec<f64> {
    let eligible: Vec<&(u64, u64)> = pairs.iter().filter(|pair| pair.1 > 0).collect();
    if eligible.is_empty() || replicates == 0 {
        return Vec::new();
    }
    let n = eligible.len() as u64;
    let mut rng = SplitMix64(seed);
    let mut out = Vec::with_capacity(replicates);
    for _ in 0..replicates {
        let mut num = 0u64;
        let mut den = 0u64;
        for _ in 0..eligible.len() {
            let idx = (rng.next_u64() % n) as usize;
            num = num.saturating_add(eligible[idx].0);
            den = den.saturating_add(eligible[idx].1);
        }
        out.push(num as f64 / den as f64);
    }
    out
}

fn ratio_stat(pairs: &[(u64, u64)], seed: u64, replicates: usize) -> RatioStat {
    let zero_denominator = pairs.iter().filter(|pair| pair.1 == 0).count();
    let eligible: Vec<&(u64, u64)> = pairs.iter().filter(|pair| pair.1 > 0).collect();
    if eligible.is_empty() {
        return RatioStat {
            point: None,
            ci_lo: None,
            ci_hi: None,
            n: 0,
            zero_denominator,
        };
    }
    let num: u64 = eligible.iter().map(|p| p.0).sum();
    let den: u64 = eligible.iter().map(|p| p.1).sum();
    let point = num as f64 / den as f64;
    let mut reps = ratio_replicates(pairs, seed, replicates);
    reps.sort_by(|x, y| x.partial_cmp(y).expect("finite ratio"));
    let (lo, hi) = percentile_bounds(&reps);
    RatioStat {
        point: Some(point),
        ci_lo: Some(lo),
        ci_hi: Some(hi),
        n: eligible.len(),
        zero_denominator,
    }
}

/// Expiry eligibility (design §7.3): a run started before a
/// boundary instant is excluded from that boundary's estimator
/// family. Runs without a parseable start cannot be segmented
/// and are excluded whenever a boundary applies.
fn expiry_ok_ts(
    started_ts: Option<i64>,
    applies: AppliesTo,
    boundaries: &[(i64, AppliesTo)],
) -> bool {
    for (ts, family) in boundaries {
        if *family != applies {
            continue;
        }
        match started_ts {
            Some(start) if start >= *ts => {}
            _ => return false,
        }
    }
    true
}

fn expiry_eligible(run: &RunRec, applies: AppliesTo, boundaries: &[(i64, AppliesTo)]) -> bool {
    expiry_ok_ts(run.started_ts, applies, boundaries)
}

fn s_pairs(
    cell: &CellAccum,
    applies_filter: bool,
    boundaries: &[(i64, AppliesTo)],
) -> Vec<(u64, u64)> {
    let mut runs: Vec<&RunRec> = cell.runs.iter().collect();
    runs.sort_by(|a, b| a.run_id.cmp(&b.run_id));
    runs.into_iter()
        .filter(|run| !applies_filter || expiry_eligible(run, AppliesTo::ToolWall, boundaries))
        .filter_map(|run| match (run.timing.tool_ms, run.timing.wall_ms) {
            (Some(tool), Some(wall)) => Some((tool, wall)),
            _ => None,
        })
        .collect()
}

fn x_pairs(
    cell: &CellAccum,
    applies_filter: bool,
    boundaries: &[(i64, AppliesTo)],
) -> Vec<(u64, u64)> {
    let mut runs: Vec<&RunRec> = cell.runs.iter().collect();
    runs.sort_by(|a, b| a.run_id.cmp(&b.run_id));
    runs.into_iter()
        .filter(|run| !applies_filter || expiry_eligible(run, AppliesTo::ToolWall, boundaries))
        .filter_map(|run| match (run.timing.saving_ms, run.timing.wall_ms) {
            (Some(saving), Some(wall)) => Some((saving, wall)),
            _ => None,
        })
        .collect()
}

fn t_pairs(
    cell: &CellAccum,
    bucket: ClusterBucket,
    applies_filter: bool,
    boundaries: &[(i64, AppliesTo)],
) -> Vec<(u64, u64)> {
    let mut runs: Vec<&RunRec> = cell.runs.iter().collect();
    runs.sort_by(|a, b| a.run_id.cmp(&b.run_id));
    runs.into_iter()
        .filter(|run| run.cluster_bucket == bucket)
        .filter(|run| !applies_filter || expiry_eligible(run, AppliesTo::Verifier, boundaries))
        .filter_map(|run| {
            run.tail
                .map(|tail| (tail.verifier_ms, tail.verifier_ms + tail.synth_ms))
        })
        .collect()
}

fn prep_pairs(cell: &CellAccum, bucket_filter: Option<Bucket>, fetch: bool) -> Vec<(u64, u64)> {
    let mut runs: Vec<&RunRec> = cell.runs.iter().collect();
    runs.sort_by(|a, b| a.run_id.cmp(&b.run_id));
    runs.into_iter()
        .filter(|run| bucket_filter.is_none_or(|b| b == run.bucket))
        .filter_map(|run| {
            run.prep.map(|prep| {
                if fetch {
                    (prep.fetch_ms, prep.run_wall_ms)
                } else {
                    (prep.listing_ms, prep.run_wall_ms)
                }
            })
        })
        .collect()
}

fn median_share(cell: &CellAccum) -> Option<f64> {
    let shares: Vec<f64> = cell
        .runs
        .iter()
        .filter_map(|run| match (run.timing.tool_ms, run.timing.wall_ms) {
            (Some(tool), Some(wall)) if wall > 0 => Some(tool as f64 / wall as f64),
            _ => None,
        })
        .collect();
    median(&shares)
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct BatchReport {
    pub n_tool_bearing: usize,
    pub median: Option<f64>,
    pub p95: Option<f64>,
    pub max: Option<u32>,
    pub mean_tool_bearing: Option<f64>,
    pub batch1_share: Option<f64>,
    pub hist_1: usize,
    pub hist_2: usize,
    pub hist_3: usize,
    pub hist_4: usize,
    pub hist_5plus: usize,
    /// Legacy continuity mean executed_calls/rounds_run over
    /// the cell (labelled biased; never gates — design §3.3).
    pub legacy_mean_executed_per_round: Option<f64>,
    pub batch_coverage: Option<f64>,
    pub zero_call_count: usize,
    pub final_pass_proxy_count: usize,
}

fn batch_report(cell: &CellAccum) -> BatchReport {
    let sizes: Vec<f64> = cell.batch_sizes.iter().map(|s| f64::from(*s)).collect();
    let mut sorted = sizes.clone();
    sorted.sort_by(|x, y| x.partial_cmp(y).expect("finite"));
    let n = sizes.len();
    let ones = cell.batch_sizes.iter().filter(|s| **s == 1).count();
    let executed: u64 = cell.runs.iter().map(|r| r.timing.executed_calls).sum();
    let rounds: u64 = cell.runs.iter().map(|r| r.timing.rounds_run).sum();
    let responses_with_usage = cell.finder.all_sends.saturating_sub(cell.finder.blind_none);
    BatchReport {
        n_tool_bearing: n,
        median: median(&sizes),
        p95: percentile(&sorted, 0.95),
        max: cell.batch_sizes.iter().max().copied(),
        mean_tool_bearing: mean(&sizes),
        batch1_share: if n == 0 {
            None
        } else {
            Some(ones as f64 / n as f64)
        },
        hist_1: cell.batch_sizes.iter().filter(|s| **s == 1).count(),
        hist_2: cell.batch_sizes.iter().filter(|s| **s == 2).count(),
        hist_3: cell.batch_sizes.iter().filter(|s| **s == 3).count(),
        hist_4: cell.batch_sizes.iter().filter(|s| **s == 4).count(),
        hist_5plus: cell.batch_sizes.iter().filter(|s| **s >= 5).count(),
        legacy_mean_executed_per_round: if rounds == 0 {
            None
        } else {
            Some(executed as f64 / rounds as f64)
        },
        batch_coverage: if cell.finder.all_sends == 0 {
            None
        } else {
            Some(responses_with_usage as f64 / cell.finder.all_sends as f64)
        },
        zero_call_count: cell.batch_zero_call,
        final_pass_proxy_count: cell.batch_final_proxy,
    }
}

// ---------------------------------------------------------------------------
// Report model (design §8.3 sidecar + §5 N-table). One verdict
// per gate owner (§7.2); aggregates only — no titles, evidence,
// prompts, or row content ever enter this structure.
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize)]
pub struct Accounting {
    pub files_seen: usize,
    pub parse_excluded: usize,
    pub duplicate_run_id: usize,
    pub mixed_model_excluded: usize,
    pub partial_captures: usize,
    pub complete_captures: usize,
    pub partial_in_cells: usize,
    pub complete_in_cells: usize,
    pub zero_denominator_runs: usize,
    pub timing_partial_echo_runs: usize,
    pub timing_no_echo_runs: usize,
    pub skipped_lanes: usize,
    pub failed_lanes: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct CoverageEcho {
    pub coverage: Option<f64>,
    pub all_sends: u64,
    pub measurable: u64,
    pub blind_none: u64,
    pub usage_no_cache_read: u64,
    pub invalid_legs: u64,
    pub legs_only: u64,
    pub passes_floor: bool,
    pub passes_floor_080_sensitivity: bool,
    pub verifier_coverage: Option<f64>,
    pub synth_coverage: Option<f64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct TailBucketEcho {
    pub cluster_bucket: String,
    pub stat: RatioStat,
    pub median_verifier_ms: Option<f64>,
    pub verifier_sends_non_none: u64,
    pub verifier_ms_per_send: Option<f64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct PrepEcho {
    pub p_fetch: RatioStat,
    pub p_list: RatioStat,
    pub p_fetch_b2b3: RatioStat,
    pub residual_ms_total: i64,
    pub n_prep_runs: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct RetryEcho {
    pub attempts_per_response: Option<f64>,
    pub attempts_rows: u64,
    pub unknown_attempt_rows: u64,
    pub retry_sleep_share: Option<f64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct EstimatorsEcho {
    pub e1_tool_wall_share: RatioStat,
    pub median_share_descriptive: Option<f64>,
    pub e2_expected_saving: RatioStat,
    pub e2_modelled_point: Option<f64>,
    pub mean_saving_ms_per_tool_round: Option<f64>,
    pub e3_batch: BatchReport,
    pub e4_cache_ratio: Option<f64>,
    pub e4_legs_ratio_sensitivity: Option<f64>,
    pub e7_verifier_tail: Vec<TailBucketEcho>,
    pub e8a_prep: PrepEcho,
    pub e8b_retry: RetryEcho,
}

#[derive(Clone, Debug, Serialize)]
pub struct CellReport {
    #[serde(flatten)]
    pub key: RunCellKey,
    pub bucket_counts: BTreeMap<String, usize>,
    pub n_runs: usize,
    pub n_partial: usize,
    pub n_lane_runs: usize,
    pub n_sends: u64,
    pub n_measurable: u64,
    pub n_timing_runs: usize,
    pub n_tool_rounds: u64,
    pub attributable_wall_ms: u64,
    pub coverage: CoverageEcho,
    pub echo_state: String,
    pub flags: Vec<String>,
    pub capture_schema_versions: BTreeMap<u64, usize>,
    pub provenance_unavailable: usize,
    pub provenance_timeline_mismatch: usize,
    pub worker_stamp_missing: usize,
    pub in_process_with_image_anomaly: usize,
    pub image_digest_mode: Option<String>,
    pub image_digest_distinct: usize,
    pub pin_match_rate: Option<f64>,
    pub suppressed: bool,
    pub estimators: EstimatorsEcho,
}

#[derive(Clone, Debug, Serialize)]
pub struct LaneCellReport {
    #[serde(flatten)]
    pub key: RunCellKey,
    pub lane_id: String,
    pub lane_ordinal: usize,
    pub system_message_sha256: String,
    pub n_launched: usize,
    pub first_measurable: usize,
    pub first_blind: usize,
    pub first_invalid: usize,
    pub first_no_response: usize,
    pub blind_first_rate: Option<f64>,
    pub first_cache_read_median: Option<f64>,
    pub first_cache_read_mean: Option<f64>,
    pub first_prompt_median: Option<f64>,
    pub first_prime_bytes_median: Option<f64>,
    pub skipped: usize,
    pub failed: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct SweepEntry {
    pub threshold: f64,
    pub pass_ci_lower_bound: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct GateOutcome {
    pub gate: String,
    pub verdict: String,
    pub reason: Option<String>,
    pub cell: Option<RunCellKey>,
    pub stat: Option<f64>,
    pub ci_lo: Option<f64>,
    pub ci_hi: Option<f64>,
    pub threshold: Option<f64>,
    pub n: usize,
    pub point_pass_ci_straddle: bool,
    pub sweep: Vec<SweepEntry>,
    pub evidence: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct WindowEcho {
    pub min_started_at: Option<String>,
    pub max_finished_at: Option<String>,
    pub runs_per_day: BTreeMap<String, usize>,
}

#[derive(Clone, Debug, Serialize)]
pub struct AnomaliesEcho {
    pub reconcile_violation_run_ids: Vec<String>,
    pub concat_mismatch_runs: usize,
    pub lane_cache_stamp_mismatch_lanes: usize,
}

#[derive(Clone, Debug, Serialize)]
pub struct Report {
    pub gate_sha: String,
    pub timeline_sha256: String,
    pub timeline: Vec<RegimeEntry>,
    pub prereq_boundaries: Vec<PrereqBoundaryEcho>,
    pub seed: u64,
    pub bootstrap_b: usize,
    pub n_min_gate: usize,
    pub descriptive_floor: usize,
    pub coverage_floor: f64,
    pub cache_measurable_floor: usize,
    pub first_send_floor: usize,
    pub thresholds: GateThresholds,
    pub shape_axes: ShapeAxes,
    pub core_pack_tokens: Option<u64>,
    pub core_pack_bytes: Option<u64>,
    pub retention_days: Option<u32>,
    pub window: WindowEcho,
    pub accounting: Accounting,
    pub cells: Vec<CellReport>,
    pub lane_cells: Vec<LaneCellReport>,
    pub gates: Vec<GateOutcome>,
    pub lab: LabMechanics,
    pub prereq_notes: Vec<String>,
    pub ceiling_lines: Vec<String>,
    pub anomalies: AnomaliesEcho,
    pub provenance_straddle_digests: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct PrereqBoundaryEcho {
    pub effective_from: String,
    pub applies_to: String,
    pub reference: String,
}

impl Report {
    /// Structured sidecar (design §8.3). Non-finite CI sentinels
    /// are `None` here and serialise as JSON null, rendered
    /// `unmeasurable` in markdown.
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

fn applies_to_str(applies: AppliesTo) -> &'static str {
    match applies {
        AppliesTo::ToolWall => "tool_wall",
        AppliesTo::Cache => "cache",
        AppliesTo::Verifier => "verifier",
    }
}

fn fmt_ts(ts: i64) -> String {
    DateTime::<Utc>::from_timestamp_millis(ts)
        .map(|dt| dt.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_else(|| ts.to_string())
}

fn suppress(stat: &mut RatioStat, suppressed: bool) {
    if suppressed {
        stat.point = None;
        stat.ci_lo = None;
        stat.ci_hi = None;
    }
}

// ---------------------------------------------------------------------------
// Cell reports and gate verdicts (design §5, §7). Verdict words:
// build | arm | redesign | decline | unmeasurable:<reason>.
// B3 pass ⇒ `arm` (PR-H1-ON eligibility; the post-merge dogfood
// readout is owed outside this report). HP pass needs both legs:
// S post-H1 plus a positive PR-HP-SHADOW net (supplied via
// params); S alone passing yields `arm` pending the shadow leg.
// ---------------------------------------------------------------------------

fn modelled_for_cell(cell: &CellAccum, tap_durations: &[u64], seed: u64) -> Option<f64> {
    let mut tool_sum = 0u64;
    let mut executed_sum = 0u64;
    let mut model_sum = 0u64;
    let mut tool_rounds_sum = 0u64;
    for run in &cell.runs {
        if let (Some(tool), Some(wall)) = (run.timing.tool_ms, run.timing.wall_ms) {
            tool_sum = tool_sum.saturating_add(tool);
            executed_sum = executed_sum.saturating_add(run.timing.executed_calls);
            model_sum = model_sum.saturating_add(wall.saturating_sub(tool));
            tool_rounds_sum = tool_rounds_sum.saturating_add(run.timing.tool_rounds);
        }
    }
    if executed_sum == 0 || tool_rounds_sum == 0 {
        return None;
    }
    modelled_expected_saving_share(
        &cell.batch_sizes,
        tap_durations,
        tool_sum as f64 / executed_sum as f64,
        model_sum as f64 / tool_rounds_sum as f64,
        seed,
    )
}

fn build_cell_report(
    cell: &CellAccum,
    params: &AggregatorParams,
    boundaries: &[(i64, AppliesTo)],
    tap_durations: &[u64],
) -> CellReport {
    let suppressed = cell.runs.len() < params.descriptive_floor;
    let mut e1 = ratio_stat(
        &s_pairs(cell, false, boundaries),
        params.seed,
        params.bootstrap_b,
    );
    let mut e2 = ratio_stat(
        &x_pairs(cell, false, boundaries),
        params.seed,
        params.bootstrap_b,
    );
    let e2_modelled_point = if e2.point.is_none() {
        modelled_for_cell(cell, tap_durations, params.seed)
    } else {
        None
    };
    let (mut saving_sum, mut tool_rounds_sum) = (0u64, 0u64);
    for run in &cell.runs {
        if let Some(saving) = run.timing.saving_ms {
            saving_sum = saving_sum.saturating_add(saving);
            tool_rounds_sum = tool_rounds_sum.saturating_add(run.timing.tool_rounds);
        }
    }
    let mut tails: Vec<TailBucketEcho> = Vec::new();
    for cb in [
        ClusterBucket::Zero,
        ClusterBucket::OneToTwo,
        ClusterBucket::ThreeToNine,
        ClusterBucket::TenToTwentyFour,
        ClusterBucket::TwentyFivePlus,
    ] {
        let mut stat = ratio_stat(
            &t_pairs(cell, cb, false, boundaries),
            params.seed,
            params.bootstrap_b,
        );
        suppress(&mut stat, suppressed);
        let verifier_ms_values: Vec<f64> = cell
            .runs
            .iter()
            .filter(|r| r.cluster_bucket == cb)
            .filter_map(|r| r.tail.map(|t| t.verifier_ms as f64))
            .collect();
        let sends: u64 = u64::try_from(
            cell.runs
                .iter()
                .filter(|r| r.cluster_bucket == cb)
                .map(|r| r.verifier_sends_non_none)
                .sum::<usize>(),
        )
        .unwrap_or(u64::MAX);
        let verifier_total: u64 = cell
            .runs
            .iter()
            .filter(|r| r.cluster_bucket == cb)
            .filter_map(|r| r.tail.map(|t| t.verifier_ms))
            .sum();
        tails.push(TailBucketEcho {
            cluster_bucket: cb.as_str().to_string(),
            stat,
            median_verifier_ms: if suppressed {
                None
            } else {
                median(&verifier_ms_values)
            },
            verifier_sends_non_none: sends,
            verifier_ms_per_send: if sends == 0 {
                None
            } else {
                Some(verifier_total as f64 / sends as f64)
            },
        });
    }
    let prep_runs: Vec<&RunRec> = cell.runs.iter().filter(|r| r.prep.is_some()).collect();
    let residual: i64 = prep_runs
        .iter()
        .filter_map(|r| r.prep)
        .map(|p| p.prep_ms as i64 - p.listing_ms as i64 - p.fetch_ms as i64)
        .sum();
    let mut p_fetch = ratio_stat(
        &prep_pairs(cell, None, true),
        params.seed,
        params.bootstrap_b,
    );
    let mut p_list = ratio_stat(
        &prep_pairs(cell, None, false),
        params.seed,
        params.bootstrap_b,
    );
    // B2/B3-pooled fetch pairs in deterministic run_id order.
    let mut p_fetch_b2b3 = {
        let mut ordered: Vec<&RunRec> = cell.runs.iter().collect();
        ordered.sort_by(|a, b| a.run_id.cmp(&b.run_id));
        let pairs: Vec<(u64, u64)> = ordered
            .into_iter()
            .filter(|r| matches!(r.bucket, Bucket::B2 | Bucket::B3))
            .filter_map(|r| r.prep.map(|p| (p.fetch_ms, p.run_wall_ms)))
            .collect();
        ratio_stat(&pairs, params.seed, params.bootstrap_b)
    };
    suppress(&mut e1, suppressed);
    suppress(&mut e2, suppressed);
    suppress(&mut p_fetch, suppressed);
    suppress(&mut p_list, suppressed);
    suppress(&mut p_fetch_b2b3, suppressed);
    let mut bucket_counts: BTreeMap<String, usize> = BTreeMap::new();
    for run in &cell.runs {
        *bucket_counts
            .entry(run.bucket.as_str().to_string())
            .or_insert(0) += 1;
    }
    let echo_state =
        if cell.runs.iter().all(|r| r.echo == EchoState::Exact) && !cell.runs.is_empty() {
            "echoed"
        } else if cell.runs.iter().all(|r| r.echo == EchoState::NoEcho) {
            "no_echo"
        } else {
            "partial_echo"
        };
    let mut flags: Vec<String> = Vec::new();
    if !cell.reconcile_violations.is_empty() {
        flags.push("reconcile_violation".to_string());
    }
    if cell.finder.ratio_anomaly() || cell.finder.headline_ratio().is_some_and(|r| r > 1.0) {
        flags.push("ratio_anomaly".to_string());
    }
    if cell.finder.subset_mismatch > 0 {
        flags.push(format!("subset_mismatch_n={}", cell.finder.subset_mismatch));
    }
    if cell.lane_table_mismatch {
        flags.push("lane_table_mismatch".to_string());
    }
    if cell.provenance_timeline_mismatch > 0 {
        flags.push("provenance_timeline_mismatch".to_string());
    }
    if cell.straddle {
        flags.push("regime:straddle".to_string());
    }
    let model_send_total: u64 = cell
        .runs
        .iter()
        .filter_map(|r| match (r.timing.tool_ms, r.timing.wall_ms) {
            (Some(tool), Some(wall)) => Some(wall.saturating_sub(tool)),
            _ => None,
        })
        .sum();
    let retry_sleep_paired: u64 = cell
        .runs
        .iter()
        .filter(|r| r.timing.wall_ms.is_some())
        .map(|r| r.retry_sleep_sum)
        .sum();
    let coverage = cell.finder.coverage();
    CellReport {
        key: cell.key.clone(),
        bucket_counts,
        n_runs: cell.runs.len(),
        n_partial: cell.runs.iter().filter(|r| r.partial).count(),
        n_lane_runs: cell.lanes.values().map(|l| l.launched).sum(),
        n_sends: cell.finder.all_sends,
        n_measurable: cell.finder.measurable,
        n_timing_runs: cell
            .runs
            .iter()
            .filter(|r| r.timing.wall_ms.is_some())
            .count(),
        n_tool_rounds: cell.runs.iter().map(|r| r.timing.tool_rounds).sum(),
        attributable_wall_ms: cell.runs.iter().filter_map(|r| r.timing.wall_ms).sum(),
        coverage: CoverageEcho {
            coverage,
            all_sends: cell.finder.all_sends,
            measurable: cell.finder.measurable,
            blind_none: cell.finder.blind_none,
            usage_no_cache_read: cell.finder.blind_no_cache_read,
            invalid_legs: cell.finder.invalid_legs,
            legs_only: cell.finder.legs_only,
            passes_floor: coverage.is_some_and(|c| c >= params.coverage_floor),
            passes_floor_080_sensitivity: coverage.is_some_and(|c| c >= 0.80),
            verifier_coverage: cell.verifier.coverage(),
            synth_coverage: cell.synth.coverage(),
        },
        echo_state: echo_state.to_string(),
        flags,
        capture_schema_versions: cell.schema_versions.clone(),
        provenance_unavailable: cell.provenance_unavailable,
        provenance_timeline_mismatch: cell.provenance_timeline_mismatch,
        worker_stamp_missing: cell.worker_stamp_missing,
        in_process_with_image_anomaly: cell.in_process_with_image_anomaly,
        image_digest_mode: cell
            .image_digests
            .iter()
            .max_by(|a, b| a.1.cmp(b.1).then_with(|| b.0.cmp(a.0)))
            .map(|(digest, _)| digest.clone()),
        image_digest_distinct: cell.image_digests.len(),
        pin_match_rate: if cell.pin_stamped == 0 {
            None
        } else {
            Some(cell.pin_matches as f64 / cell.pin_stamped as f64)
        },
        suppressed,
        estimators: EstimatorsEcho {
            e1_tool_wall_share: e1,
            median_share_descriptive: if suppressed { None } else { median_share(cell) },
            e2_expected_saving: e2,
            e2_modelled_point: if suppressed { None } else { e2_modelled_point },
            mean_saving_ms_per_tool_round: if suppressed || tool_rounds_sum == 0 {
                None
            } else {
                Some(saving_sum as f64 / tool_rounds_sum as f64)
            },
            e3_batch: batch_report(cell),
            e4_cache_ratio: if suppressed {
                None
            } else {
                cell.finder.headline_ratio()
            },
            e4_legs_ratio_sensitivity: if suppressed {
                None
            } else {
                cell.finder.legs_ratio()
            },
            e7_verifier_tail: tails,
            e8a_prep: PrepEcho {
                p_fetch,
                p_list,
                p_fetch_b2b3,
                residual_ms_total: residual,
                n_prep_runs: prep_runs.len(),
            },
            e8b_retry: RetryEcho {
                attempts_per_response: if cell.retry_attempts_rows == 0 {
                    None
                } else {
                    Some(cell.retry_attempts_sum as f64 / cell.retry_attempts_rows as f64)
                },
                attempts_rows: cell.retry_attempts_rows,
                unknown_attempt_rows: cell.retry_attempts_unknown_rows,
                retry_sleep_share: if model_send_total == 0 {
                    None
                } else {
                    Some(retry_sleep_paired as f64 / model_send_total as f64)
                },
            },
        },
    }
}

fn primary_cell_key(
    cells: &BTreeMap<RunCellKey, CellAccum>,
    timeline: &[RegimeEntry],
) -> Option<RunCellKey> {
    let latest = timeline.last()?;
    if latest.engine_regime.is_empty() || latest.diet_plateau.is_empty() {
        return None;
    }
    let mut best: Option<&CellAccum> = None;
    for cell in cells.values() {
        if cell.key.engine_regime != latest.engine_regime
            || cell.key.diet_plateau != latest.diet_plateau
            || cell.key.engine_regime == "unsegmented"
            || cell.key.diet_plateau == "unsegmented"
        {
            continue;
        }
        if !latest.route_class.is_empty() && cell.key.route_class != latest.route_class {
            continue;
        }
        // PR-H5a full (AGG-3/AGG-4): a cell whose stamped
        // provenance contradicts the timeline, or straddles
        // a digest/regime boundary, never hosts a verdict.
        if cell.provenance_timeline_mismatch > 0 || cell.straddle {
            continue;
        }
        if best.is_none_or(|current| cell.runs.len() > current.runs.len()) {
            best = Some(cell);
        }
    }
    best.map(|cell| cell.key.clone())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CiDecision {
    Pass,
    Decline,
    Straddle,
}

fn decide_ci(stat: &RatioStat, threshold: f64) -> CiDecision {
    match (stat.ci_lo, stat.ci_hi) {
        (Some(lo), Some(_)) if lo >= threshold => CiDecision::Pass,
        (_, Some(hi)) if hi < threshold => CiDecision::Decline,
        _ => CiDecision::Straddle,
    }
}

fn sweep_from_pairs(pairs: &[(u64, u64)], seed: u64, replicates: usize) -> Vec<SweepEntry> {
    let mut reps = ratio_replicates(pairs, seed, replicates);
    reps.sort_by(|x, y| x.partial_cmp(y).expect("finite ratio"));
    let lo = if reps.is_empty() {
        None
    } else {
        Some(percentile_bounds(&reps).0)
    };
    [0.05, 0.10, 0.15, 0.25]
        .into_iter()
        .map(|threshold| SweepEntry {
            threshold,
            pass_ci_lower_bound: lo.is_some_and(|value| value >= threshold),
        })
        .collect()
}

fn gate_outcome(
    gate: &str,
    verdict: &str,
    reason: Option<&str>,
    cell: Option<&RunCellKey>,
    stat: &RatioStat,
    threshold: f64,
    evidence: String,
) -> GateOutcome {
    GateOutcome {
        gate: gate.to_string(),
        verdict: verdict.to_string(),
        reason: reason.map(ToString::to_string),
        cell: cell.cloned(),
        stat: stat.point,
        ci_lo: stat.ci_lo,
        ci_hi: stat.ci_hi,
        threshold: Some(threshold),
        n: stat.n,
        point_pass_ci_straddle: stat.point.is_some_and(|point| point >= threshold)
            && decide_ci(stat, threshold) == CiDecision::Straddle,
        sweep: Vec::new(),
        evidence,
    }
}

fn unmeasurable_gate(
    gate: &str,
    reason: &str,
    cell: Option<&RunCellKey>,
    evidence: String,
) -> GateOutcome {
    GateOutcome {
        gate: gate.to_string(),
        verdict: "unmeasurable".to_string(),
        reason: Some(reason.to_string()),
        cell: cell.cloned(),
        stat: None,
        ci_lo: None,
        ci_hi: None,
        threshold: None,
        n: 0,
        point_pass_ci_straddle: false,
        sweep: Vec::new(),
        evidence,
    }
}

/// Under-floor reason with the §7.3 expiry refinement: when
/// expiry filtering alone pushed an otherwise-measurable cell
/// under the floor, the reason is `expiry`, not `n`.
fn under_floor_reason(
    filtered_n: usize,
    unfiltered_n: usize,
    min_n: usize,
) -> Option<&'static str> {
    if filtered_n >= min_n {
        None
    } else if unfiltered_n >= min_n {
        Some("expiry")
    } else {
        Some("n")
    }
}

fn eval_b3(
    cell: Option<&CellAccum>,
    params: &AggregatorParams,
    boundaries: &[(i64, AppliesTo)],
    tap_durations: &[u64],
) -> GateOutcome {
    let Some(cell) = cell else {
        return unmeasurable_gate("B3", "unsegmented", None,
            "no shipping-regime primary cell measured (timeline latest segment has no matching cell)".to_string());
    };
    let unfiltered = x_pairs(cell, false, boundaries);
    let filtered = x_pairs(cell, true, boundaries);
    let pre_excluded = unfiltered.len() - filtered.len();
    if unfiltered.is_empty() {
        if let Some(modelled) = modelled_for_cell(cell, tap_durations, params.seed) {
            let mut outcome = unmeasurable_gate("B3", "modelled_only", Some(&cell.key),
                format!("exact batch_saving path absent; modelled E[Σ−max] share = {modelled:.6} (TAP shape n={}) — modelled results cannot pass PR-H1-ON", tap_durations.len()));
            outcome.stat = Some(modelled);
            outcome.threshold = Some(params.thresholds.b3_expected_saving);
            return outcome;
        }
        return unmeasurable_gate(
            "B3",
            "no_echo",
            Some(&cell.key),
            "no exact-path batch_saving runs in primary cell (timing stamps absent or partial)"
                .to_string(),
        );
    }
    if let Some(reason) = under_floor_reason(filtered.len(), unfiltered.len(), params.n_min_gate) {
        return unmeasurable_gate(
            "B3",
            reason,
            Some(&cell.key),
            format!(
                "exact-path runs n={} (pre_prereq_excluded={pre_excluded}) below N_min_gate={}",
                filtered.len(),
                params.n_min_gate
            ),
        );
    }
    // Bucket guard (§7.2): a bucket carrying ≥25% of the cell's
    // attributable wall must itself clear N_min_gate.
    let mut bucket_wall: BTreeMap<Bucket, (u64, usize)> = BTreeMap::new();
    for run in &cell.runs {
        if run.timing.saving_ms.is_none() || !expiry_eligible(run, AppliesTo::ToolWall, boundaries)
        {
            continue;
        }
        let entry = bucket_wall.entry(run.bucket).or_insert((0, 0));
        entry.0 = entry.0.saturating_add(run.timing.wall_ms.unwrap_or(0));
        entry.1 += 1;
    }
    let total_wall: u64 = bucket_wall.values().map(|(wall, _)| *wall).sum();
    if total_wall > 0 {
        for (bucket, (wall, n)) in &bucket_wall {
            if *bucket != Bucket::Unstamped
                && *wall as f64 / total_wall as f64 >= 0.25
                && *n < params.n_min_gate
            {
                return unmeasurable_gate("B3", "n", Some(&cell.key),
                    format!("bucket guard: bucket {} carries {:.1}% of attributable wall with n={} < N_min_gate={}", bucket.as_str(), *wall as f64 * 100.0 / total_wall as f64, n, params.n_min_gate));
            }
        }
    }
    let stat = ratio_stat(&filtered, params.seed, params.bootstrap_b);
    let mut outcome = match decide_ci(&stat, params.thresholds.b3_expected_saving) {
        CiDecision::Pass => gate_outcome("B3", "arm", None, Some(&cell.key), &stat, params.thresholds.b3_expected_saving,
            format!("E[Σ−max] exact-path share clears the {} prior on its CI95 lower bound; PR-H1-ON still owes the post-merge dogfood readout (median estimator, digest mismatches = 0, min-n)", params.thresholds.b3_expected_saving)),
        CiDecision::Decline => gate_outcome("B3", "decline", None, Some(&cell.key), &stat, params.thresholds.b3_expected_saving,
            "expected-saving CI95 upper bound below threshold; tool share S never rescues B3 (batch-1 rounds save exactly 0)".to_string()),
        CiDecision::Straddle => gate_outcome("B3", "unmeasurable", Some("ci_straddle"), Some(&cell.key), &stat, params.thresholds.b3_expected_saving,
            "CI95 straddles threshold; point estimate and sweep printed for the sensitivity read".to_string()),
    };
    outcome.sweep = sweep_from_pairs(&filtered, params.seed, params.bootstrap_b);
    outcome
}

fn eval_hp(
    cell: Option<&CellAccum>,
    params: &AggregatorParams,
    boundaries: &[(i64, AppliesTo)],
) -> GateOutcome {
    let Some(cell) = cell else {
        return unmeasurable_gate(
            "HP",
            "unsegmented",
            None,
            "no shipping-regime primary cell measured".to_string(),
        );
    };
    let unfiltered = s_pairs(cell, false, boundaries);
    let filtered = s_pairs(cell, true, boundaries);
    if unfiltered.is_empty() {
        return unmeasurable_gate(
            "HP",
            "no_echo",
            Some(&cell.key),
            "no timing-echoed runs in primary cell".to_string(),
        );
    }
    if let Some(reason) = under_floor_reason(filtered.len(), unfiltered.len(), params.n_min_gate) {
        return unmeasurable_gate(
            "HP",
            reason,
            Some(&cell.key),
            format!(
                "timing runs n={} below N_min_gate={}",
                filtered.len(),
                params.n_min_gate
            ),
        );
    }
    let stat = ratio_stat(&filtered, params.seed, params.bootstrap_b);
    if !params.hp_baseline_post_h1 {
        let mut outcome = unmeasurable_gate("HP", "pre_h1_screen", Some(&cell.key),
            "pre-H1 tool-wall share printed as a labelled upper-bound screen only; the HP gate re-evaluates on a post-H1 measured cell (design §7.2)".to_string());
        outcome.stat = stat.point;
        outcome.ci_lo = stat.ci_lo;
        outcome.ci_hi = stat.ci_hi;
        outcome.threshold = Some(params.thresholds.hp_tool_wall);
        outcome.n = stat.n;
        outcome.sweep = sweep_from_pairs(&filtered, params.seed, params.bootstrap_b);
        return outcome;
    }
    let mut outcome = match decide_ci(&stat, params.thresholds.hp_tool_wall) {
        CiDecision::Pass => match params.hp_shadow_net_positive {
            Some(true) => gate_outcome(
                "HP",
                "build",
                None,
                Some(&cell.key),
                &stat,
                params.thresholds.hp_tool_wall,
                "post-H1 tool-wall share clears prior and PR-HP-SHADOW net supplied positive"
                    .to_string(),
            ),
            Some(false) => gate_outcome(
                "HP",
                "decline",
                None,
                Some(&cell.key),
                &stat,
                params.thresholds.hp_tool_wall,
                "tool-wall leg passes but supplied shadow economics are non-positive".to_string(),
            ),
            None => gate_outcome(
                "HP",
                "arm",
                None,
                Some(&cell.key),
                &stat,
                params.thresholds.hp_tool_wall,
                "post-H1 tool-wall leg passes; PR-HP-SHADOW verdict still owed before build"
                    .to_string(),
            ),
        },
        CiDecision::Decline => gate_outcome(
            "HP",
            "decline",
            None,
            Some(&cell.key),
            &stat,
            params.thresholds.hp_tool_wall,
            "post-H1 tool-wall CI95 upper bound below threshold".to_string(),
        ),
        CiDecision::Straddle => gate_outcome(
            "HP",
            "unmeasurable",
            Some("ci_straddle"),
            Some(&cell.key),
            &stat,
            params.thresholds.hp_tool_wall,
            "CI95 straddles threshold".to_string(),
        ),
    };
    outcome.sweep = sweep_from_pairs(&filtered, params.seed, params.bootstrap_b);
    outcome
}

fn eval_hv(
    cell: Option<&CellAccum>,
    params: &AggregatorParams,
    boundaries: &[(i64, AppliesTo)],
) -> GateOutcome {
    if !params.prereq_835_deployed {
        let mut outcome = unmeasurable_gate("HV", "prereq_835", cell.map(|c| &c.key),
            "hard dependency unmet: #835/S4 deadline-raced sends not deployed, so the HV verdict caps at unmeasurable:prereq_835 regardless of the tail statistic (tail numbers still printed)".to_string());
        if let Some(cell) = cell {
            let heavy = t_pairs(cell, ClusterBucket::TenToTwentyFour, true, boundaries);
            let stat = ratio_stat(&heavy, params.seed, params.bootstrap_b);
            outcome.stat = stat.point;
            outcome.ci_lo = stat.ci_lo;
            outcome.ci_hi = stat.ci_hi;
            outcome.n = stat.n;
        }
        outcome.threshold = Some(params.thresholds.hv_verifier_tail);
        return outcome;
    }
    let Some(cell) = cell else {
        return unmeasurable_gate(
            "HV",
            "unsegmented",
            None,
            "no shipping-regime primary cell measured".to_string(),
        );
    };
    let mut stats: Vec<(ClusterBucket, RatioStat, usize, usize)> = Vec::new();
    for cb in [
        ClusterBucket::TenToTwentyFour,
        ClusterBucket::TwentyFivePlus,
    ] {
        let unfiltered = t_pairs(cell, cb, false, boundaries);
        let filtered = t_pairs(cell, cb, true, boundaries);
        stats.push((
            cb,
            ratio_stat(&filtered, params.seed, params.bootstrap_b),
            filtered.len(),
            unfiltered.len(),
        ));
    }
    for (cb, _stat, filtered_n, unfiltered_n) in &stats {
        if let Some(reason) = under_floor_reason(*filtered_n, *unfiltered_n, params.n_min_gate) {
            return unmeasurable_gate(
                "HV",
                reason,
                Some(&cell.key),
                format!(
                    "heavy bucket {} runs n={} below N_min_gate={} (pooled tail cannot substitute)",
                    cb.as_str(),
                    filtered_n,
                    params.n_min_gate
                ),
            );
        }
    }
    let threshold = params.thresholds.hv_verifier_tail;
    let decisions: Vec<CiDecision> = stats
        .iter()
        .map(|(_, stat, _, _)| decide_ci(stat, threshold))
        .collect();
    let first = &stats[0].1;
    let evidence = format!(
        "verifier tail share per heavy bucket: 10-24 point {:?} CI [{:?}, {:?}] (n={}); 25+ point {:?} CI [{:?}, {:?}] (n={}); deployed base cited via header gate SHA + shape axes",
        stats[0].1.point, stats[0].1.ci_lo, stats[0].1.ci_hi, stats[0].1.n,
        stats[1].1.point, stats[1].1.ci_lo, stats[1].1.ci_hi, stats[1].1.n,
    );
    if decisions.iter().all(|d| *d == CiDecision::Pass) {
        gate_outcome(
            "HV",
            "build",
            None,
            Some(&cell.key),
            first,
            threshold,
            evidence,
        )
    } else if decisions.iter().all(|d| *d == CiDecision::Decline) {
        gate_outcome(
            "HV",
            "decline",
            None,
            Some(&cell.key),
            first,
            threshold,
            evidence,
        )
    } else {
        gate_outcome(
            "HV",
            "unmeasurable",
            Some("ci_straddle"),
            Some(&cell.key),
            first,
            threshold,
            evidence,
        )
    }
}

fn eval_hprep(cell: Option<&CellAccum>, params: &AggregatorParams) -> GateOutcome {
    let Some(cell) = cell else {
        return unmeasurable_gate(
            "HPREP",
            "unsegmented",
            None,
            "no shipping-regime primary cell measured".to_string(),
        );
    };
    let mut runs: Vec<&RunRec> = cell.runs.iter().collect();
    runs.sort_by(|a, b| a.run_id.cmp(&b.run_id));
    let pairs: Vec<(u64, u64)> = runs
        .into_iter()
        .filter(|r| matches!(r.bucket, Bucket::B2 | Bucket::B3))
        .filter_map(|r| r.prep.map(|p| (p.fetch_ms, p.run_wall_ms)))
        .collect();
    if pairs.is_empty() {
        return unmeasurable_gate(
            "HPREP",
            "no_echo",
            Some(&cell.key),
            "no prep-split echoed runs in B2/B3 for primary cell".to_string(),
        );
    }
    let stat = ratio_stat(&pairs, params.seed, params.bootstrap_b);
    if stat.n < params.n_min_gate {
        return unmeasurable_gate(
            "HPREP",
            "n",
            Some(&cell.key),
            format!(
                "B2/B3 prep runs n={} below N_min_gate={}",
                stat.n, params.n_min_gate
            ),
        );
    }
    match decide_ci(&stat, params.thresholds.hprep_fetch_share) {
        CiDecision::Pass => gate_outcome(
            "HPREP",
            "build",
            None,
            Some(&cell.key),
            &stat,
            params.thresholds.hprep_fetch_share,
            "prep fetch share (B2/B3 pooled) CI95 lower bound at/above the 1% materiality prior"
                .to_string(),
        ),
        CiDecision::Decline => gate_outcome(
            "HPREP",
            "decline",
            None,
            Some(&cell.key),
            &stat,
            params.thresholds.hprep_fetch_share,
            "prep fetch share CI95 upper bound below 1%: negligible prep fetch, decline"
                .to_string(),
        ),
        CiDecision::Straddle => gate_outcome(
            "HPREP",
            "unmeasurable",
            Some("ci_straddle"),
            Some(&cell.key),
            &stat,
            params.thresholds.hprep_fetch_share,
            "CI95 straddles threshold".to_string(),
        ),
    }
}

fn delta_bootstrap(
    ordinal0: &[u64],
    later: &[u64],
    seed: u64,
    replicates: usize,
) -> Option<(f64, f64, f64)> {
    let a0 = median(&ordinal0.iter().map(|v| *v as f64).collect::<Vec<_>>())?;
    let later_med = median(&later.iter().map(|v| *v as f64).collect::<Vec<_>>())?;
    let point = later_med - a0;
    if ordinal0.is_empty() || later.is_empty() || replicates == 0 {
        return Some((point, point, point));
    }
    let mut rng = SplitMix64(seed);
    let mut reps = Vec::with_capacity(replicates);
    for _ in 0..replicates {
        let mut draw_a: Vec<f64> = Vec::with_capacity(ordinal0.len());
        for _ in 0..ordinal0.len() {
            draw_a.push(ordinal0[(rng.next_u64() % ordinal0.len() as u64) as usize] as f64);
        }
        let mut draw_b: Vec<f64> = Vec::with_capacity(later.len());
        for _ in 0..later.len() {
            draw_b.push(later[(rng.next_u64() % later.len() as u64) as usize] as f64);
        }
        if let (Some(ma), Some(mb)) = (median(&draw_a), median(&draw_b)) {
            reps.push(mb - ma);
        }
    }
    if reps.is_empty() {
        return Some((point, point, point));
    }
    reps.sort_by(|x, y| x.partial_cmp(y).expect("finite delta"));
    let (lo, hi) = percentile_bounds(&reps);
    Some((point, lo, hi))
}

fn eval_h2(
    cell: Option<&CellAccum>,
    params: &AggregatorParams,
    boundaries: &[(i64, AppliesTo)],
) -> GateOutcome {
    let Some(cell) = cell else {
        return unmeasurable_gate(
            "H2",
            "unsegmented",
            None,
            "no shipping-regime primary cell measured".to_string(),
        );
    };
    let key = &cell.key;
    if cell.finder.ratio_anomaly() || cell.finder.headline_ratio().is_some_and(|r| r > 1.0) {
        return unmeasurable_gate("H2", "ratio_anomaly", Some(key),
            "cache ratio anomaly in primary cell (disjoint-legs provider shape suspected); verdict use blocked until the route cell splits by provider shape".to_string());
    }
    match cell.finder.coverage() {
        Some(cov) if cov >= params.coverage_floor => {}
        cov => {
            return unmeasurable_gate(
                "H2",
                "coverage",
                Some(key),
                format!(
                    "finder cache coverage {:?} below floor {}",
                    cov, params.coverage_floor
                ),
            );
        }
    }
    // Cache-family expiry (§7.3) filters the Δ groups and blind
    // rates per run via the timestamped first-send events.
    let mut ord0: Vec<u64> = Vec::new();
    let mut later: Vec<u64> = Vec::new();
    let mut ord0_prompts: Vec<f64> = Vec::new();
    let (mut blind0_num, mut blind0_den) = (0usize, 0usize);
    let (mut blindl_num, mut blindl_den) = (0usize, 0usize);
    for lane in cell.lanes.values() {
        for (started_ts, cache_read, prompt, kind) in &lane.first_events {
            if !expiry_ok_ts(*started_ts, AppliesTo::Cache, boundaries) {
                continue;
            }
            let is_ord0 = lane.ordinal == 0;
            match kind {
                0 => {
                    if is_ord0 {
                        ord0.push(*cache_read);
                        ord0_prompts.push(*prompt as f64);
                        blind0_den += 1;
                    } else {
                        later.push(*cache_read);
                        blindl_den += 1;
                    }
                }
                1 => {
                    if is_ord0 {
                        blind0_num += 1;
                        blind0_den += 1;
                    } else {
                        blindl_num += 1;
                        blindl_den += 1;
                    }
                }
                _ => {
                    if is_ord0 {
                        blind0_den += 1;
                    } else {
                        blindl_den += 1;
                    }
                }
            }
        }
    }
    let rate0 = if blind0_den == 0 {
        0.0
    } else {
        blind0_num as f64 / blind0_den as f64
    };
    let ratel = if blindl_den == 0 {
        0.0
    } else {
        blindl_num as f64 / blindl_den as f64
    };
    if rate0 > 0.50 || ratel > 0.50 {
        return unmeasurable_gate("H2", "blind_first", Some(key),
            format!("blind-first rate above 0.50 (ordinal 0: {rate0:.3}, ordinal ≥1 pooled: {ratel:.3}); that ordinal's first-send read is unmeasurable:blind_first"));
    }
    if ord0.len() < params.first_send_floor || later.len() < params.first_send_floor {
        return unmeasurable_gate(
            "H2",
            "n",
            Some(key),
            format!(
                "measurable-first lane-runs below floor {} (ordinal 0: {}, ordinal ≥1 pooled: {})",
                params.first_send_floor,
                ord0.len(),
                later.len()
            ),
        );
    }
    let Some((point, lo, hi)) = delta_bootstrap(&ord0, &later, params.seed, params.bootstrap_b)
    else {
        return unmeasurable_gate(
            "H2",
            "n",
            Some(key),
            "first-send medians unavailable".to_string(),
        );
    };
    let lane0_median = median(&ord0.iter().map(|v| *v as f64).collect::<Vec<_>>()).unwrap_or(0.0);
    let trigger = params.thresholds.h2_delta_frac * lane0_median;
    let mut outcome = GateOutcome {
        gate: "H2".to_string(),
        verdict: "unmeasurable".to_string(),
        reason: Some("ci_straddle".to_string()),
        cell: Some(key.clone()),
        stat: Some(point),
        ci_lo: Some(lo),
        ci_hi: Some(hi),
        threshold: Some(trigger),
        n: ord0.len().min(later.len()),
        point_pass_ci_straddle: point >= trigger && lo <= 0.0,
        sweep: Vec::new(),
        evidence: format!(
            "Δ = median later-lane first-send cache_read ({}) − lane-0 median ({}) = {point:.1} tok; trigger requires CI95 lower > 0 AND point ≥ {:.0}% of lane-0 median ({trigger:.1} tok)",
            median(&later.iter().map(|v| *v as f64).collect::<Vec<_>>()).unwrap_or(0.0),
            lane0_median,
            params.thresholds.h2_delta_frac * 100.0,
        ),
    };
    if lo > 0.0 && point >= trigger {
        outcome.verdict = "redesign".to_string();
        outcome.reason = None;
        outcome.evidence.push_str("; trigger met: prompt-restructure arm eligible (warm-wait bound is a build input, not aggregator output)");
    } else if hi <= 0.0 {
        outcome.verdict = "decline".to_string();
        outcome.reason = None;
        outcome
            .evidence
            .push_str("; Δ CI95 entirely at/below zero: decline");
    } else if let Some(core_tokens) = params.core_pack_tokens {
        let prompt_median = median(&ord0_prompts);
        if prompt_median.is_some_and(|m| m <= 1.5 * core_tokens as f64) && lo <= 0.0 && hi >= 0.0 {
            outcome.verdict = "decline".to_string();
            outcome.reason = None;
            outcome.evidence.push_str(&format!(
                "; decline-by-geometry: lane-0 median first prompt ≈ core-pack ceiling ({core_tokens} tok reference) and Δ CI includes 0"
            ));
        }
    }
    outcome
}

// ---------------------------------------------------------------------------
// Pipeline (design §8): enumerate → dedupe → project → segment →
// accumulate → N-table identity → estimators → bootstrap →
// gates → render. Fail-soft per file; fail-hard on the
// accounting identity, timeline validation, and param sanity.
// ---------------------------------------------------------------------------

pub fn aggregate(
    inputs: &[(String, String)],
    timeline: &[RegimeEntry],
    boundaries: &[PrereqBoundary],
    taps: &[LabTapRow],
    digest_regimes: &[(String, String)],
    params: &AggregatorParams,
) -> Result<Report, AggregateError> {
    validate_params(params)?;
    let stamps = validate_timeline(timeline)?;
    let mut boundary_ts: Vec<(i64, AppliesTo)> = Vec::with_capacity(boundaries.len());
    for boundary in boundaries {
        let ts = parse_ts(&boundary.effective_from).ok_or_else(|| {
            AggregateError::InvalidParams(format!(
                "prerequisite boundary effective_from is not RFC3339: {:?}",
                boundary.effective_from
            ))
        })?;
        boundary_ts.push((ts, boundary.applies_to));
    }

    let mut accounting = Accounting {
        files_seen: inputs.len(),
        parse_excluded: 0,
        duplicate_run_id: 0,
        mixed_model_excluded: 0,
        partial_captures: 0,
        complete_captures: 0,
        partial_in_cells: 0,
        complete_in_cells: 0,
        zero_denominator_runs: 0,
        timing_partial_echo_runs: 0,
        timing_no_echo_runs: 0,
        skipped_lanes: 0,
        failed_lanes: 0,
    };
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut cells: BTreeMap<RunCellKey, CellAccum> = BTreeMap::new();
    let mut min_started: Option<i64> = None;
    let mut max_finished: Option<i64> = None;
    let mut runs_per_day: BTreeMap<String, usize> = BTreeMap::new();

    for (_name, content) in inputs {
        let Ok(value) = serde_json::from_str::<Value>(content) else {
            accounting.parse_excluded += 1;
            continue;
        };
        let Some(run) = project_run(&value) else {
            accounting.parse_excluded += 1;
            continue;
        };
        if !seen.insert(run.run_id.clone()) {
            accounting.duplicate_run_id += 1;
            continue;
        }
        if let Some(ts) = run.started_ts {
            min_started = Some(min_started.map_or(ts, |cur| cur.min(ts)));
            if let Some(day) = DateTime::<Utc>::from_timestamp_millis(ts) {
                *runs_per_day
                    .entry(day.format("%Y-%m-%d").to_string())
                    .or_insert(0) += 1;
            }
        }
        if let Some(ts) = run.finished_ts {
            max_finished = Some(max_finished.map_or(ts, |cur| cur.max(ts)));
        }
        let Some(model_id) = unanimous_model(&run) else {
            accounting.mixed_model_excluded += 1;
            continue;
        };
        if run.partial {
            accounting.partial_captures += 1;
            accounting.partial_in_cells += 1;
        } else {
            accounting.complete_captures += 1;
            accounting.complete_in_cells += 1;
        }
        accounting.skipped_lanes += run.skip_lane_ids.len();
        accounting.failed_lanes += run.failure_lane_ids.len();
        let bucket = bucket_of(run.reviewable_files, run.total_churn, run.changed_files);
        let key = segment_run(&run, timeline, &stamps, &model_id);
        if !cells.contains_key(&key) {
            cells.insert(key.clone(), CellAccum::new(key.clone()));
        }
        let cell = cells.get_mut(&key).expect("just inserted");
        let (zero_denominator, echo) = accumulate_run(cell, &run, bucket);
        if zero_denominator {
            accounting.zero_denominator_runs += 1;
        }
        match echo {
            EchoState::Partial => accounting.timing_partial_echo_runs += 1,
            EchoState::NoEcho => accounting.timing_no_echo_runs += 1,
            EchoState::Exact => {}
        }
    }

    // Accounting identity (fail-hard, design §8 step 7).
    let partitioned = accounting.parse_excluded
        + accounting.duplicate_run_id
        + accounting.mixed_model_excluded
        + accounting.partial_captures
        + accounting.complete_captures;
    if partitioned != accounting.files_seen {
        return Err(AggregateError::AccountingIdentity(format!(
            "files_seen={} but buckets sum to {partitioned}",
            accounting.files_seen
        )));
    }
    let cell_runs: usize = cells.values().map(|c| c.runs.len()).sum();
    if cell_runs != accounting.complete_in_cells + accounting.partial_in_cells {
        return Err(AggregateError::AccountingIdentity(format!(
            "cell runs {cell_runs} != complete_in_cells + partial_in_cells {}",
            accounting.complete_in_cells + accounting.partial_in_cells
        )));
    }

    // PR-H5a full (AGG-4): one stamped worker-binary digest
    // mapping to two stamped regimes is a straddle — the
    // digest-to-regime function the timeline boundaries
    // claim does not hold in the stamps. Keyed on stamps
    // alone (evidence_ref text is never parsed);
    // straddling cells are flagged and excluded from
    // primary-cell selection below.
    let mut digest_regime_sets: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for cell in cells.values() {
        for run in &cell.runs {
            if let (Some(digest), Some(regime)) = (&run.worker_binary_sha256, &run.execution_regime)
            {
                digest_regime_sets
                    .entry(digest.clone())
                    .or_default()
                    .insert(regime.clone());
            }
        }
    }
    let provenance_straddle_digests: Vec<String> = digest_regime_sets
        .iter()
        .filter(|(_, regimes)| regimes.len() > 1)
        .map(|(digest, _)| digest.clone())
        .collect();
    if !provenance_straddle_digests.is_empty() {
        let straddling: BTreeSet<&str> = provenance_straddle_digests
            .iter()
            .map(String::as_str)
            .collect();
        for cell in cells.values_mut() {
            if cell.runs.iter().any(|run| {
                run.worker_binary_sha256
                    .as_deref()
                    .is_some_and(|digest| straddling.contains(digest))
            }) {
                cell.straddle = true;
            }
        }
    }

    let tap_durations: Vec<u64> = taps.iter().map(|t| t.duration_ms).collect();
    let mut cell_reports: Vec<CellReport> = Vec::with_capacity(cells.len());
    let mut lane_reports: Vec<LaneCellReport> = Vec::new();
    for cell in cells.values() {
        let cell_report = build_cell_report(cell, params, &boundary_ts, &tap_durations);
        let suppressed = cell_report.suppressed;
        cell_reports.push(cell_report);
        for lane in cell.lanes.values() {
            lane_reports.push(LaneCellReport {
                key: cell.key.clone(),
                lane_id: lane.lane_id.clone(),
                lane_ordinal: lane.ordinal,
                system_message_sha256: if lane.system_message_sha256.is_empty() {
                    "hash_unavailable".to_string()
                } else {
                    lane.system_message_sha256.clone()
                },
                n_launched: lane.launched,
                first_measurable: lane.first_measurable,
                first_blind: lane.first_blind,
                first_invalid: lane.first_invalid,
                first_no_response: lane.first_no_response,
                blind_first_rate: lane.blind_first_rate(),
                first_cache_read_median: if suppressed {
                    None
                } else {
                    median(
                        &lane
                            .first_cache_read
                            .iter()
                            .map(|v| *v as f64)
                            .collect::<Vec<_>>(),
                    )
                },
                first_cache_read_mean: if suppressed {
                    None
                } else {
                    mean(
                        &lane
                            .first_cache_read
                            .iter()
                            .map(|v| *v as f64)
                            .collect::<Vec<_>>(),
                    )
                },
                first_prompt_median: median(
                    &lane
                        .first_prompt
                        .iter()
                        .map(|v| *v as f64)
                        .collect::<Vec<_>>(),
                ),
                first_prime_bytes_median: median(
                    &lane
                        .first_prime_bytes
                        .iter()
                        .map(|v| *v as f64)
                        .collect::<Vec<_>>(),
                ),
                skipped: lane.skipped,
                failed: lane.failed,
            });
        }
    }
    lane_reports.sort_by(|a, b| {
        (
            &a.key.engine_regime,
            &a.key.route_class,
            &a.key.model_id,
            &a.key.system_template_sha256,
            &a.key.diet_plateau,
            a.lane_ordinal,
            &a.lane_id,
        )
            .cmp(&(
                &b.key.engine_regime,
                &b.key.route_class,
                &b.key.model_id,
                &b.key.system_template_sha256,
                &b.key.diet_plateau,
                b.lane_ordinal,
                &b.lane_id,
            ))
    });

    let primary_key = primary_cell_key(&cells, timeline);
    let primary = primary_key.as_ref().and_then(|key| cells.get(key));
    let gates = vec![
        eval_b3(primary, params, &boundary_ts, &tap_durations),
        eval_hp(primary, params, &boundary_ts),
        eval_hv(primary, params, &boundary_ts),
        eval_hprep(primary, params),
        eval_h2(primary, params, &boundary_ts),
    ];

    let mut prereq_notes: Vec<String> = Vec::new();
    if boundaries.is_empty() {
        prereq_notes.push(format!(
            "no prerequisite boundary deployed; baselines are the current-main regime (blob cache: {}; diet: {}; deadline_raced: {}). Tool-wall gates (B3/HP) are single-entry-regime reads: pre-#748 S/X overstate post-#748 values, so a delta re-measure is owed before default-on (design §7.3).",
            params.shape_axes.blob_cache,
            params.shape_axes.diet_plateau,
            params.shape_axes.deadline_raced,
        ));
    }
    for boundary in boundaries {
        prereq_notes.push(format!(
            "prerequisite {} ({}) deployed {}: runs started before the deploy instant are excluded from {} estimators and counted pre_prereq_excluded per gate; other estimator families are unaffected.",
            boundary.reference,
            applies_to_str(boundary.applies_to),
            boundary.effective_from,
            applies_to_str(boundary.applies_to),
        ));
    }
    if !params.prereq_835_deployed {
        prereq_notes.push(
            "HV prerequisite #835/S4 (deadline-raced sends) not deployed: HV verdict caps at unmeasurable:prereq_835 regardless of the tail statistic."
                .to_string(),
        );
    }

    let mut ceiling_lines: Vec<String> = Vec::new();
    if let Some(cell) = primary {
        let mut lanes: Vec<&LaneAccum> = cell.lanes.values().collect();
        lanes.sort_by_key(|lane| (lane.ordinal, lane.lane_id.clone()));
        for lane in lanes {
            if lane.launched == 0 {
                continue;
            }
            let med = |values: &[u64]| {
                median(&values.iter().map(|v| *v as f64).collect::<Vec<_>>())
                    .map_or_else(|| "unavailable".to_string(), |m| format!("{m:.0}"))
            };
            ceiling_lines.push(format!(
                "lane {} (ordinal {}): first-send median cache_read {} tok over {} measurable-first lane-runs; median first prompt {} tok; median first prime {} bytes; core-pack reference {} tok / {} bytes (reference input, not a measurement). Under B1 geometry (lane focus second, before schema and prime) only the core pack is warmable on first send, so read Δ against this ceiling, never as a bare ratio.",
                lane.lane_id,
                lane.ordinal,
                med(&lane.first_cache_read),
                lane.first_measurable,
                med(&lane.first_prompt),
                med(&lane.first_prime_bytes),
                params.core_pack_tokens.map_or_else(|| "not supplied".to_string(), |v| v.to_string()),
                params.core_pack_bytes.map_or_else(|| "not supplied".to_string(), |v| v.to_string()),
            ));
        }
    }

    let mut reconcile_ids: Vec<String> = Vec::new();
    let mut concat_total = 0usize;
    let mut stamp_total = 0usize;
    for cell in cells.values() {
        reconcile_ids.extend(cell.reconcile_violations.iter().cloned());
        concat_total += cell.concat_mismatches;
        stamp_total += cell.stamp_mismatches;
    }
    reconcile_ids.sort();
    reconcile_ids.dedup();

    Ok(Report {
        gate_sha: params.gate_sha.clone(),
        timeline_sha256: timeline_sha256(timeline),
        timeline: timeline.to_vec(),
        prereq_boundaries: boundaries
            .iter()
            .map(|b| PrereqBoundaryEcho {
                effective_from: b.effective_from.clone(),
                applies_to: applies_to_str(b.applies_to).to_string(),
                reference: b.reference.clone(),
            })
            .collect(),
        seed: params.seed,
        bootstrap_b: params.bootstrap_b,
        n_min_gate: params.n_min_gate,
        descriptive_floor: params.descriptive_floor,
        coverage_floor: params.coverage_floor,
        cache_measurable_floor: params.cache_measurable_floor,
        first_send_floor: params.first_send_floor,
        thresholds: params.thresholds,
        shape_axes: params.shape_axes.clone(),
        core_pack_tokens: params.core_pack_tokens,
        core_pack_bytes: params.core_pack_bytes,
        retention_days: params.retention_days,
        window: WindowEcho {
            min_started_at: min_started.map(fmt_ts),
            max_finished_at: max_finished.map(fmt_ts),
            runs_per_day,
        },
        accounting,
        cells: cell_reports,
        lane_cells: lane_reports,
        gates,
        lab: lab_mechanics(taps, digest_regimes),
        prereq_notes,
        ceiling_lines,
        anomalies: AnomaliesEcho {
            reconcile_violation_run_ids: reconcile_ids,
            concat_mismatch_runs: concat_total,
            lane_cache_stamp_mismatch_lanes: stamp_total,
        },
        provenance_straddle_digests,
    })
}

/// File entrance: enumerate `run-*.json` per directory in
/// sorted order (dirs in caller order, so the live dir wins
/// dedupe over an archive). Unreadable files become empty
/// inputs and count as `parse_excluded` in the core pipeline.
pub fn aggregate_dirs(
    dirs: &[&Path],
    timeline: &[RegimeEntry],
    boundaries: &[PrereqBoundary],
    taps: &[LabTapRow],
    digest_regimes: &[(String, String)],
    params: &AggregatorParams,
) -> Result<Report, AggregateError> {
    let mut inputs: Vec<(String, String)> = Vec::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut paths: Vec<std::path::PathBuf> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("run-") && name.ends_with(".json"))
            })
            .collect();
        paths.sort();
        for path in paths {
            let content = std::fs::read_to_string(&path).unwrap_or_default();
            inputs.push((path.display().to_string(), content));
        }
    }
    aggregate(&inputs, timeline, boundaries, taps, digest_regimes, params)
}

// ---------------------------------------------------------------------------
// Markdown render (design §8 step 11 physical order: header →
// accounting → N-table → coverage → estimators → bootstrap CIs →
// gate verdicts → sensitivity sweep → reconciliation anomalies →
// expiry notes → lab mechanics → ceiling sentence).
// ---------------------------------------------------------------------------

fn md_cell(text: &str) -> String {
    text.replace('|', "/").replace('\n', " ")
}

fn fmt_opt(value: Option<f64>) -> String {
    value.map_or_else(|| "unmeasurable".to_string(), |v| format!("{v:.6}"))
}

fn fmt_ci(lo: Option<f64>, hi: Option<f64>) -> String {
    match (lo, hi) {
        (Some(lo), Some(hi)) => format!("[{lo:.6}, {hi:.6}]"),
        _ => "unmeasurable".to_string(),
    }
}

fn short_hash(hash: &str) -> String {
    hash.chars().take(12).collect()
}

pub fn render_markdown(report: &Report) -> String {
    let mut out = String::new();
    out.push_str("# H0 aggregator report (CAD-192)\n\n");
    out.push_str(&format!("- gate_sha: {}\n", md_cell(&report.gate_sha)));
    out.push_str(&format!("- timeline_sha256: {}\n", report.timeline_sha256));
    out.push_str(&format!(
        "- window: [{} .. {}]\n",
        report.window.min_started_at.as_deref().unwrap_or("none"),
        report.window.max_finished_at.as_deref().unwrap_or("none"),
    ));
    let per_day: Vec<String> = report
        .window
        .runs_per_day
        .iter()
        .map(|(day, n)| format!("{day}={n}"))
        .collect();
    out.push_str(&format!("- runs per day: {}\n", per_day.join(", ")));
    out.push_str(&format!(
        "- retention_days (configured, when supplied): {}\n",
        report
            .retention_days
            .map_or_else(|| "not supplied".to_string(), |d| d.to_string())
    ));
    out.push_str(&format!(
        "- params: seed={} B={} N_min_gate={} descriptive_floor={} coverage_floor={} cache_measurable_floor={} first_send_floor={}\n",
        report.seed,
        report.bootstrap_b,
        report.n_min_gate,
        report.descriptive_floor,
        report.coverage_floor,
        report.cache_measurable_floor,
        report.first_send_floor,
    ));
    out.push_str(&format!(
        "- thresholds (labelled priors unless ruled): B3 expected-saving ≥ {} · HP post-H1 tool-wall ≥ {} · HPREP prep-fetch ≥ {} · HV verifier-tail ≥ {} · H2 Δ ≥ {} of lane-0 median with CI lower > 0\n",
        report.thresholds.b3_expected_saving,
        report.thresholds.hp_tool_wall,
        report.thresholds.hprep_fetch_share,
        report.thresholds.hv_verifier_tail,
        report.thresholds.h2_delta_frac,
    ));
    out.push_str(&format!(
        "- measured base shape axes: blob_cache={} · diet_plateau={} · deadline_raced={}\n",
        md_cell(&report.shape_axes.blob_cache),
        md_cell(&report.shape_axes.diet_plateau),
        report.shape_axes.deadline_raced,
    ));
    out.push_str(&format!(
        "- core-pack reference (input, not a measurement): tokens={} bytes={}\n",
        report
            .core_pack_tokens
            .map_or_else(|| "not supplied".to_string(), |v| v.to_string()),
        report
            .core_pack_bytes
            .map_or_else(|| "not supplied".to_string(), |v| v.to_string()),
    ));
    out.push_str("- regime timeline (verbatim, deploy instants):\n");
    if report.timeline.is_empty() {
        out.push_str("  - (none supplied; every capture is unsegmented and no gate can pass)\n");
    }
    for entry in &report.timeline {
        out.push_str(&format!(
            "  - {} engine={} route={} diet={} evidence={}\n",
            md_cell(&entry.effective_from),
            md_cell(&entry.engine_regime),
            md_cell(&entry.route_class),
            md_cell(&entry.diet_plateau),
            md_cell(&entry.evidence_ref),
        ));
    }
    out.push_str("- prerequisite boundaries:\n");
    if report.prereq_boundaries.is_empty() {
        out.push_str("  - (none deployed)\n");
    }
    for boundary in &report.prereq_boundaries {
        out.push_str(&format!(
            "  - {} applies_to={} ref={}\n",
            md_cell(&boundary.effective_from),
            md_cell(&boundary.applies_to),
            md_cell(&boundary.reference),
        ));
    }

    out.push_str("\n## Accounting\n\n```text\n");
    let acc = &report.accounting;
    out.push_str(&format!("files_seen = {}\n", acc.files_seen));
    out.push_str(&format!("parse_excluded = {}\n", acc.parse_excluded));
    out.push_str(&format!("duplicate_run_id = {}\n", acc.duplicate_run_id));
    out.push_str(&format!(
        "mixed_model_excluded = {}\n",
        acc.mixed_model_excluded
    ));
    out.push_str(&format!(
        "partial_captures = {} (in cells: {})\n",
        acc.partial_captures, acc.partial_in_cells
    ));
    out.push_str(&format!(
        "complete_captures = {} (in cells: {})\n",
        acc.complete_captures, acc.complete_in_cells
    ));
    out.push_str(&format!(
        "zero_denominator_runs = {}\n",
        acc.zero_denominator_runs
    ));
    out.push_str(&format!(
        "timing_partial_echo_runs = {}\n",
        acc.timing_partial_echo_runs
    ));
    out.push_str(&format!(
        "timing_no_echo_runs = {}\n",
        acc.timing_no_echo_runs
    ));
    out.push_str(&format!(
        "skipped_lanes = {}\nfailed_lanes = {}\n",
        acc.skipped_lanes, acc.failed_lanes
    ));
    out.push_str("```\n");

    out.push_str("\n## N-table (published before any verdict)\n\n");
    out.push_str("| engine | route | model | template(12) | diet@plateau | n_runs | n_partial | n_lane_runs | n_sends | n_measurable | echo | flags |\n");
    out.push_str("|---|---|---|---|---|---|---|---|---|---|---|---|\n");
    for cell in &report.cells {
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |\n",
            md_cell(&cell.key.engine_regime),
            md_cell(&cell.key.route_class),
            md_cell(&cell.key.model_id),
            md_cell(&short_hash(&cell.key.system_template_sha256)),
            md_cell(&cell.key.diet_plateau),
            cell.n_runs,
            cell.n_partial,
            cell.n_lane_runs,
            cell.n_sends,
            cell.n_measurable,
            cell.echo_state,
            md_cell(&cell.flags.join(",")),
        ));
        let buckets: Vec<String> = cell
            .bucket_counts
            .iter()
            .map(|(bucket, n)| format!("{bucket}={n}"))
            .collect();
        out.push_str(&format!(
            "  - buckets: {} · timing runs {} · tool rounds {} · attributable wall {} ms\n",
            buckets.join(" "),
            cell.n_timing_runs,
            cell.n_tool_rounds,
            cell.attributable_wall_ms,
        ));
    }
    out.push_str("\nLane-level N-table:\n\n");
    out.push_str("| engine | route | model | template(12) | diet | lane | ordinal | lane_hash(12) | launched | first_meas | first_blind | first_invalid | no_response | skipped | failed |\n");
    out.push_str("|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|\n");
    for lane in &report.lane_cells {
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |\n",
            md_cell(&lane.key.engine_regime),
            md_cell(&lane.key.route_class),
            md_cell(&lane.key.model_id),
            md_cell(&short_hash(&lane.key.system_template_sha256)),
            md_cell(&lane.key.diet_plateau),
            md_cell(&lane.lane_id),
            lane.lane_ordinal,
            md_cell(&short_hash(&lane.system_message_sha256)),
            lane.n_launched,
            lane.first_measurable,
            lane.first_blind,
            lane.first_invalid,
            lane.first_no_response,
            lane.skipped,
            lane.failed,
        ));
    }

    out.push_str("\n## Coverage\n\n");
    for cell in &report.cells {
        let cov = &cell.coverage;
        out.push_str(&format!(
            "- {} / {} / {}: finder coverage {} (measurable {}/{}; blind_none {} · usage_no_cache_read {} · invalid_legs {} · legs_only {}); floor {}: {}; 0.80 sensitivity: {}; verifier {} · synth {}\n",
            md_cell(&cell.key.engine_regime),
            md_cell(&cell.key.model_id),
            md_cell(&cell.key.diet_plateau),
            fmt_opt(cov.coverage),
            cov.measurable,
            cov.all_sends,
            cov.blind_none,
            cov.usage_no_cache_read,
            cov.invalid_legs,
            cov.legs_only,
            report.coverage_floor,
            cov.passes_floor,
            cov.passes_floor_080_sensitivity,
            fmt_opt(cov.verifier_coverage),
            fmt_opt(cov.synth_coverage),
        ));
    }

    out.push_str("\n## Estimators\n\n");
    out.push_str("Batch-1 corollary: a round with one call saves exactly 0 at any tool share; S alone never gates B3 — only the exact-path expected saving X does.\n");
    out.push_str(
        "E2 modelled-fallback results are labelled modelled everywhere and cannot pass PR-H1-ON.\n",
    );
    for cell in &report.cells {
        let est = &cell.estimators;
        let cell_name = format!(
            "{} / {} / {} / {}",
            md_cell(&cell.key.engine_regime),
            md_cell(&cell.key.model_id),
            md_cell(&short_hash(&cell.key.system_template_sha256)),
            md_cell(&cell.key.diet_plateau),
        );
        if cell.suppressed {
            out.push_str(&format!(
                "- {cell_name}: suppressed (n_runs {} below descriptive floor {})\n",
                cell.n_runs, report.descriptive_floor
            ));
            continue;
        }
        out.push_str(&format!(
            "- {cell_name}: E1 S={} (median_share descriptive {}); E2 X={} modelled={} mean saving/tool-round={} ms\n",
            fmt_opt(est.e1_tool_wall_share.point),
            fmt_opt(est.median_share_descriptive),
            fmt_opt(est.e2_expected_saving.point),
            fmt_opt(est.e2_modelled_point),
            fmt_opt(est.mean_saving_ms_per_tool_round),
        ));
        out.push_str(&format!(
            "  - E3 batch (tool-bearing n={}): median {} p95 {} max {} mean {} batch1_share {} hist[1={} 2={} 3={} 4={} 5+={}] legacy executed/round {} (biased, never gates) batch_coverage {} zero-call {} final-pass-proxy {}\n",
            est.e3_batch.n_tool_bearing,
            fmt_opt(est.e3_batch.median),
            fmt_opt(est.e3_batch.p95),
            est.e3_batch.max.map_or_else(|| "unmeasurable".to_string(), |v| v.to_string()),
            fmt_opt(est.e3_batch.mean_tool_bearing),
            fmt_opt(est.e3_batch.batch1_share),
            est.e3_batch.hist_1,
            est.e3_batch.hist_2,
            est.e3_batch.hist_3,
            est.e3_batch.hist_4,
            est.e3_batch.hist_5plus,
            fmt_opt(est.e3_batch.legacy_mean_executed_per_round),
            fmt_opt(est.e3_batch.batch_coverage),
            est.e3_batch.zero_call_count,
            est.e3_batch.final_pass_proxy_count,
        ));
        out.push_str(&format!(
            "  - E4 cache R={} (R_legs sensitivity {})\n",
            fmt_opt(est.e4_cache_ratio),
            fmt_opt(est.e4_legs_ratio_sensitivity),
        ));
        for tail in &est.e7_verifier_tail {
            out.push_str(&format!(
                "  - E7 tail clusters {}: T={} median_verifier_ms={} sends_non_none={} ms/send={}\n",
                tail.cluster_bucket,
                fmt_opt(tail.stat.point),
                fmt_opt(tail.median_verifier_ms),
                tail.verifier_sends_non_none,
                fmt_opt(tail.verifier_ms_per_send),
            ));
        }
        out.push_str(&format!(
            "  - E8a prep: P_fetch={} P_list={} P_fetch_B2B3={} residual_total={} ms over {} prep runs\n",
            fmt_opt(est.e8a_prep.p_fetch.point),
            fmt_opt(est.e8a_prep.p_list.point),
            fmt_opt(est.e8a_prep.p_fetch_b2b3.point),
            est.e8a_prep.residual_ms_total,
            est.e8a_prep.n_prep_runs,
        ));
        out.push_str(&format!(
            "  - E8b retry: attempts/response={} (rows {} · unknown {}) retry_sleep_share={} (failed sends without a response contribute no row: known blind spot)\n",
            fmt_opt(est.e8b_retry.attempts_per_response),
            est.e8b_retry.attempts_rows,
            est.e8b_retry.unknown_attempt_rows,
            fmt_opt(est.e8b_retry.retry_sleep_share),
        ));
    }

    out.push_str("\n## Bootstrap CIs (over runs)\n\n");
    for cell in &report.cells {
        let est = &cell.estimators;
        let cell_name = format!(
            "{} / {} / {} / {}",
            md_cell(&cell.key.engine_regime),
            md_cell(&cell.key.model_id),
            md_cell(&short_hash(&cell.key.system_template_sha256)),
            md_cell(&cell.key.diet_plateau),
        );
        out.push_str(&format!(
            "- {cell_name}: S CI {} (B={} seed={} n={}); X CI {} (n={}); P_fetch CI {} (n={}); P_list CI {}\n",
            fmt_ci(est.e1_tool_wall_share.ci_lo, est.e1_tool_wall_share.ci_hi),
            report.bootstrap_b,
            report.seed,
            est.e1_tool_wall_share.n,
            fmt_ci(est.e2_expected_saving.ci_lo, est.e2_expected_saving.ci_hi),
            est.e2_expected_saving.n,
            fmt_ci(est.e8a_prep.p_fetch.ci_lo, est.e8a_prep.p_fetch.ci_hi),
            est.e8a_prep.p_fetch.n,
            fmt_ci(est.e8a_prep.p_list.ci_lo, est.e8a_prep.p_list.ci_hi),
        ));
        for tail in &est.e7_verifier_tail {
            out.push_str(&format!(
                "  - T clusters {} CI {} (n={})\n",
                tail.cluster_bucket,
                fmt_ci(tail.stat.ci_lo, tail.stat.ci_hi),
                tail.stat.n,
            ));
        }
    }

    out.push_str("\n## Gate verdicts\n\n");
    out.push_str("| gate | verdict | reason | stat | CI95 | threshold | n |\n|---|---|---|---|---|---|---|\n");
    for gate in &report.gates {
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} | {} |\n",
            gate.gate,
            gate.verdict,
            gate.reason.as_deref().unwrap_or("-"),
            fmt_opt(gate.stat),
            fmt_ci(gate.ci_lo, gate.ci_hi),
            fmt_opt(gate.threshold),
            gate.n,
        ));
    }
    for gate in &report.gates {
        out.push_str(&format!(
            "- {} evidence: {} point_pass_ci_straddle={}\n",
            gate.gate,
            md_cell(&gate.evidence),
            gate.point_pass_ci_straddle,
        ));
    }

    out.push_str("\n## Sensitivity sweep (CI-lower-bound pass at each threshold)\n\n");
    if report.gates.iter().all(|gate| gate.sweep.is_empty()) {
        out.push_str("- (no gate retained bootstrap replicates: every sweep-carrying gate is unmeasurable before the CI step)\n");
    }
    for gate in &report.gates {
        if gate.sweep.is_empty() {
            continue;
        }
        let entries: Vec<String> = gate
            .sweep
            .iter()
            .map(|entry| {
                format!(
                    "{}→{}",
                    entry.threshold,
                    if entry.pass_ci_lower_bound {
                        "pass"
                    } else {
                        "no-pass"
                    }
                )
            })
            .collect();
        out.push_str(&format!("- {}: {}\n", gate.gate, entries.join(" · ")));
    }

    out.push_str("\n## Reconciliation anomalies\n\n");
    out.push_str(&format!(
        "- reconcile_violation runs: {}\n",
        if report.anomalies.reconcile_violation_run_ids.is_empty() {
            "none".to_string()
        } else {
            report.anomalies.reconcile_violation_run_ids.join(", ")
        }
    ));
    out.push_str(&format!(
        "- lane-concat mismatches: {} · lane cache-stamp mismatches: {}\n",
        report.anomalies.concat_mismatch_runs, report.anomalies.lane_cache_stamp_mismatch_lanes,
    ));

    out.push_str("\n## Expiry and prerequisite notes\n\n");
    for note in &report.prereq_notes {
        out.push_str(&format!("- {note}\n"));
    }

    out.push_str("\n## Lab mechanics (H0-TAP, mechanics only)\n\n");
    out.push_str(&format!(
        "- rows={} unit-mean duration median={} p95={} max={} unmapped-digest rows={} note: {}\n",
        report.lab.n_rows,
        fmt_opt(report.lab.unit_mean_median),
        fmt_opt(report.lab.unit_mean_p95),
        fmt_opt(report.lab.unit_mean_max),
        report.lab.n_unsegmented_digest,
        md_cell(&report.lab.note),
    ));
    if !report.lab.batch_histogram.is_empty() {
        let hist: Vec<String> = report
            .lab
            .batch_histogram
            .iter()
            .map(|(size, n)| format!("{size}={n}"))
            .collect();
        out.push_str(&format!("- lab batch histogram: {}\n", hist.join(" ")));
    }
    out.push_str("- H4: no verdict (candidate-shape term unpinned); reopen trigger is a TAP shape ≥25% of round wall plus a pinned term definition.\n");

    out.push_str("\n## First-send ceilings\n\n");
    if report.ceiling_lines.is_empty() {
        out.push_str("- no shipping-regime primary cell measured; no ceiling read.\n");
    }
    for line in &report.ceiling_lines {
        out.push_str(&format!("- {line}\n"));
    }
    out.push_str("\nDeterminism: same inputs + same parameter block ⇒ byte-identical report (sorted everywhere; bootstrap seed and B echoed in the header).\n");
    out
}
