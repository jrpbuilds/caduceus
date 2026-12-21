//! On-disk pricing cache: schema, tolerant card decode, load/store.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::fetch::refresh_throttled;
use crate::infra::config::{UsdContextTier, UsdLongContextRates, UsdRates};
use crate::infra::error::{CaduceusError, CaduceusResult};

/// Cache file name inside the state dir.
pub const PRICING_CACHE_FILE: &str = "pricing-cache.json";

/// Freshness window: a cache younger than this resolves as
/// "fetched", older as "stale" (stale still binds).
pub const PRICING_CACHE_TTL_SECS: i64 = 24 * 60 * 60;

/// On-disk cache schema version: bumped only on a breaking
/// decode change. Files written before versioning carry no
/// field and read as version 0. A future version is treated
/// as absent rather than salvaged: its leg meanings are
/// unknown to this binary, and salvaged rates would feed
/// ceiling enforcement unchecked. Version 2 (#822) added
/// per-card `context_tiers`; the bump keeps pre-tier binaries
/// from silently dropping tiers they cannot price.
pub const PRICING_CACHE_SCHEMA_VERSION: u32 = 2;

/// On-disk pricing cache: raw cards plus when they were fetched.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedPricing {
    #[serde(default)]
    pub schema_version: u32,
    pub fetched_at_unix: i64,
    pub models: BTreeMap<String, UsdRates>,
}

impl CachedPricing {
    /// A cache stamped at the current schema version.
    pub fn new(fetched_at_unix: i64, models: BTreeMap<String, UsdRates>) -> Self {
        Self {
            schema_version: PRICING_CACHE_SCHEMA_VERSION,
            fetched_at_unix,
            models,
        }
    }

    /// Fresh iff fetched within [`PRICING_CACHE_TTL_SECS`] of
    /// `now_unix` (a future stamp — clock skew — also reads
    /// fresh rather than forcing a refetch loop).
    pub fn is_fresh(&self, now_unix: i64) -> bool {
        now_unix.saturating_sub(self.fetched_at_unix) <= PRICING_CACHE_TTL_SECS
    }
}

/// `<state_dir>/pricing-cache.json`.
pub fn pricing_cache_path(state_dir: &Path) -> PathBuf {
    state_dir.join(PRICING_CACHE_FILE)
}

/// Tolerant per-entry card decode for the cache path:
/// unknown fields are ignored (the config path keeps
/// `deny_unknown_fields` — only persisted caches drift), and
/// an entry with a missing/malformed required leg decodes to
/// `None` (skipped, unknown ≠ free) instead of poisoning the
/// whole file. A present but malformed `long_context` tier
/// or `context_tiers` payload also skips the entry: falling
/// back to base legs would price tiered requests under the
/// tier and under-count spend against the ceiling.
fn decode_cache_card(value: &serde_json::Value) -> Option<UsdRates> {
    let obj = value.as_object()?;
    let input_nano = obj.get("input_nano")?.as_u64()?;
    let cache_read_nano = obj.get("cache_read_nano")?.as_u64()?;
    let output_nano = obj.get("output_nano")?.as_u64()?;
    let long_context = match obj.get("long_context") {
        None | Some(serde_json::Value::Null) => None,
        Some(tier) => Some(decode_cache_tier(tier)?),
    };
    // Fetched prompt-size tiers (#822) round-trip through the
    // cache like every other leg. A present but malformed
    // `context_tiers` payload skips the entry for the same
    // reason as `long_context`: salvaging to tierless would
    // price tiered requests at base rates and under-count
    // spend against the ceiling.
    let context_tiers = match obj.get("context_tiers") {
        None | Some(serde_json::Value::Null) => Vec::new(),
        Some(tiers) => decode_cache_tiers(tiers)?,
    };
    Some(UsdRates {
        input_nano,
        cache_read_nano,
        cache_write_nano: obj.get("cache_write_nano").and_then(|v| v.as_u64()),
        output_nano,
        reasoning_nano: obj.get("reasoning_nano").and_then(|v| v.as_u64()),
        long_context,
        context_tiers,
    })
}

/// Tolerant tier decode for the cache path: unknown fields
/// are ignored, but a present leg of the wrong type (or a
/// missing `threshold_tokens`) fails the tier. Explicit
/// `null` legs read as unset, matching `Option` decoding.
fn decode_cache_tier(value: &serde_json::Value) -> Option<UsdLongContextRates> {
    let obj = value.as_object()?;
    let leg = |name: &str| -> Option<Option<u64>> {
        match obj.get(name) {
            None | Some(serde_json::Value::Null) => Some(None),
            Some(v) => v.as_u64().map(Some),
        }
    };
    Some(UsdLongContextRates {
        threshold_tokens: obj.get("threshold_tokens")?.as_u64()?,
        input_nano: leg("input_nano")?,
        cache_read_nano: leg("cache_read_nano")?,
        cache_write_nano: leg("cache_write_nano")?,
        output_nano: leg("output_nano")?,
        reasoning_nano: leg("reasoning_nano")?,
    })
}

/// Tolerant tiers-array decode for the cache path, mirroring
/// [`decode_cache_tier`]: the value must be an array of tier
/// objects; unknown fields are ignored, but a non-array
/// payload, a non-object element, a missing
/// `threshold_tokens`, or a wrongly-typed leg fails the
/// whole entry.
fn decode_cache_tiers(value: &serde_json::Value) -> Option<Vec<UsdContextTier>> {
    let arr = value.as_array()?;
    let mut tiers = Vec::with_capacity(arr.len());
    for element in arr {
        let obj = element.as_object()?;
        let leg = |name: &str| -> Option<Option<u64>> {
            match obj.get(name) {
                None | Some(serde_json::Value::Null) => Some(None),
                Some(v) => v.as_u64().map(Some),
            }
        };
        tiers.push(UsdContextTier {
            threshold_tokens: obj.get("threshold_tokens")?.as_u64()?,
            input_nano: leg("input_nano")?,
            cache_read_nano: leg("cache_read_nano")?,
            cache_write_nano: leg("cache_write_nano")?,
            output_nano: leg("output_nano")?,
            reasoning_nano: leg("reasoning_nano")?,
        });
    }
    Some(tiers)
}

/// Load the cache file if present. Decoding is tolerant:
/// schema version is read when present (absent = the
/// pre-versioning 0; a future version warns and is treated
/// as absent), and each model entry decodes independently —
/// one bad entry never
/// discards the rest. Missing, unreadable, and corrupt all
/// read as `None` (resolution falls through to unresolved)
/// with a warning naming the file. Missing warns only while
/// no failed refresh is throttled, so the per-tick read
/// cannot spam logs at poll cadence. Unreadable — the file
/// exists but the read itself fails (e.g. a permission
/// fault) — always warns: conflating it with missing would
/// hide an operator fault an operator can fix. Corrupt
/// warns as corrupt. The cache is an optimization, never a
/// load fault.
/// Downgrade note (#822): tiered files carry schema version
/// 2, which a pre-tier binary refuses as a future version →
/// treated absent, self-healing on the next fetch. (Without
/// the bump, a pre-tier binary's tolerant per-key decode
/// would accept the file, drop `context_tiers`, and silently
/// price tiered prompts at base rates.) This binary reads
/// older versions tierless, matching their contents.
pub fn load_pricing_cache(state_dir: &Path) -> Option<CachedPricing> {
    let path = pricing_cache_path(state_dir);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if !refresh_throttled() {
                tracing::warn!(
                    event = "usd_pricing_cache_missing",
                    path = %path.display(),
                    "pricing cache missing; treating as absent"
                );
            }
            return None;
        }
        Err(err) => {
            tracing::warn!(
                event = "usd_pricing_cache_unreadable",
                path = %path.display(),
                error = %err,
                "pricing cache unreadable; treating as absent"
            );
            return None;
        }
    };
    let root: serde_json::Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(err) => {
            tracing::warn!(
                event = "usd_pricing_cache_corrupt",
                path = %path.display(),
                error = %err,
                "pricing cache corrupt; treating as absent"
            );
            return None;
        }
    };
    let Some(obj) = root.as_object() else {
        tracing::warn!(
            event = "usd_pricing_cache_corrupt",
            path = %path.display(),
            "pricing cache root is not an object; treating as absent"
        );
        return None;
    };
    let schema_version = obj
        .get("schema_version")
        .and_then(|v| v.as_u64())
        .map(|v| u32::try_from(v).unwrap_or(u32::MAX))
        .unwrap_or(0);
    if schema_version > PRICING_CACHE_SCHEMA_VERSION {
        tracing::warn!(
            event = "usd_pricing_cache_future_version",
            path = %path.display(),
            version = schema_version,
            supported = PRICING_CACHE_SCHEMA_VERSION,
            "pricing cache schema is newer than this binary; treating as absent"
        );
        return None;
    }
    let Some(models_obj) = obj.get("models").and_then(|v| v.as_object()) else {
        tracing::warn!(
            event = "usd_pricing_cache_corrupt",
            path = %path.display(),
            "pricing cache has no models object; treating as absent"
        );
        return None;
    };
    let fetched_at_unix = obj
        .get("fetched_at_unix")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let mut models = BTreeMap::new();
    let mut skipped = 0usize;
    for (model, entry) in models_obj {
        match decode_cache_card(entry) {
            Some(card) => {
                models.insert(model.clone(), card);
            }
            None => skipped += 1,
        }
    }
    if skipped > 0 {
        tracing::warn!(
            event = "usd_pricing_cache_entries_skipped",
            path = %path.display(),
            skipped = skipped,
            "pricing cache entries skipped (malformed or unknown legs)"
        );
    }
    Some(CachedPricing {
        schema_version,
        fetched_at_unix,
        models,
    })
}

/// Persist cards atomically at 0600 (shared state-write
/// primitive; the file carries no secrets but sits beside state
/// that does).
pub fn store_pricing_cache(state_dir: &Path, cache: &CachedPricing) -> CaduceusResult<()> {
    let body = serde_json::to_vec_pretty(cache)
        .map_err(|err| CaduceusError::Other(format!("serialize pricing cache: {err}")))?;
    crate::infra::install::atomic_write_0600(&pricing_cache_path(state_dir), &body)
}
