//! On-disk pricing cache: schema, tolerant card decode, load/store.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::fetch::refresh_throttled;
use crate::infra::config::{UsdContextTier, UsdLongContextRates, UsdRates};
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::review::engine::finder::MIN_RESERVED_CONTEXT_WINDOW_TOKENS;

pub const PRICING_CACHE_FILE: &str = "pricing-cache.json";
pub const CONTEXT_WINDOW_CACHE_FILE: &str = "context-window-cache.json";

/// Freshness window: younger reads fresh, older stale — stale still binds.
pub const PRICING_CACHE_TTL_SECS: i64 = 24 * 60 * 60;
pub const CONTEXT_WINDOW_CACHE_TTL_SECS: i64 = 24 * 60 * 60;

/// Schema version: absent (pre-versioning files) reads as 0. A
/// future version reads as absent, never salvaged: its leg meanings
/// are unknown here, and salvaged rates would feed ceiling
/// enforcement unchecked. V1 carries per-card `context_tiers`, so
/// a binary that cannot read tiers refuses tiered files instead
/// of dropping tiers.
pub const PRICING_CACHE_SCHEMA_VERSION: u32 = 1;
pub const CONTEXT_WINDOW_CACHE_SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedContextWindows {
    #[serde(default)]
    pub schema_version: u32,
    pub fetched_at_unix: i64,
    pub models: BTreeMap<String, u64>,
}

impl CachedContextWindows {
    pub fn new(fetched_at_unix: i64, models: BTreeMap<String, u64>) -> Self {
        Self {
            schema_version: CONTEXT_WINDOW_CACHE_SCHEMA_VERSION,
            fetched_at_unix,
            models,
        }
    }

    pub fn is_fresh(&self, now_unix: i64) -> bool {
        now_unix.saturating_sub(self.fetched_at_unix) <= CONTEXT_WINDOW_CACHE_TTL_SECS
    }
}

pub fn context_window_cache_path(state_dir: &Path) -> PathBuf {
    state_dir.join(CONTEXT_WINDOW_CACHE_FILE)
}

/// Load cached gateway context windows; `NotFound` returns `None` silently.
/// Future schema versions are refused and invalid entries skipped individually.
pub fn load_context_window_cache(state_dir: &Path) -> Option<CachedContextWindows> {
    let path = context_window_cache_path(state_dir);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
        Err(err) => {
            tracing::warn!(
                event = "context_window_cache_unreadable",
                path = %path.display(),
                error = %err,
                "context window cache unreadable; treating as absent"
            );
            return None;
        }
    };
    let root: serde_json::Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(err) => {
            tracing::warn!(
                event = "context_window_cache_corrupt",
                path = %path.display(),
                error = %err,
                "context window cache corrupt; treating as absent"
            );
            return None;
        }
    };
    let Some(obj) = root.as_object() else {
        tracing::warn!(
            event = "context_window_cache_corrupt",
            path = %path.display(),
            "context window cache root is not an object; treating as absent"
        );
        return None;
    };
    let schema_version = obj
        .get("schema_version")
        .and_then(|v| v.as_u64())
        .map(|v| u32::try_from(v).unwrap_or(u32::MAX))
        .unwrap_or(0);
    if schema_version > CONTEXT_WINDOW_CACHE_SCHEMA_VERSION {
        tracing::warn!(
            event = "context_window_cache_future_version",
            path = %path.display(),
            version = schema_version,
            supported = CONTEXT_WINDOW_CACHE_SCHEMA_VERSION,
            "context window cache schema is newer than this binary; treating as absent"
        );
        return None;
    }
    let Some(models_obj) = obj.get("models").and_then(|v| v.as_object()) else {
        tracing::warn!(
            event = "context_window_cache_corrupt",
            path = %path.display(),
            "context window cache has no models object; treating as absent"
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
        match entry
            .as_u64()
            .filter(|&n| n > MIN_RESERVED_CONTEXT_WINDOW_TOKENS)
        {
            Some(window) => {
                models.insert(model.clone(), window);
            }
            None => skipped += 1,
        }
    }
    if skipped > 0 {
        tracing::warn!(
            event = "context_window_cache_entries_skipped",
            path = %path.display(),
            skipped = skipped,
            "context window cache entries skipped (non-integer or below reserved minimum)"
        );
    }
    Some(CachedContextWindows {
        schema_version,
        fetched_at_unix,
        models,
    })
}

pub fn store_context_window_cache(
    state_dir: &Path,
    cache: &CachedContextWindows,
) -> CaduceusResult<()> {
    let body = serde_json::to_vec_pretty(cache)
        .map_err(|err| CaduceusError::Other(format!("serialize context window cache: {err}")))?;
    crate::infra::install::atomic_write_0600(&context_window_cache_path(state_dir), &body)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedPricing {
    #[serde(default)]
    pub schema_version: u32,
    pub fetched_at_unix: i64,
    pub models: BTreeMap<String, UsdRates>,
}

impl CachedPricing {
    pub fn new(fetched_at_unix: i64, models: BTreeMap<String, UsdRates>) -> Self {
        Self {
            schema_version: PRICING_CACHE_SCHEMA_VERSION,
            fetched_at_unix,
            models,
        }
    }

    /// Fresh within [`PRICING_CACHE_TTL_SECS`]; a future stamp (clock
    /// skew) also reads fresh rather than forcing a refetch loop.
    pub fn is_fresh(&self, now_unix: i64) -> bool {
        now_unix.saturating_sub(self.fetched_at_unix) <= PRICING_CACHE_TTL_SECS
    }
}

pub fn pricing_cache_path(state_dir: &Path) -> PathBuf {
    state_dir.join(PRICING_CACHE_FILE)
}

/// Tolerant cache-path decode: unknown fields are ignored (only
/// persisted caches drift; the config path stays strict). A missing
/// or malformed required leg — tier payloads included — decodes to
/// `None`: skip the entry (unknown ≠ free) rather than salvage to
/// base legs and under-count spend against the ceiling.
fn decode_cache_card(value: &serde_json::Value) -> Option<UsdRates> {
    let obj = value.as_object()?;
    let input_nano = obj.get("input_nano")?.as_u64()?;
    let cache_read_nano = obj.get("cache_read_nano")?.as_u64()?;
    let output_nano = obj.get("output_nano")?.as_u64()?;
    let long_context = match obj.get("long_context") {
        None | Some(serde_json::Value::Null) => None,
        Some(tier) => Some(decode_cache_tier(tier)?),
    };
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

/// Tolerant tier decode: a present leg of the wrong type (or a
/// missing `threshold_tokens`) fails the tier; `null` reads unset.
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

/// Tolerant tiers-array decode, mirroring [`decode_cache_tier`]:
/// non-array payloads, non-object elements, a missing
/// `threshold_tokens`, or a wrongly-typed leg fail the whole entry.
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

/// Load the cache if present; `None` when missing, unreadable, or
/// corrupt (resolution falls through — never a load fault), each
/// warning naming the file. Missing warns only while no failed
/// refresh is throttled, so per-tick reads cannot spam logs; unreadable
/// and corrupt always warn — conflating unreadable with missing
/// would hide a fixable operator fault. A future schema version
/// warns and reads as absent; older versions read tierless. Entries
/// decode independently: one bad entry never discards the rest.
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

/// Persist atomically at 0600: the file carries no secrets but sits
/// beside state that does.
pub fn store_pricing_cache(state_dir: &Path, cache: &CachedPricing) -> CaduceusResult<()> {
    let body = serde_json::to_vec_pretty(cache)
        .map_err(|err| CaduceusError::Other(format!("serialize pricing cache: {err}")))?;
    crate::infra::install::atomic_write_0600(&pricing_cache_path(state_dir), &body)
}
