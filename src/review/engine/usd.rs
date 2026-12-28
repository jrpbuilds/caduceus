//! USD judging (fairness basis): canonical legs priced
//! at operator-configured standard undiscounted nano-USD rates;
//! gateway-reported upstream-undiscounted cost preferred where
//! exposed (rung 1); charged/discounted amounts are telemetry
//! and never judge. All accounting is integer micro-USD —
//! per-response cost = Σ leg_tokens × rate_nano / 10⁹, half-up.

use crate::infra::config::{UsdContextTier, UsdRates};
use crate::review::TokenUsage;
use std::collections::BTreeMap;

/// Which rung of the fairness ladder judged a response.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CostSource {
    /// Rung 1: gateway-reported upstream-undiscounted cost.
    Upstream,
    /// Rung 2: legs complete, priced at standard rates.
    Computed,
    /// Rungs 3–4: partial legs or totals-only, priced at
    /// standard rates with superset quantities; labelled
    /// estimated wherever the figure surfaces.
    Estimated,
    /// Rung 5: no usable usage (or no rate card) — judged $0
    /// and counted as missing coverage by the caller. Never
    /// silent while a ceiling is set.
    Unavailable,
}

/// Integer micro-USD accumulator over one stage's responses,
/// with the countable-token sum (for mix-weighted conversion)
/// and the missing-coverage response count. The judged total
/// `micro_usd` always equals the saturating sum of the three
/// per-source splits (upstream/computed/estimated); Unavailable
/// responses judge $0 and feed no split — their provenance is
/// the missing count.
#[derive(Clone, Copy, Debug)]
pub struct UsdAccumulator {
    pub micro_usd: u64,
    pub tokens: u64,
    /// Leg-weighted countable sum (Slice B enforcement units)
    /// at this accumulator's stage read/write milli weights.
    /// `tokens` stays the raw face sum — USD mix conversion
    /// reads it and must not drift units mid-flight.
    pub weighted_tokens: u64,
    pub missing: usize,
    /// Responses judged Unavailable solely for lack of a rate
    /// card: usage present with a token basis, no upstream
    /// witness, and no resolvable card. Absent-usage and
    /// token-basis-less rows stay in `missing` only, and
    /// operator-declared $0 cards judge Computed, never here.
    pub unavailable_n: u32,
    pub upstream_micro: u64,
    pub computed_micro: u64,
    pub estimated_micro: u64,
    leg_read_milli: u32,
    leg_write_milli: u32,
}

impl Default for UsdAccumulator {
    fn default() -> Self {
        Self {
            micro_usd: 0,
            tokens: 0,
            weighted_tokens: 0,
            missing: 0,
            unavailable_n: 0,
            upstream_micro: 0,
            computed_micro: 0,
            estimated_micro: 0,
            leg_read_milli: 1000,
            leg_write_milli: 1000,
        }
    }
}

impl UsdAccumulator {
    /// Accumulator weighting counted tokens at one stage's
    /// leg read/write milli weights (Slice B).
    pub fn with_leg_weights(read_milli: u32, write_milli: u32) -> Self {
        Self {
            leg_read_milli: read_milli,
            leg_write_milli: write_milli,
            ..Self::default()
        }
    }

    /// Fold one response's judged figure in. `Unavailable`
    /// responses judge $0 and increment the missing count
    /// (operator-declared $0 rates judge `Computed` $0 and do
    /// not count — different provenance, recorded as such).
    pub fn add(&mut self, usage: Option<&TokenUsage>, rates: Option<&UsdRates>) {
        let (micro_usd, source, _) = judge_response(usage, rates);
        self.micro_usd = self.micro_usd.saturating_add(micro_usd);
        match source {
            CostSource::Upstream => {
                self.upstream_micro = self.upstream_micro.saturating_add(micro_usd);
            }
            CostSource::Computed => {
                self.computed_micro = self.computed_micro.saturating_add(micro_usd);
            }
            CostSource::Estimated => {
                self.estimated_micro = self.estimated_micro.saturating_add(micro_usd);
            }
            CostSource::Unavailable => {}
        }
        if let Some(usage) = usage {
            self.tokens = self
                .tokens
                .saturating_add(super::r#loop::countable_tokens(usage));
            self.weighted_tokens =
                self.weighted_tokens
                    .saturating_add(super::r#loop::weighted_countable_tokens(
                        usage,
                        self.leg_read_milli,
                        self.leg_write_milli,
                    ));
        }
        if source == CostSource::Unavailable {
            self.missing += 1;
            // The narrower rates-cause count: only a usage row
            // that could have priced (token basis present) but
            // for the missing card — with no upstream figure
            // (`judge_response` already preferred rung 1, so an
            // Unavailable here never carries one) — names the
            // absent card rather than absent/basis-less usage.
            let rateless = usage.is_some_and(|usage| {
                trusted_upstream_micro(usage).is_none()
                    && (usage.prompt_tokens.is_some()
                        || usage.completion_tokens.is_some()
                        || usage.total_tokens.is_some())
            }) && rates.is_none();
            if rateless {
                self.unavailable_n = self.unavailable_n.saturating_add(1);
            }
        }
    }

    pub fn accumulate(&mut self, responses: &[Option<TokenUsage>], rates: Option<&UsdRates>) {
        for response in responses {
            self.add(response.as_ref(), rates);
        }
    }
}

/// Maximum usage-less (blind) responses permitted in a finder lane
/// when a token ceiling is active (no USD ceiling) before the lane
/// stops with a disclosure.
pub const MAX_BLIND_RESPONSES_PER_LANE: usize = 32;

/// Tighter blind-response bound in a finder lane when a USD ceiling
/// is active so blind gateways cannot bypass dollar caps.
pub const MAX_BLIND_RESPONSES_WITH_USD_CEILING: usize = 4;

/// Maximum usage-less (blind) responses permitted in the verifier
/// cluster loop when a token or USD ceiling is active before remaining
/// clusters publish `BudgetExhausted`.
pub const MAX_BLIND_RESPONSES_VERIFIER: usize = 4;

/// True when a response carries no usable token or trusted upstream
/// cost basis for ceiling enforcement.
pub fn is_blind_usage(usage: Option<&TokenUsage>) -> bool {
    match usage {
        None => true,
        Some(u) => {
            trusted_upstream_micro(u).is_none()
                && u.prompt_tokens.is_none()
                && u.completion_tokens.is_none()
                && u.total_tokens.is_none()
        }
    }
}

/// Rung-1 upstream cost when trustworthy: BYOK or `$0` upstream cost
/// on a token-bearing response falls back to the standard rate card
/// instead of silently defeating the USD ceiling.
fn trusted_upstream_micro(usage: &TokenUsage) -> Option<u64> {
    let upstream = usage.upstream_micro_usd?;
    let zero_untrusted = upstream == 0
        && (usage.is_byok == Some(true) || super::r#loop::countable_tokens(usage) > 0);
    if zero_untrusted {
        None
    } else {
        Some(upstream)
    }
}

/// Uncached input quantity for pricing: uses explicit `input_uncached`,
/// else subtracts reported cache legs from `prompt_tokens`, else
/// infers uncached input from `total_tokens` minus reported output and
/// cache legs so missing `prompt_tokens` never prices uncached input
/// at `$0`.
fn inferred_input_uncached(usage: &TokenUsage) -> u64 {
    if let Some(uncached) = usage.input_uncached {
        return uncached;
    }
    if let Some(prompt) = usage.prompt_tokens {
        return prompt
            .saturating_sub(usage.cache_read.unwrap_or(0))
            .saturating_sub(usage.cache_write.unwrap_or(0));
    }
    if let Some(total) = usage.total_tokens {
        let output_side = usage
            .output_visible
            .unwrap_or_else(|| usage.completion_tokens.unwrap_or(0))
            .saturating_add(usage.reasoning.unwrap_or(0));
        let cache_side = usage
            .cache_read
            .unwrap_or(0)
            .saturating_add(usage.cache_write.unwrap_or(0));
        return total.saturating_sub(output_side.saturating_add(cache_side));
    }
    0
}

/// Judge one response: first applicable rung wins, never sum
/// two sources for the same response. Returns (judged
/// micro-USD, source rung, legs-complete flag).
pub fn judge_response(
    usage: Option<&TokenUsage>,
    rates: Option<&UsdRates>,
) -> (u64, CostSource, bool) {
    let Some(usage) = usage else {
        return (0, CostSource::Unavailable, false);
    };
    // Rung 1: upstream-undiscounted reported cost judges
    // directly unless it is an untrusted BYOK/$0-with-tokens figure,
    // which falls back to standard rates below.
    if let Some(upstream) = trusted_upstream_micro(usage) {
        return (upstream, CostSource::Upstream, usage.legs_complete);
    }
    let Some(rates) = rates else {
        return (0, CostSource::Unavailable, false);
    };
    judge_from_work(usage, rates)
}

fn judge_from_work(usage: &TokenUsage, rates: &UsdRates) -> (u64, CostSource, bool) {
    let has_token_basis = usage.prompt_tokens.is_some()
        || usage.completion_tokens.is_some()
        || usage.total_tokens.is_some();
    if !has_token_basis {
        // Usage object without any token figures (e.g. charged
        // cost only): nothing to price at standard rates —
        // blind for judging purposes, counted missing.
        return (0, CostSource::Unavailable, false);
    }
    let input_qty = inferred_input_uncached(usage);
    let billable_input = usage.prompt_tokens.unwrap_or_else(|| {
        input_qty
            .saturating_add(usage.cache_read.unwrap_or(0))
            .saturating_add(usage.cache_write.unwrap_or(0))
    });
    let (input_rate, cache_read_rate, cache_write_rate, output_rate, reasoning_rate) =
        effective_rates_for_prompt(rates, billable_input);
    // Rung 4: total-only (no prompt/completion split) —
    // total × max(input, output) standard rate, the
    // never-blind bound, labelled low-confidence (Estimated).
    if usage.prompt_tokens.is_none()
        && usage.completion_tokens.is_none()
        && usage.output_visible.is_none()
        && usage.input_uncached.is_none()
    {
        let total = usage.total_tokens.unwrap_or(0);
        return (
            price_micro([(total, input_rate.max(output_rate))]),
            CostSource::Estimated,
            false,
        );
    }
    // Rungs 2–3: known legs exact; unknown legs price at the
    // nearest superset quantity (unknown cache leg: its tokens
    // remain inside the prompt quantity at the input rate;
    // missing prompt_tokens infers uncached input from total_tokens
    // minus known legs; unknown reasoning split: all completion at
    // output rate).
    let output_qty = usage
        .output_visible
        .unwrap_or_else(|| usage.completion_tokens.unwrap_or(0));
    let micro_usd = price_micro([
        (input_qty, input_rate),
        (usage.cache_read.unwrap_or(0), cache_read_rate),
        (usage.cache_write.unwrap_or(0), cache_write_rate),
        (output_qty, output_rate),
        (usage.reasoning.unwrap_or(0), reasoning_rate),
    ]);
    let source = if usage.legs_complete {
        CostSource::Computed
    } else {
        CostSource::Estimated
    };
    (micro_usd, source, usage.legs_complete)
}

/// Billed-equivalent tokens for one response (reporting only):
/// the quantities [`judge_from_work`] prices, re-expressed in
/// input-rate tokens so cache legs weight by their catalogue
/// rate ratios (`cache_read_nano / input_nano`,
/// `cache_write_nano / input_nano`) instead of counting at par.
/// Upstream-reported responses convert the reported micro-USD
/// at the standard input rate; a declared-free model
/// (input rate 0) counts at par via `countable_tokens`.
/// Returns `(figure, incomplete)`: `figure` is `None` when no
/// usable usage or no rate card exists; `incomplete` is true
/// when a usage was present but its legs neither fully
/// reported nor reconciled to the reported total, or no
/// figure could be formed from it — the caller discloses the
/// count beside the pooled figure. Pure telemetry: never
/// consulted by any wall, pool, or ceiling.
pub fn billed_equivalent_tokens(
    usage: Option<&TokenUsage>,
    rates: Option<&UsdRates>,
) -> (Option<u64>, bool) {
    let Some(usage) = usage else {
        return (None, false);
    };
    // Reconciliation identity, not the `legs_complete` flag
    // (which demands every leg be reported and is false on the
    // vast majority of live responses): the leg-priced figure
    // is exact when all five legs were reported, or when the
    // reported legs reconcile to the reported total — an
    // unreported cache-write leg is then pinned at zero by
    // the identity itself.
    let incomplete = !(usage.all_legs_reported()
        || usage
            .total_tokens
            .is_some_and(|total| usage.reported_legs_sum() == total));
    let Some(rates) = rates else {
        return (None, true);
    };
    let has_token_basis = usage.prompt_tokens.is_some()
        || usage.completion_tokens.is_some()
        || usage.total_tokens.is_some();
    if !has_token_basis && trusted_upstream_micro(usage).is_none() {
        return (None, true);
    }
    let input_qty = inferred_input_uncached(usage);
    let billable_input = usage.prompt_tokens.unwrap_or_else(|| {
        input_qty
            .saturating_add(usage.cache_read.unwrap_or(0))
            .saturating_add(usage.cache_write.unwrap_or(0))
    });
    let (input_rate, cache_read_rate, cache_write_rate, output_rate, reasoning_rate) =
        effective_rates_for_prompt(rates, billable_input);
    // Upstream rung: convert the reported figure at the
    // standard input rate (micro-USD × 10⁹ recovers the
    // Σ qty × rate_nano scale `price_micro` divides back out).
    // The reported figure needs no leg reconstruction, so the
    // conversion is exact (incomplete = false); only the
    // declared-free fallback below reconstructs at par.
    if let Some(upstream) = trusted_upstream_micro(usage) {
        if input_rate == 0 {
            return (Some(super::r#loop::countable_tokens(usage)), incomplete);
        }
        let equiv = (upstream as u128 * 1_000_000_000) / input_rate as u128;
        return (Some(u64::try_from(equiv).unwrap_or(u64::MAX)), false);
    }
    if input_rate == 0 {
        return (Some(super::r#loop::countable_tokens(usage)), incomplete);
    }
    // Rung 4 mirror: total-only quantities convert at the max
    // standard rate, exactly as the judge prices them.
    if usage.prompt_tokens.is_none()
        && usage.completion_tokens.is_none()
        && usage.output_visible.is_none()
        && usage.input_uncached.is_none()
    {
        let total = usage.total_tokens.unwrap_or(0) as u128;
        let equiv = total * input_rate.max(output_rate) as u128 / input_rate as u128;
        return (Some(u64::try_from(equiv).unwrap_or(u64::MAX)), incomplete);
    }
    let output_qty = usage
        .output_visible
        .unwrap_or_else(|| usage.completion_tokens.unwrap_or(0));
    let weighted: u128 = [
        (input_qty, input_rate),
        (usage.cache_read.unwrap_or(0), cache_read_rate),
        (usage.cache_write.unwrap_or(0), cache_write_rate),
        (output_qty, output_rate),
        (usage.reasoning.unwrap_or(0), reasoning_rate),
    ]
    .iter()
    .map(|(tokens, rate_nano)| *tokens as u128 * *rate_nano as u128)
    .sum();
    let equiv = weighted / input_rate as u128;
    (Some(u64::try_from(equiv).unwrap_or(u64::MAX)), incomplete)
}

/// Resolve leg weights for one run (Slice B): per stage model,
/// read weight = card cache-read ratio milli + stage cushion
/// (capped at face 1000); write weight = card cache-write
/// ratio milli. Missing card/model/zero input rate falls back
/// to catalogue ratios (finder read 20‰ / write 1000‰,
/// verifier read 100‰ / write 1250‰). Reporting stage is
/// face identity. Base card only — weights are budget units,
/// not billing, so the long-context tier is ignored here.
pub fn resolve_leg_weights(
    rates: Option<&BTreeMap<String, UsdRates>>,
    finder_model: &str,
    verifier_model: &str,
    stage: super::r#loop::LegWeightStage,
) -> super::r#loop::LegWeights {
    use super::r#loop::{LegWeightStage, LegWeights};
    if stage == LegWeightStage::Reporting {
        return LegWeights::FACE;
    }
    let cushion = stage.cushion_milli();
    let pick = |model: &str, catalogue_read: u32, catalogue_write: u32| -> (u32, u32) {
        let card = rates.and_then(|m| m.get(model));
        let read = card
            .and_then(|r| super::capture::leg_milli(r.cache_read_nano, r.input_nano))
            .unwrap_or(catalogue_read);
        let write = card
            .and_then(|r| {
                let w = r.cache_write_nano.unwrap_or(r.input_nano);
                super::capture::leg_milli(w, r.input_nano)
            })
            .unwrap_or(catalogue_write);
        (read.saturating_add(cushion).min(1000), write)
    };
    let (finder_read_milli, finder_write_milli) = pick(finder_model, 20, 1000);
    let (verifier_read_milli, verifier_write_milli) = pick(verifier_model, 100, 1250);
    LegWeights {
        finder_read_milli,
        finder_write_milli,
        verifier_read_milli,
        verifier_write_milli,
    }
}

/// Per-leg standard rates with documented defaults applied
/// (cache_write ← input, reasoning ← output) and the
/// applicable prompt-size tier substituted per-leg.
///
/// Tier mechanisms by card source, never both on one card:
/// fetched `context_tiers` apply when total prompt
/// tokens are STRICTLY greater than the tier threshold —
/// only the highest applicable tier applies and its unset
/// legs inherit the base card (the publisher's override
/// semantics); a hand-written `long_context` applies at its
/// inclusive threshold. Fetched tiers win when present.
fn effective_rates_for_prompt(rates: &UsdRates, billable_input: u64) -> (u64, u64, u64, u64, u64) {
    let base = (
        rates.input_nano,
        rates.cache_read_nano,
        rates.cache_write_nano.unwrap_or(rates.input_nano),
        rates.output_nano,
        rates.reasoning_nano.unwrap_or(rates.output_nano),
    );
    if !rates.context_tiers.is_empty() {
        let mut best: Option<&UsdContextTier> = None;
        for tier in &rates.context_tiers {
            if billable_input > tier.threshold_tokens
                && best.is_none_or(|b| tier.threshold_tokens > b.threshold_tokens)
            {
                best = Some(tier);
            }
        }
        let Some(tier) = best else {
            return base;
        };
        return (
            tier.input_nano.unwrap_or(base.0),
            tier.cache_read_nano.unwrap_or(base.1),
            tier.cache_write_nano.unwrap_or(base.2),
            tier.output_nano.unwrap_or(base.3),
            tier.reasoning_nano.unwrap_or(base.4),
        );
    }
    let use_long = rates
        .long_context
        .as_ref()
        .is_some_and(|lc| lc.threshold_tokens > 0 && billable_input >= lc.threshold_tokens);
    if !use_long {
        return base;
    }
    let Some(lc) = &rates.long_context else {
        return base;
    };
    (
        lc.input_nano.unwrap_or(base.0),
        lc.cache_read_nano.unwrap_or(base.1),
        lc.cache_write_nano.unwrap_or(base.2),
        lc.output_nano.unwrap_or(base.3),
        lc.reasoning_nano.unwrap_or(base.4),
    )
}

/// Σ tokens × nano-rate priced to micro-USD, half-up, u128
/// intermediate (one response can carry ~10⁷ tokens × ~10¹⁰
/// nano = 10¹⁷ — beyond u64 headroom once summed naively).
fn price_micro<const N: usize>(lines: [(u64, u64); N]) -> u64 {
    let nano_tokens: u128 = lines
        .iter()
        .map(|(tokens, rate_nano)| *tokens as u128 * *rate_nano as u128)
        .sum();
    let micro = (nano_tokens + 500_000_000) / 1_000_000_000;
    u64::try_from(micro).unwrap_or(u64::MAX)
}

/// Worst-case per-million-token nano-USD rate across every base
/// leg (`input`, `cache_read`, `cache_write`, `output`,
/// `reasoning`) and every active prompt-size tier (`long_context`
/// with a positive threshold, and `context_tiers`). Used as the
/// conservative pre-history conversion rate in [`affordable_tokens`].
fn max_rate_nano(rates: &UsdRates) -> u64 {
    let mut max_rate = rates
        .input_nano
        .max(rates.cache_read_nano)
        .max(rates.cache_write_nano.unwrap_or(0))
        .max(rates.output_nano)
        .max(rates.reasoning_nano.unwrap_or(0));
    if let Some(lc) = rates
        .long_context
        .as_ref()
        .filter(|lc| lc.threshold_tokens > 0)
    {
        for rate in [
            lc.input_nano,
            lc.cache_read_nano,
            lc.cache_write_nano,
            lc.output_nano,
            lc.reasoning_nano,
        ]
        .into_iter()
        .flatten()
        {
            max_rate = max_rate.max(rate);
        }
    }
    for tier in &rates.context_tiers {
        for rate in [
            tier.input_nano,
            tier.cache_read_nano,
            tier.cache_write_nano,
            tier.output_nano,
            tier.reasoning_nano,
        ]
        .into_iter()
        .flatten()
        {
            max_rate = max_rate.max(rate);
        }
    }
    max_rate
}

/// Tokens affordable for `remaining_micro` at this run's
/// accumulated mix-weighted rate (judged µUSD per countable
/// token over the stage's responses so far); before anything
/// accumulates, the conservative max standard rate across all
/// base legs and prompt-size tiers converts. `u64::MAX` =
/// unbounded (declared-free model). Pure conversion: a `0`
/// result is possible for tiny remainders against huge rates;
/// callers clamp lane walls to ≥ 1.
pub fn affordable_tokens(
    remaining_micro: u64,
    rates: &UsdRates,
    acc_micro: u64,
    acc_tokens: u64,
) -> u64 {
    if acc_micro > 0 && acc_tokens > 0 {
        let affordable = (remaining_micro as u128 * acc_tokens as u128) / acc_micro as u128;
        return u64::try_from(affordable).unwrap_or(u64::MAX);
    }
    let rate = max_rate_nano(rates);
    if rate == 0 {
        return u64::MAX;
    }
    // µUSD → nano-USD (×1000) priced per-token at
    // rate_nano-per-million-tokens.
    let affordable = (remaining_micro as u128 * 1_000 * 1_000_000) / rate as u128;
    u64::try_from(affordable).unwrap_or(u64::MAX)
}

/// Thousands-grouped decimal (`1234567` -> "1,234,567").
/// Shared display helper for token/USD figures in review
/// comments (the sticky renderer and [`format_micro_usd`]).
pub(crate) fn group_thousands(n: u64) -> String {
    let digits = n.to_string();
    let bytes = digits.as_bytes();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, b) in bytes.iter().enumerate() {
        if i > 0 && (bytes.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(*b as char);
    }
    out
}

/// Render integer micro-USD as a dollar string with trailing
/// zeros trimmed and the dollar part thousands-grouped
/// (`301_200` -> `0.3012`, `1_500_000` -> `1.5`,
/// `1_234_567_890_000` -> `1,234,567.89`, `0` -> `0`).
pub fn format_micro_usd(micro: u64) -> String {
    let dollars = micro / 1_000_000;
    let fraction = micro % 1_000_000;
    if fraction == 0 {
        return group_thousands(dollars);
    }
    let mut frac = format!("{fraction:06}");
    while frac.ends_with('0') {
        frac.pop();
    }
    format!("{}.{}", group_thousands(dollars), frac)
}

/// Render integer micro-USD as a cents-level dollar string
/// (compact judged line): always two fraction digits,
/// thousands-grouped (`171_537` -> `0.17`, `500_000` ->
/// `0.50`, `0` -> `0.00`). Rounds half-up at the
/// half-cent; display only — accounting stays in micro.
pub fn format_micro_usd_cents(micro: u64) -> String {
    let cents_total = micro.saturating_add(5_000) / 10_000;
    format!(
        "{}.{:02}",
        group_thousands(cents_total / 100),
        cents_total % 100
    )
}
