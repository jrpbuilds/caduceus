//! Gateway catalog parsing: experiential + OpenRouter entry shapes.

use std::collections::BTreeMap;

use crate::infra::config::{UsdContextTier, UsdRates};

/// Derive the models-catalog URL from the chat gateway base:
/// completions post to `{base}/chat/completions`, so a base
/// already ending in `/v1` takes `/models`; a bare host base
/// takes `/v1/models` (both verified gateway shapes).
pub fn models_url(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.ends_with("/v1") {
        format!("{trimmed}/models")
    } else {
        format!("{trimmed}/v1/models")
    }
}

fn leg_nano(entry: &serde_json::Value, key: &str) -> Option<u64> {
    entry.get(key)?.as_u64()
}

/// Parse one catalog entry into a rate card. `None` (skip) when
/// the entry is malformed or any required leg is unknown
/// (`null`/missing/non-integer): unknown is never free, and one
/// bad entry never poisons the fetch.
fn parse_catalog_entry(entry: &serde_json::Value) -> Option<(String, UsdRates)> {
    let id = entry.get("id")?.as_str()?.to_string();
    if id.is_empty() {
        return None;
    }
    let pricing = entry.get("pricing")?;
    let input_nano = leg_nano(pricing, "input_nano_usd_per_million_tokens")?;
    let cache_read_nano = leg_nano(pricing, "cached_input_nano_usd_per_million_tokens")?;
    let output_nano = leg_nano(pricing, "output_nano_usd_per_million_tokens")?;
    let cache_write_nano = leg_nano(pricing, "cache_write_nano_usd_per_million_tokens");
    Some((
        id,
        UsdRates {
            input_nano,
            cache_read_nano,
            cache_write_nano,
            output_nano,
            reasoning_nano: None,
            long_context: None,
            context_tiers: Vec::new(),
        },
    ))
}

/// Exact decimal USD-per-token string → nano-USD per million
/// tokens (×10^15), checked `u128` intermediate, never float.
/// Rejects signs, exponents, empty integer parts, a trailing
/// dot with no fraction, and >15 fractional digits (precision
/// beyond nano-per-million exactness); the `"-1"`
/// no-fixed-price sentinel rejects via its sign. Callers map
/// `None` to skip-entry (required legs) or unset-leg
/// (optional legs).
fn decimal_usd_to_nano_per_million(s: &str) -> Option<u64> {
    let (int_part, frac_part) = match s.split_once('.') {
        Some((i, f)) => (i, f),
        None => (s, ""),
    };
    if int_part.is_empty() || !int_part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if frac_part.len() > 15 || !frac_part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if s.contains('.') && frac_part.is_empty() {
        return None;
    }
    let int_val: u128 = int_part.parse().ok()?;
    let mut frac_val: u128 = if frac_part.is_empty() {
        0
    } else {
        frac_part.parse().ok()?
    };
    for _ in frac_part.len()..15 {
        frac_val *= 10;
    }
    let nano = int_val
        .checked_mul(1_000_000_000_000_000)?
        .checked_add(frac_val)?;
    u64::try_from(nano).ok()
}

/// One OpenRouter price leg by key: absent, malformed, or
/// the `"-1"` sentinel all read as `None` (the sentinel
/// rejects in the decimal parse). Required-leg callers
/// propagate the `None` (skip the entry); optional-leg
/// callers keep it unset, defaulting downstream exactly
/// like an absent experiential leg.
fn decimal_leg(pricing: &serde_json::Value, key: &str) -> Option<u64> {
    decimal_usd_to_nano_per_million(pricing.get(key)?.as_str()?)
}

/// One override-entry price leg, three-way: outer `None` =
/// malformed (present but non-string or unparsable — the
/// whole entry is skipped, fail-closed); `Some(None)` =
/// absent or the `"-1"` sentinel (inherit the base leg);
/// `Some(Some(v))` = priced (explicit `"0"` included).
fn override_leg(
    obj: &serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Option<Option<u64>> {
    match obj.get(key) {
        None => Some(None),
        Some(v) => {
            let s = v.as_str()?;
            if s == "-1" {
                Some(None)
            } else {
                decimal_usd_to_nano_per_million(s).map(Some)
            }
        }
    }
}

/// Parse `pricing.overrides[]` into prompt-size tiers (#822).
/// Only entries whose sole condition is `min_prompt_tokens`
/// are mapped; `utc_*` time-window entries and entries with
/// unrecognized keys are skipped (publisher guidance: skip
/// entries carrying condition fields we do not recognize).
/// Documented price keys we do not map (`request`, `image`,
/// …) are ignored per-key. Tiers come back sorted ascending
/// by threshold; duplicate thresholds keep the last entry.
fn parse_override_tiers(pricing: &serde_json::Value) -> Vec<UsdContextTier> {
    const KNOWN_KEYS: [&str; 15] = [
        "min_prompt_tokens",
        "utc_start",
        "utc_end",
        "utc_days",
        "prompt",
        "completion",
        "input_cache_read",
        "input_cache_write",
        "internal_reasoning",
        "request",
        "image",
        "web_search",
        "audio",
        "input_audio_cache",
        "input_cache_write_1h",
    ];
    let Some(entries) = pricing.get("overrides").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut tiers: Vec<UsdContextTier> = Vec::new();
    for entry in entries {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        if obj.contains_key("utc_start")
            || obj.contains_key("utc_end")
            || obj.contains_key("utc_days")
        {
            continue;
        }
        if obj.keys().any(|k| !KNOWN_KEYS.contains(&k.as_str())) {
            continue;
        }
        let Some(threshold) = obj.get("min_prompt_tokens").and_then(|v| v.as_f64()) else {
            continue;
        };
        if !threshold.is_finite() || threshold < 0.0 || threshold > u64::MAX as f64 {
            continue;
        }
        // Strictly-greater semantics on integer token counts:
        // prompt > N ⟺ prompt > floor(N), so flooring is exact.
        let threshold_tokens = threshold.floor() as u64;
        let Some(input_nano) = override_leg(obj, "prompt") else {
            continue;
        };
        let Some(cache_read_nano) = override_leg(obj, "input_cache_read") else {
            continue;
        };
        let Some(cache_write_nano) = override_leg(obj, "input_cache_write") else {
            continue;
        };
        let Some(output_nano) = override_leg(obj, "completion") else {
            continue;
        };
        let Some(reasoning_nano) = override_leg(obj, "internal_reasoning") else {
            continue;
        };
        if input_nano.is_none()
            && cache_read_nano.is_none()
            && cache_write_nano.is_none()
            && output_nano.is_none()
            && reasoning_nano.is_none()
        {
            continue;
        }
        tiers.push(UsdContextTier {
            threshold_tokens,
            input_nano,
            cache_read_nano,
            cache_write_nano,
            output_nano,
            reasoning_nano,
        });
    }
    tiers.sort_by_key(|t| t.threshold_tokens);
    let mut deduped: Vec<UsdContextTier> = Vec::with_capacity(tiers.len());
    for tier in tiers {
        match deduped.last_mut() {
            Some(last) if last.threshold_tokens == tier.threshold_tokens => *last = tier,
            _ => deduped.push(tier),
        }
    }
    deduped
}

/// Parse one OpenRouter-shaped catalog entry (`pricing.prompt`
/// etc. as decimal USD-per-token strings) into a rate card.
/// Required legs (`prompt`, `completion`, `input_cache_read`)
/// that are missing, `"-1"`, or malformed skip the entry —
/// unknown is never free; `0` is priced-free.
fn parse_openrouter_entry(entry: &serde_json::Value) -> Option<(String, UsdRates)> {
    let id = entry.get("id")?.as_str()?.to_string();
    if id.is_empty() {
        return None;
    }
    let pricing = entry.get("pricing")?;
    Some((
        id,
        UsdRates {
            input_nano: decimal_leg(pricing, "prompt")?,
            cache_read_nano: decimal_leg(pricing, "input_cache_read")?,
            cache_write_nano: decimal_leg(pricing, "input_cache_write"),
            output_nano: decimal_leg(pricing, "completion")?,
            reasoning_nano: decimal_leg(pricing, "internal_reasoning"),
            long_context: None,
            context_tiers: parse_override_tiers(pricing),
        },
    ))
}

/// Leniently parse a `/v1/models` payload: entries that fail
/// their shape's parser (`parse_catalog_entry` or
/// `parse_openrouter_entry`) are skipped, never fatal. A payload
/// without a `data` array yields an empty map (typed as an
/// empty success by the caller only when the HTTP status was
/// 200 — a 200 with no models is a gateway that prices nothing
/// we can use, and the previous cache stays authoritative).
pub fn parse_pricing_cards(payload: &serde_json::Value) -> BTreeMap<String, UsdRates> {
    let mut cards = BTreeMap::new();
    let Some(data) = payload.get("data").and_then(|v| v.as_array()) else {
        return cards;
    };
    for entry in data {
        // Shape-sniff (#822): OpenRouter-shaped entries carry
        // decimal-string `pricing.prompt`; the experiential
        // gateway shape carries integer nano fields instead.
        // A hybrid entry takes the OpenRouter reading.
        let parsed = if entry
            .get("pricing")
            .and_then(|p| p.get("prompt"))
            .is_some_and(|v| v.is_string())
        {
            parse_openrouter_entry(entry)
        } else {
            parse_catalog_entry(entry)
        };
        if let Some((id, card)) = parsed {
            cards.insert(id, card);
        }
    }
    cards
}
