//! USD judging (CAD-119, fairness basis): canonical legs priced
//! at operator-configured standard undiscounted nano-USD rates;
//! gateway-reported upstream-undiscounted cost preferred where
//! exposed (rung 1); charged/discounted amounts are telemetry
//! and never judge. All accounting is integer micro-USD —
//! per-response cost = Σ leg_tokens × rate_nano / 10⁹, half-up.

use crate::infra::config::UsdRates;
use crate::review::TokenUsage;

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
#[derive(Clone, Copy, Debug, Default)]
pub struct UsdAccumulator {
    pub micro_usd: u64,
    pub tokens: u64,
    pub missing: usize,
    pub upstream_micro: u64,
    pub computed_micro: u64,
    pub estimated_micro: u64,
}

impl UsdAccumulator {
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
        }
        if source == CostSource::Unavailable {
            self.missing += 1;
        }
    }

    pub fn accumulate(&mut self, responses: &[Option<TokenUsage>], rates: Option<&UsdRates>) {
        for response in responses {
            self.add(response.as_ref(), rates);
        }
    }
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
    // directly; operator rates are not consulted for this
    // response (validation still required them at load for the
    // fallback rungs and divergence cross-checks).
    if let Some(upstream) = usage.upstream_micro_usd {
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
    let billable_input = usage.prompt_tokens.unwrap_or_else(|| {
        usage
            .input_uncached
            .unwrap_or(0)
            .saturating_add(usage.cache_read.unwrap_or(0))
            .saturating_add(usage.cache_write.unwrap_or(0))
    });
    let use_long = rates
        .long_context
        .as_ref()
        .is_some_and(|lc| lc.threshold_tokens > 0 && billable_input >= lc.threshold_tokens);
    let (input_rate, cache_read_rate, cache_write_rate, output_rate, reasoning_rate) =
        effective_rates(rates, use_long);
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
    // unknown reasoning split: all completion at output rate —
    // the adapter already folds completion into output_visible
    // in that case).
    let input_qty = usage
        .input_uncached
        .unwrap_or_else(|| usage.prompt_tokens.unwrap_or(0));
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

/// Per-leg standard rates with documented defaults applied
/// (cache_write ← input, reasoning ← output) and the
/// long-context tier substituted per-leg when selected.
fn effective_rates(rates: &UsdRates, use_long: bool) -> (u64, u64, u64, u64, u64) {
    let base = (
        rates.input_nano,
        rates.cache_read_nano,
        rates.cache_write_nano.unwrap_or(rates.input_nano),
        rates.output_nano,
        rates.reasoning_nano.unwrap_or(rates.output_nano),
    );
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

/// Tokens affordable for `remaining_micro` at this run's
/// accumulated mix-weighted rate (judged µUSD per countable
/// token over the stage's responses so far); before anything
/// accumulates, the conservative max(input, output) standard
/// rate converts. `u64::MAX` = unbounded (declared-free model).
/// Pure conversion: a `0` result is possible for tiny remainders
/// against huge rates; callers clamp lane walls to ≥ 1.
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
    let rate = rates.input_nano.max(rates.output_nano);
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
