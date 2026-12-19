//! Shared statistics primitives for the eval/replay test
//! binaries (#740 box 2 productionisation): deterministic
//! PRNG, margin, median, percentile bounds, Tier-G decision.
//! Moved verbatim from the copy-small mirrors that lived in
//! `paired_replay_test.rs` and `eval_harness_test.rs`;
//! seeded pins in both binaries prove equivalence. The two
//! bootstrap statistics differ by design (hit-rate pp diffs
//! in eval_harness vs f64 paired deltas in replay) and stay
//! in their binaries, sharing only the PRNG + percentile
//! indexing below.

pub struct SplitMix64(pub u64);

impl SplitMix64 {
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
}

/// Percentile 95% bounds of an already-sorted sample:
/// lo at floor(0.025*(n-1)), hi at ceil(0.975*(n-1)) — the
/// indexing both bootstrap mirrors used verbatim. Caller
/// guarantees non-empty finite input.
pub fn percentile_bounds(sorted: &[f64]) -> (f64, f64) {
    let lo = sorted[(0.025 * (sorted.len() - 1) as f64).floor() as usize];
    let hi = sorted[(0.975 * (sorted.len() - 1) as f64).ceil() as usize];
    (lo, hi)
}

pub fn median(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut v: Vec<f64> = values.iter().filter(|x| x.is_finite()).cloned().collect();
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

pub fn margin_m(n_gold: usize) -> f64 {
    if n_gold == 0 {
        return f64::INFINITY;
    }
    (10.0 * (100.0 / n_gold as f64).sqrt()).max(2.0)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TierGVerdict {
    Adopt,
    Reject,
    NoDecision,
}

pub fn tier_g_decision(
    recall_ci: (f64, f64),
    precision_ci: (f64, f64),
    n_gold: usize,
    saving_proven: bool,
) -> TierGVerdict {
    if n_gold == 0 {
        return TierGVerdict::NoDecision;
    }
    let m = margin_m(n_gold);
    if saving_proven && recall_ci.0 > -m && precision_ci.0 > -m {
        return TierGVerdict::Adopt;
    }
    if recall_ci.1 < 0.0 {
        return TierGVerdict::Reject;
    }
    TierGVerdict::NoDecision
}
