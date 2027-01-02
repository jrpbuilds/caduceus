//! Gateway catalog parsing: experiential + OpenRouter entry shapes.

use std::collections::BTreeMap;

use crate::infra::config::{UsdContextTier, UsdRates};
use crate::review::engine::finder::MIN_RESERVED_CONTEXT_WINDOW_TOKENS;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GatewayCatalog {
    pub pricing: BTreeMap<String, UsdRates>,
    pub context_windows: BTreeMap<String, u64>,
}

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

/// `None` when any required leg is unknown (`null`/missing/
/// non-integer): unknown is never free, and one bad entry never poisons the fetch.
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

/// Exact decimal USD-per-token → nano-USD per million (×10^15,
/// checked `u128`, never float). Rejects signs (so the `"-1"`
/// no-fixed-price sentinel rejects here), exponents, an empty
/// integer part, a trailing dot, and >15 fractional digits.
/// Callers map `None` to skip-entry (required) or unset-leg (optional).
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

/// One OpenRouter leg: absent, malformed, or the `"-1"` sentinel
/// reads as `None`. Required-leg callers skip the entry;
/// optional-leg callers keep the leg unset (downstream default).
fn decimal_leg(pricing: &serde_json::Value, key: &str) -> Option<u64> {
    decimal_usd_to_nano_per_million(pricing.get(key)?.as_str()?)
}

/// Three-way override leg: outer `None` = malformed (entry
/// skipped, fail-closed); `Some(None)` = absent or `"-1"` (inherit
/// base); `Some(Some(v))` = priced (`"0"` included).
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

/// `overrides[]` → prompt-size tiers: only entries whose sole
/// condition is `min_prompt_tokens` map (`utc_*` and unrecognized
/// condition keys skip); unmapped price keys are ignored per-key.
/// Ascending by threshold; duplicate thresholds keep the last entry.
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

/// Required legs missing, `"-1"`, or malformed skip the entry
/// (unknown is never free); `0` is priced-free.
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

/// Entries failing their shape parser are skipped, never fatal;
/// a payload without a `data` array yields an empty map. Empty is
/// a typed success (HTTP 200) — callers keep the previous cache.
pub fn parse_pricing_cards(payload: &serde_json::Value) -> BTreeMap<String, UsdRates> {
    let mut cards = BTreeMap::new();
    let Some(data) = payload.get("data").and_then(|v| v.as_array()) else {
        return cards;
    };
    for entry in data {
        // Shape-sniff: a string `pricing.prompt` marks the OpenRouter
        // shape; a hybrid entry takes the OpenRouter reading.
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

fn valid_window(value: Option<&serde_json::Value>) -> Option<u64> {
    value?
        .as_u64()
        .filter(|&n| n > MIN_RESERVED_CONTEXT_WINDOW_TOKENS)
}

pub fn parse_context_windows(payload: &serde_json::Value) -> BTreeMap<String, u64> {
    let mut windows = BTreeMap::new();
    let Some(data) = payload.get("data").and_then(|v| v.as_array()) else {
        return windows;
    };
    for entry in data {
        let Some(id) = entry
            .get("id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let direct = valid_window(entry.get("context_length"));
        let top = valid_window(
            entry
                .get("top_provider")
                .and_then(|tp| tp.get("context_length")),
        );
        let openrouter = match (direct, top) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        };
        let window = openrouter
            .or_else(|| valid_window(entry.get("max_model_len")))
            .or_else(|| valid_window(entry.get("context_window")));
        if let Some(window) = window {
            windows.insert(id.to_string(), window);
        }
    }
    windows
}

pub fn parse_gateway_catalog(payload: &serde_json::Value) -> GatewayCatalog {
    GatewayCatalog {
        pricing: parse_pricing_cards(payload),
        context_windows: parse_context_windows(payload),
    }
}
