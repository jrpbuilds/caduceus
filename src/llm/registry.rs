//! models.dev registry fallback for gateways with no pricing
//! API: LiteLLM-proxy and direct OpenAI-compatible
//! installs whose `/models` carries no pricing fields resolve
//! stage-model rates from the public models.dev catalog
//! (`GET https://models.dev/api.json`, keyless) instead of
//! hand-written `usd_rates`.
//!
//! Precedence (per model, enforced at config load and tick
//! apply): config override > fresh gateway card (cache age
//! ≤24h) > registry card (registry fetch age ≤7d — older is
//! treated as absent) > stale gateway cache > unresolved.
//! With `usd_ceiling` set an unresolved stage model still
//! refuses load (Jake 2026-12-20 STILL REFUSE ruling); a
//! config override ahead of the registry is the explicit
//! operator door.
//!
//! Registry cards are deliberately kept OUT of
//! [`super::pricing`]'s fetch map: provenance and precedence
//! would be lost in a flattened merge. The registry has its
//! own index (provider-scoped), its own cache file
//! (`registry-pricing-cache.json`, born schema-versioned
//! with tolerant per-entry salvage decode), and meets the
//! gateway side only at per-model resolution.
//!
//! Alias rules (exact → normalise → miss): exact key /
//! `canonical_model_id` match; vendor-scoped match for
//! `vendor/model` ids; bare-id match only when every registry
//! entry carrying that bare id shares ONE distinct price
//! (bare `gpt-5` spans 7 price sets upstream — ambiguous is
//! a designed miss, never a guessed price). A trailing
//! `:free` tag is stripped and priced at the base entry's
//! list price (only an all-zero registry entry is free);
//! dated suffixes are never stripped. An arbitrary gateway
//! alias (e.g. a LiteLLM deployment name) misses by design
//! unless listed in the explicit `REGISTRY_ALIASES` table,
//! and surfaces as unresolved / fail-closed naming the model.
//!
//! Bounds: 16 MiB body cap (the payload measured 7.16 MB on
//! 2026-12-20), 30s fetch timeout, no credentials ever sent
//! to the registry origin, redirects never followed. A
//! malformed whole payload fails the fetch (previous cache
//! kept); a malformed entry (missing required leg) is
//! skipped, never poisoning the fetch. Float USD legs
//! convert to nano-USD/Mtok by rounding (sub-nano error vs
//! the gateway path's integer-exactness — immaterial for
//! judged USD). Prompt-size tiers map onto the fetched-card
//! `context_tiers` mechanism: `tiers[]` context entries at
//! their declared sizes, else `context_over_200k` as one tier
//! at 200_000. Boundary ruling: ONE
//! tier mechanism, ONE rule — fetched tiers apply strictly
//! greater (`billable_input > threshold_tokens`, highest
//! applicable wins); the inclusive hand-written
//! `long_context` (`>=`) remains config-cards-only, as
//! today. Tier entries with unrecognized/missing conditions
//! are skipped per-tier (base card unaffected), mirroring
//! the gateway overrides parser.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::infra::config::{
    ContextWindowSource, ReviewConfig, UsdContextTier, UsdRateSource, UsdRates,
};
use crate::infra::error::{CaduceusError, CaduceusResult};
use crate::review::engine::finder::MIN_RESERVED_CONTEXT_WINDOW_TOKENS;

/// Registry catalog endpoint (keyless public GET).
pub const REGISTRY_URL: &str = "https://models.dev/api.json";

/// Cache file name inside the state dir.
pub const REGISTRY_CACHE_FILE: &str = "registry-pricing-cache.json";

/// On-disk schema version of the registry cache. Version 2 adds
/// optional `context_window` and allows cost-less entries; v1 files
/// still decode cleanly for pricing while triggering a v2 refresh
/// when context windows are needed.
pub const REGISTRY_CACHE_VERSION: u32 = 2;

/// Registry freshness window: a registry cache younger than
/// this resolves as `Registry`; older is treated as absent
/// (resolution falls through to the stale gateway cache).
/// Deliberately NOT the gateway cache's 24h TTL — vendor
/// list prices move slowly and the registry payload is
/// ~7 MB.
pub const REGISTRY_TTL_SECS: i64 = 7 * 24 * 60 * 60;

/// Explicit deployment-alias table (bare-id sub-rule):
/// configured bare id → registry canonical bare id, consulted
/// after exact/vendor steps and before the bare step. Only
/// aliases whose equivalence is evidenced by operator naming
/// belong here — everything else misses by design (unknown
/// is never priced by guessing). Alias targets still resolve
/// through distinct-price uniqueness: an ambiguous target
/// refuses exactly like an ambiguous bare id.
const REGISTRY_ALIASES: &[(&str, &str)] = &[("deepseek-flash-latest", "deepseek-v4-flash")];

/// Bounded fetch: timeout (the 7 MB payload cannot meet the
/// gateway leg's 15s on slow links; refresh cadence is
/// weekly, so the worst-case tick delay is rare) and body
/// cap (~2.2× the measured payload for headroom).
pub const REGISTRY_FETCH_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_REGISTRY_BYTES: u64 = 16 * 1024 * 1024;

/// Process-wide failed-registry-refresh throttle (own lane,
/// so a registry outage never delays the gateway refresh):
/// after a failed attempt the next tick-driven retry waits
/// this long.
const REGISTRY_RETRY_NOT_BEFORE_SECS: u64 = 3600;

static REGISTRY_LAST_FAILED_ATTEMPT: Mutex<Option<Instant>> = Mutex::new(None);

/// One registry entry as persisted + indexed: the provider-
/// qualified model key, optional canonical id, optional rate card,
/// and optional context window length.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RegistryEntry {
    pub key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card: Option<UsdRates>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
}

/// On-disk registry cache: schema version, fetch stamp, and
/// the parsed entries (raw payloads are never persisted —
/// only priced entries survive parsing).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RegistryCacheFile {
    pub schema_version: u32,
    pub fetched_at_unix: i64,
    pub entries: Vec<RegistryEntry>,
}

impl RegistryCacheFile {
    pub fn new(fetched_at_unix: i64, entries: Vec<RegistryEntry>) -> Self {
        Self {
            schema_version: REGISTRY_CACHE_VERSION,
            fetched_at_unix,
            entries,
        }
    }

    /// Fresh iff fetched within [`REGISTRY_TTL_SECS`] of
    /// `now_unix` (a future stamp — clock skew — also reads
    /// fresh rather than forcing a refetch loop).
    pub fn is_fresh(&self, now_unix: i64) -> bool {
        now_unix.saturating_sub(self.fetched_at_unix) <= REGISTRY_TTL_SECS
    }

    pub fn index(&self) -> RegistryIndex {
        RegistryIndex::from_entries(self.entries.clone())
    }
}

/// `<state_dir>/registry-pricing-cache.json`.
pub fn registry_cache_path(state_dir: &Path) -> PathBuf {
    state_dir.join(REGISTRY_CACHE_FILE)
}

/// Load the registry cache if present. Decoding is tolerant
/// per-entry salvage: a wrong/absent schema
/// version or unparseable envelope reads as absent (warn),
/// while individual bad entries are skipped and their
/// siblings survive — one corrupt entry never discards the
/// file.
pub fn load_registry_cache(state_dir: &Path) -> Option<RegistryCacheFile> {
    let path = registry_cache_path(state_dir);
    let text = std::fs::read_to_string(&path).ok()?;
    let value: serde_json::Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(err) => {
            tracing::warn!(
                event = "usd_registry_cache_corrupt",
                path = %path.display(),
                error = %err,
                "registry pricing cache unreadable; treating as absent"
            );
            return None;
        }
    };
    let version = value.get("schema_version").and_then(|v| v.as_u64());
    let schema_version = match version {
        Some(1) => 1,
        Some(2) => 2,
        _ => {
            tracing::warn!(
                event = "usd_registry_cache_corrupt",
                path = %path.display(),
                "registry pricing cache schema version unsupported; treating as absent"
            );
            return None;
        }
    };
    let fetched_at_unix = value
        .get("fetched_at_unix")
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let mut entries = Vec::new();
    if let Some(items) = value.get("entries").and_then(|v| v.as_array()) {
        for item in items {
            if let Ok(mut entry) = serde_json::from_value::<RegistryEntry>(item.clone()) {
                entry.context_window = entry
                    .context_window
                    .filter(|&n| n > MIN_RESERVED_CONTEXT_WINDOW_TOKENS);
                if !entry.key.is_empty() && (entry.card.is_some() || entry.context_window.is_some())
                {
                    entries.push(entry);
                }
            }
        }
    }
    Some(RegistryCacheFile {
        schema_version,
        fetched_at_unix,
        entries,
    })
}

/// Persist the registry cache atomically at 0600 (shared
/// state-write primitive, same discipline as the gateway
/// pricing cache).
pub fn store_registry_cache(state_dir: &Path, cache: &RegistryCacheFile) -> CaduceusResult<()> {
    let body = serde_json::to_vec_pretty(cache)
        .map_err(|err| CaduceusError::Other(format!("serialize registry cache: {err}")))?;
    crate::infra::install::atomic_write_0600(&registry_cache_path(state_dir), &body)
}

pub(crate) fn registry_refresh_throttled() -> bool {
    let guard = REGISTRY_LAST_FAILED_ATTEMPT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    matches!(*guard, Some(at) if at.elapsed() < Duration::from_secs(REGISTRY_RETRY_NOT_BEFORE_SECS))
}

pub(crate) fn note_registry_failed_attempt() {
    let mut guard = REGISTRY_LAST_FAILED_ATTEMPT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = Some(Instant::now());
}

/// Test seam (house `*_for_tests` pattern): clear the
/// registry failed-refresh throttle.
#[cfg(feature = "test-seams")]
#[doc(hidden)]
pub fn reset_registry_refresh_throttle_for_tests() {
    let mut guard = REGISTRY_LAST_FAILED_ATTEMPT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = None;
}

/// Test seam: registry endpoint override via process env
/// (`CADUCEUS_MODELS_DEV_URL`), so load/startup-leg tests
/// can point the registry fetch at a wiremock and never
/// touch the live catalog. Unset, blank, or invalid overrides
/// fall back to the public URL. Valid overrides are HTTPS, or
/// HTTP on a loopback/LAN host, and must not contain userinfo.
pub fn registry_url() -> String {
    std::env::var("CADUCEUS_MODELS_DEV_URL")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .filter(|v| crate::llm::client::validate_gateway_base_url(v).is_ok())
        .unwrap_or_else(|| REGISTRY_URL.to_string())
}

// payload parsing (typed, entry-tolerant)

#[derive(Deserialize)]
struct RegistryPayload {
    #[serde(flatten)]
    providers: BTreeMap<String, RegistryProvider>,
}

#[derive(Deserialize)]
struct RegistryProvider {
    #[serde(default)]
    models: BTreeMap<String, RegistryModel>,
}

#[derive(Deserialize)]
struct RegistryModel {
    #[serde(default)]
    cost: Option<RegistryCost>,
    #[serde(default)]
    limit: Option<RegistryLimit>,
    #[serde(default)]
    canonical_model_id: Option<String>,
}

#[derive(Deserialize)]
struct RegistryLimit {
    #[serde(default)]
    context: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct RegistryCost {
    #[serde(flatten)]
    legs: RegistryLegs,
    #[serde(default)]
    context_over_200k: Option<Box<RegistryCost>>,
    #[serde(default)]
    tiers: Option<Vec<RegistryTier>>,
}

#[derive(Deserialize)]
struct RegistryTier {
    #[serde(flatten)]
    legs: RegistryLegs,
    #[serde(default)]
    tier: Option<RegistryTierCondition>,
}

#[derive(Deserialize)]
struct RegistryTierCondition {
    #[serde(default, rename = "type")]
    kind: Option<String>,
    #[serde(default)]
    size: Option<u64>,
}

#[derive(Clone, Default, Deserialize)]
struct RegistryLegs {
    // Raw values, decoded three-way by `leg_value` (Owen's
    // override_leg shape): absent/null inherits, a valid
    // number prices, anything else present is malformed.
    // Typed f64 here would fail the WHOLE payload on one
    // wrong-typed leg instead of skipping one entry/tier.
    #[serde(default)]
    input: Option<serde_json::Value>,
    #[serde(default)]
    output: Option<serde_json::Value>,
    #[serde(default)]
    cache_read: Option<serde_json::Value>,
    #[serde(default)]
    cache_write: Option<serde_json::Value>,
}

/// One registry price leg, three-way (mirrors the gateway
/// overrides parser): outer `None` = malformed (present but
/// not a usable number — the owning tier/entry is skipped,
/// fail-closed); `Some(None)` = absent or explicit `null`
/// (inherit the base leg downstream); `Some(Some(v))` =
/// priced (explicit `0` included — the only free).
fn leg_value(raw: &Option<serde_json::Value>) -> Option<Option<u64>> {
    match raw {
        None | Some(serde_json::Value::Null) => Some(None),
        Some(serde_json::Value::Number(number)) => number.as_f64().and_then(usd_to_nano).map(Some),
        Some(_) => None,
    }
}

/// USD-per-million float → nano-USD-per-million by rounding.
/// `None` for non-finite / negative / overflowing values
/// (a malformed leg, never a free one).
fn usd_to_nano(value: f64) -> Option<u64> {
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    let nano = (value * 1_000_000_000.0).round();
    if nano > u64::MAX as f64 {
        return None;
    }
    Some(nano as u64)
}

/// One fetched prompt-size tier from registry legs.
/// All-absent legs yield no tier (it would price nothing
/// differently).
fn tier_of(legs: &RegistryLegs, threshold_tokens: u64) -> Option<UsdContextTier> {
    // Fail-closed per tier (Owen alignment): any present-but
    // -malformed leg skips the whole tier (base card intact);
    // absent legs stay unset and inherit the base leg.
    let input_nano = leg_value(&legs.input)?;
    let cache_read_nano = leg_value(&legs.cache_read)?;
    let cache_write_nano = leg_value(&legs.cache_write)?;
    let output_nano = leg_value(&legs.output)?;
    if input_nano.is_none()
        && cache_read_nano.is_none()
        && cache_write_nano.is_none()
        && output_nano.is_none()
    {
        return None;
    }
    Some(UsdContextTier {
        threshold_tokens,
        input_nano,
        cache_read_nano,
        cache_write_nano,
        output_nano,
        reasoning_nano: None,
    })
}

/// Fetched prompt-size tiers for a registry entry.
///
/// Boundary ruling: registry cards
/// are fetched cards, so they use the fetched mechanism —
/// `context_tiers` apply STRICTLY greater
/// (`billable_input > threshold_tokens`, highest applicable
/// wins). The hand-written inclusive `long_context` (`>=`)
/// stays config-cards-only; registry cards always carry
/// `long_context: None`, so exactly one rule prices any
/// given card.
///
/// Source precedence: `tiers[]` is authoritative when the
/// key is present — entries whose sole condition is
/// `{type: "context", size}` map at their declared size;
/// entries with an unrecognized or missing condition are
/// skipped PER TIER (base card unaffected), mirroring the
/// gateway overrides parser's publisher-guidance rule. A
/// present-but-malformed tier leg likewise skips that tier
/// fail-closed; absent legs stay unset and inherit the base
/// leg at pricing time.
/// Only when `tiers` is absent does the flat
/// `context_over_200k` leg set map, as one tier at
/// 200_000. Tiers return sorted ascending by threshold;
/// duplicate thresholds keep the last entry.
fn context_tiers_of(cost: &RegistryCost) -> Vec<UsdContextTier> {
    let mut tiers: Vec<UsdContextTier> = Vec::new();
    if let Some(raw_tiers) = &cost.tiers {
        for raw in raw_tiers {
            let Some(cond) = raw.tier.as_ref() else {
                continue;
            };
            if cond.kind.as_deref() != Some("context") {
                continue;
            }
            let Some(threshold) = cond.size else {
                continue;
            };
            if let Some(tier) = tier_of(&raw.legs, threshold) {
                tiers.push(tier);
            }
        }
    } else if let Some(over) = cost.context_over_200k.as_deref() {
        // Caveat: the flat key carries no threshold; real
        // long-context thresholds vary (observed tier sizes
        // 256k–512k), so mapping at 200_000 applies the tier
        // rate earlier than the provider's boundary —
        // over-pricing conservatively, the safe direction
        // for ceiling enforcement. Entries that publish
        // `tiers[]` sizes take the exact path above instead.
        if let Some(tier) = tier_of(&over.legs, 200_000) {
            tiers.push(tier);
        }
    }
    tiers.sort_by_key(|tier| tier.threshold_tokens);
    let mut deduped: Vec<UsdContextTier> = Vec::new();
    for tier in tiers {
        if let Some(existing) = deduped
            .iter_mut()
            .find(|t| t.threshold_tokens == tier.threshold_tokens)
        {
            *existing = tier;
        } else {
            deduped.push(tier);
        }
    }
    deduped
}

/// Parse one registry model into a persisted entry. Malformed
/// required price legs drop only the card while preserving a valid
/// `limit.context`; entries with neither are skipped.
fn parse_registry_entry(
    provider_id: &str,
    key: &str,
    model: &RegistryModel,
) -> Option<RegistryEntry> {
    let key = key.trim();
    if key.is_empty() {
        return None;
    }
    let qualified_key = if key.contains('/') || provider_id.is_empty() {
        key.to_string()
    } else {
        format!("{provider_id}/{key}")
    };
    let card = model.cost.as_ref().and_then(|cost| {
        // Required legs: absent OR malformed both skip the card
        // (unknown is never free). `cache_write` is optional.
        let input_nano = leg_value(&cost.legs.input)??;
        let output_nano = leg_value(&cost.legs.output)??;
        let cache_read_nano = leg_value(&cost.legs.cache_read)??;
        let cache_write_nano = leg_value(&cost.legs.cache_write).flatten();
        Some(UsdRates {
            input_nano,
            cache_read_nano,
            cache_write_nano,
            output_nano,
            reasoning_nano: None,
            long_context: None,
            context_tiers: context_tiers_of(cost),
        })
    });
    let context_window = model
        .limit
        .as_ref()
        .and_then(|limit| limit.context.as_ref())
        .and_then(|v| v.as_u64())
        .filter(|&n| n > MIN_RESERVED_CONTEXT_WINDOW_TOKENS);
    if card.is_none() && context_window.is_none() {
        return None;
    }
    Some(RegistryEntry {
        key: qualified_key,
        canonical_model_id: model
            .canonical_model_id
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string),
        card,
        context_window,
    })
}

/// Parse a models.dev payload into priced entries. A
/// malformed whole payload is an error (the fetch fails and
/// the previous cache stands); per-entry faults skip.
///
/// ```text
/// { "<provider>": { "models": { "<model key>": {
///     "cost": { "input": 0.15, "output": 0.6, ... },
///     "canonical_model_id": "vendor/model" } } } }
/// ```
pub fn parse_registry_payload(body: &[u8]) -> CaduceusResult<Vec<RegistryEntry>> {
    let payload: RegistryPayload = serde_json::from_slice(body)
        .map_err(|err| CaduceusError::Other(format!("registry fetch parse: {err}")))?;
    let mut entries = Vec::new();
    for (provider_id, provider) in &payload.providers {
        let provider_id = provider_id.trim();
        for (key, model) in &provider.models {
            if let Some(entry) = parse_registry_entry(provider_id, key, model) {
                entries.push(entry);
            }
        }
    }
    Ok(entries)
}

// index + alias resolution

/// Outcome of one registry lookup for a configured id.
#[derive(Clone, Debug, PartialEq)]
pub enum RegistryLookup {
    /// Exactly one distinct price card matched.
    Hit(UsdRates),
    /// ≥2 distinct prices matched — a designed miss
    /// (unknown is never priced by guessing).
    Ambiguous,
    /// Nothing matched.
    Miss,
}

/// Provider-scoped in-memory index over parsed registry
/// entries. Lookup is a linear scan (≤~10k entries × 2 stage
/// models per load/tick — immaterial).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RegistryIndex {
    entries: Vec<RegistryEntry>,
}

fn bare_segment(id: &str) -> &str {
    id.rsplit('/').next().unwrap_or(id)
}

/// Normalisation for matching: case-fold, then strip one
/// trailing `:free` promo tag. Dated/version suffixes are
/// deliberately NOT stripped (the registry carries dated
/// entries separately).
fn normalize_id(id: &str) -> String {
    let lowered = id.trim().to_ascii_lowercase();
    match lowered.strip_suffix(":free") {
        Some(base) => base.to_string(),
        None => lowered,
    }
}

fn resolve_distinct(cards: Vec<&UsdRates>) -> RegistryLookup {
    let mut distinct: Vec<&UsdRates> = Vec::new();
    for card in cards {
        if !distinct.contains(&card) {
            distinct.push(card);
        }
    }
    let cards = distinct;
    match cards.len() {
        0 => RegistryLookup::Miss,
        1 => RegistryLookup::Hit(cards[0].clone()),
        _ => RegistryLookup::Ambiguous,
    }
}

impl RegistryIndex {
    pub fn from_entries(entries: Vec<RegistryEntry>) -> Self {
        Self { entries }
    }

    pub fn entries(&self) -> &[RegistryEntry] {
        &self.entries
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn matched_entries<'a>(
        &'a self,
        configured_id: &str,
        eligible: impl Fn(&RegistryEntry) -> bool,
    ) -> Vec<&'a RegistryEntry> {
        let id = configured_id.trim();
        if id.is_empty() {
            return Vec::new();
        }
        let exact: Vec<&RegistryEntry> = self
            .entries
            .iter()
            .filter(|e| {
                eligible(e)
                    && (e.key == id || e.canonical_model_id.as_deref().is_some_and(|c| c == id))
            })
            .collect();
        if !exact.is_empty() {
            return exact;
        }
        let normalized = normalize_id(id);
        let folded: Vec<&RegistryEntry> = self
            .entries
            .iter()
            .filter(|e| {
                eligible(e)
                    && (normalize_id(&e.key) == normalized
                        || e.canonical_model_id
                            .as_deref()
                            .is_some_and(|c| normalize_id(c) == normalized))
            })
            .collect();
        if !folded.is_empty() {
            return folded;
        }
        if let Some((vendor, _rest)) = normalized.split_once('/') {
            let suffix = bare_segment(&normalized);
            let vendor_prefix = format!("{vendor}/");
            let scoped: Vec<&RegistryEntry> = self
                .entries
                .iter()
                .filter(|e| {
                    if !eligible(e) {
                        return false;
                    }
                    let key = normalize_id(&e.key);
                    let canonical = e.canonical_model_id.as_deref().map(normalize_id);
                    let under_vendor = key.starts_with(&vendor_prefix)
                        || canonical
                            .as_deref()
                            .is_some_and(|c| c.starts_with(&vendor_prefix));
                    under_vendor
                        && (bare_segment(&key) == suffix
                            || canonical
                                .as_deref()
                                .is_some_and(|c| bare_segment(c) == suffix))
                })
                .collect();
            if !scoped.is_empty() {
                return scoped;
            }
        }
        let bare = bare_segment(&normalized);
        for (alias, canonical) in REGISTRY_ALIASES {
            if bare == *alias {
                let targets: Vec<&RegistryEntry> = self
                    .entries
                    .iter()
                    .filter(|e| {
                        eligible(e)
                            && (bare_segment(&normalize_id(&e.key)) == *canonical
                                || e.canonical_model_id
                                    .as_deref()
                                    .is_some_and(|c| bare_segment(&normalize_id(c)) == *canonical))
                    })
                    .collect();
                if !targets.is_empty() {
                    return targets;
                }
            }
        }
        self.entries
            .iter()
            .filter(|e| {
                eligible(e)
                    && (bare_segment(&normalize_id(&e.key)) == bare
                        || e.canonical_model_id
                            .as_deref()
                            .is_some_and(|c| bare_segment(&normalize_id(c)) == bare))
            })
            .collect()
    }

    /// Resolve a configured model id per the alias rule set:
    /// exact (raw, then normalised) → vendor-scoped → alias → bare
    /// with distinct-price uniqueness → miss/ambiguous.
    /// Cost-less entries are excluded so pricing remains fail-closed.
    pub fn lookup(&self, configured_id: &str) -> RegistryLookup {
        let cards: Vec<&UsdRates> = self
            .matched_entries(configured_id, |e| e.card.is_some())
            .into_iter()
            .filter_map(|e| e.card.as_ref())
            .collect();
        resolve_distinct(cards)
    }

    /// Resolve a context window using the same hierarchy as [`Self::lookup`].
    /// First-party entries (key equals canonical id) win when present;
    /// otherwise the lower median resists a single outlier provider
    /// while staying conservative on even splits.
    pub fn lookup_context_window(&self, configured_id: &str) -> Option<u64> {
        let matched: Vec<&RegistryEntry> =
            self.matched_entries(configured_id, |e| e.context_window.is_some());
        if matched.is_empty() {
            return None;
        }
        let canonical: Vec<&RegistryEntry> = matched
            .iter()
            .copied()
            .filter(|e| {
                e.canonical_model_id
                    .as_deref()
                    .is_some_and(|c| normalize_id(&e.key) == normalize_id(c))
            })
            .collect();
        let candidates: Vec<&RegistryEntry> = if canonical.is_empty() {
            matched
        } else {
            canonical
        };
        let mut windows: Vec<u64> = candidates
            .into_iter()
            .filter_map(|e| e.context_window)
            .collect();
        windows.sort_unstable();
        Some(windows[(windows.len() - 1) / 2])
    }
}

// resolution apply

/// Apply registry hits for `wanted` models into the auto-
/// review resolved map under the precedence rule: Override
/// and fresh-gateway (`Fetched`) entries are pinned and
/// never overwritten; a registry hit overwrites a stale
/// gateway entry; ambiguous/missing models are left as-is.
/// Returns the wanted ids whose lookup was ambiguous (for
/// warn/doctor naming — ambiguous is unresolved).
///
/// Caller passes a FRESH registry cache (see
/// [`maybe_apply_registry_cache`]); applying from a
/// just-fetched index is fresh by construction.
pub fn apply_registry_index(
    ar: &mut ReviewConfig,
    index: &RegistryIndex,
    fetched_at_unix: i64,
    wanted: &[String],
) -> Vec<String> {
    let source = UsdRateSource::Registry { fetched_at_unix };
    let mut ambiguous = Vec::new();
    for model in wanted {
        if matches!(
            ar.usd_rate_sources.get(model),
            Some(UsdRateSource::Override) | Some(UsdRateSource::Fetched { .. })
        ) {
            continue;
        }
        match index.lookup(model) {
            RegistryLookup::Hit(card) => {
                ar.usd_rate_sources.insert(model.clone(), source);
                ar.usd_rates.insert(model.clone(), card);
            }
            RegistryLookup::Ambiguous => ambiguous.push(model.clone()),
            RegistryLookup::Miss => {}
        }
    }
    ambiguous
}

/// Freshness-gated [`apply_registry_index`]: a registry
/// cache older than [`REGISTRY_TTL_SECS`] is treated as
/// absent (applies nothing, returns no ambiguities).
pub fn maybe_apply_registry_cache(
    ar: &mut ReviewConfig,
    cache: &RegistryCacheFile,
    wanted: &[String],
) -> Vec<String> {
    if cache.is_fresh(chrono::Utc::now().timestamp()) {
        apply_registry_index(ar, &cache.index(), cache.fetched_at_unix, wanted)
    } else {
        Vec::new()
    }
}

/// Apply registry context windows for `wanted` models when no override or
/// fresh gateway entry is already recorded.
pub fn apply_registry_context_windows(
    ar: &mut ReviewConfig,
    index: &RegistryIndex,
    fetched_at_unix: i64,
    wanted: &[String],
) {
    if ar.context_window_tokens.is_some() {
        return;
    }
    let source = ContextWindowSource::Registry { fetched_at_unix };
    for model in wanted {
        if matches!(
            ar.discovered_context_window_sources.get(model),
            Some(ContextWindowSource::Override) | Some(ContextWindowSource::Gateway { .. })
        ) {
            continue;
        }
        if let Some(window) = index.lookup_context_window(model) {
            ar.discovered_context_windows.insert(model.clone(), window);
            ar.discovered_context_window_sources
                .insert(model.clone(), source);
        }
    }
}

pub fn maybe_apply_registry_context_windows(
    ar: &mut ReviewConfig,
    cache: &RegistryCacheFile,
    wanted: &[String],
) {
    if cache.is_fresh(chrono::Utc::now().timestamp()) {
        apply_registry_context_windows(ar, &cache.index(), cache.fetched_at_unix, wanted);
    }
}

// fetch

async fn read_capped(mut response: reqwest::Response, cap: u64) -> CaduceusResult<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| CaduceusError::Other(format!("registry fetch body: {err}")))?
    {
        if (body.len() as u64).saturating_add(chunk.len() as u64) > cap {
            return Err(CaduceusError::Other(
                "registry response exceeds size cap".to_string(),
            ));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// GET the registry catalog. Keyless by design — no
/// credential is ever attached to this origin — redirects
/// never followed, bounded body, no retries (a refresh is
/// best-effort and the previous cache stands on failure).
pub async fn fetch_registry_index(url: &str, timeout: Duration) -> CaduceusResult<RegistryIndex> {
    crate::llm::client::validate_gateway_base_url(url).map_err(|reason| {
        CaduceusError::Other(format!(
            "registry fetch: refusing unvalidated URL: {reason}"
        ))
    })?;
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(
            crate::github::client::http_helpers::CONNECT_TIMEOUT_SECONDS,
        ))
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(format!("caduceus/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|err| CaduceusError::Other(format!("registry fetch client: {err}")))?;
    let response = http
        .get(url)
        .send()
        .await
        .map_err(|err| CaduceusError::Other(format!("registry fetch: {err}")))?;
    let status = response.status();
    if !status.is_success() {
        return Err(CaduceusError::Other(format!(
            "registry fetch: catalog returned HTTP {status}"
        )));
    }
    let body = read_capped(response, MAX_REGISTRY_BYTES).await?;
    let entries = parse_registry_payload(&body)?;
    Ok(RegistryIndex::from_entries(entries))
}

/// Synchronous registry fetch for the config-load startup
/// leg (scoped thread + current-thread runtime, same
/// discipline as the gateway startup fetch). `timeout` is
/// the caller's remaining share of the shared startup
/// budget.
pub fn fetch_registry_index_sync(url: &str, timeout: Duration) -> CaduceusResult<RegistryIndex> {
    let url = url.to_string();
    std::thread::scope(|scope| {
        let handle = scope.spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|err| CaduceusError::Other(format!("registry fetch runtime: {err}")))?;
            runtime.block_on(fetch_registry_index(&url, timeout))
        });
        handle
            .join()
            .map_err(|_| CaduceusError::Other("registry fetch thread panicked".to_string()))?
    })
}
