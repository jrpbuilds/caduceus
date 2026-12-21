//! Automatic USD rate-card sourcing from the gateway's model
//! catalog (Owen's option (a), CAD-119 follow-up).
//!
//! The gateway serves OpenAI-compatible `GET /v1/models` with the
//! same Bearer key as chat completions; every callable model
//! carries `pricing{input,cached_input,output,cache_write}_nano_usd_per_million_tokens`
//! in integer nano-USD per million tokens — verbatim our internal
//! `UsdRates` unit, so no float ever touches the accounting. The
//! advertised prices are the gateway's lead-route LIST prices
//! (plan discounts bill less): conservative for ceiling
//! enforcement, documented on the config surface.
//!
//! Semantics (never invent a price):
//! - a leg present as an integer is priced — explicit `0` is a
//!   priced-free card (the `:free` promo spelling), the ONLY
//!   free;
//! - a required leg (`input`, `cached_input`, `output`) that
//!   is `null`, missing, or malformed makes the whole entry
//!   unresolvable (unknown ≠ free) — the entry is skipped,
//!   never poisoning the rest of the fetch; `cache_write` is
//!   the one exception: `null`/missing retains the entry with
//!   the leg unset (priced as `input` downstream);
//! - `reasoning` / long-context legs have no gateway payload;
//!   they stay unset and the existing pricing-time defaults
//!   absorb them (`reasoning := output`, `cache_write := input`).
//!
//! Cards persist to `<state_dir>/pricing-cache.json` (0600,
//! atomic rename) with `fetched_at_unix`. Freshness is 24h:
//! config load resolves override > fresh cache > stale cache >
//! unresolved; stale still binds. A stage model that still
//! does not resolve at load triggers one startup fetch (so a
//! model swap with no hand-written rates and no cache entry
//! does not fail closed before any tick could run); the
//! daemon also refreshes at loop start when the cache is
//! missing or older than 24h (lazily, on the first tick that
//! finds it stale; throttled process-wide after failures) and
//! applies the cache to its in-memory map,
//! reusing the chat client's
//! auth/timeout/bounded-body/scrub discipline — the API key is
//! already registered in the scrub set at client construction.
//! A keyless gateway also exposes `GET /api/models`; we do not
//! probe it — the keyed `/v1/models` derivation below is the one
//! verified shape. Providers without pricing extensions simply
//! yield no cards and resolution falls through as before.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::infra::config::{AutoReviewConfig, UsdLongContextRates, UsdRateSource, UsdRates};
use crate::infra::error::{CaduceusError, CaduceusResult};

/// Cache file name inside the state dir.
pub const PRICING_CACHE_FILE: &str = "pricing-cache.json";

/// Freshness window: a cache younger than this resolves as
/// "fetched", older as "stale" (stale still binds).
pub const PRICING_CACHE_TTL_SECS: i64 = 24 * 60 * 60;

/// Bounded fetch: total timeout and body cap for the catalog
/// read (the catalog is small; completions' longer timeouts and
/// retry ladder do not apply to a background refresh).
const FETCH_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_CATALOG_BYTES: u64 = 8 * 1024 * 1024;

/// Process-wide failed-refresh throttle: after a failed attempt
/// the next tick-driven retry waits this long (a down gateway
/// must not be hammered once per poll forever). Success clears
/// it implicitly via the freshened cache age.
const RETRY_NOT_BEFORE_SECS: u64 = 3600;

static LAST_FAILED_ATTEMPT: Mutex<Option<Instant>> = Mutex::new(None);

/// On-disk cache schema version: bumped only on a breaking
/// decode change. Files written before versioning carry no
/// field and read as version 0. A future version is treated
/// as absent rather than salvaged: its leg meanings are
/// unknown to this binary, and salvaged rates would feed
/// ceiling enforcement unchecked.
pub const PRICING_CACHE_SCHEMA_VERSION: u32 = 1;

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
/// also skips the entry: falling back to base legs would
/// price long-context requests under the tier and
/// under-count spend against the ceiling.
fn decode_cache_card(value: &serde_json::Value) -> Option<UsdRates> {
    let obj = value.as_object()?;
    let input_nano = obj.get("input_nano")?.as_u64()?;
    let cache_read_nano = obj.get("cache_read_nano")?.as_u64()?;
    let output_nano = obj.get("output_nano")?.as_u64()?;
    let long_context = match obj.get("long_context") {
        None | Some(serde_json::Value::Null) => None,
        Some(tier) => Some(decode_cache_tier(tier)?),
    };
    Some(UsdRates {
        input_nano,
        cache_read_nano,
        cache_write_nano: obj.get("cache_write_nano").and_then(|v| v.as_u64()),
        output_nano,
        reasoning_nano: obj.get("reasoning_nano").and_then(|v| v.as_u64()),
        long_context,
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

/// Load the cache file if present. Decoding is tolerant:
/// schema version is read when present (absent = the
/// pre-versioning 0; a future version warns and is treated
/// as absent), and each model entry decodes independently —
/// one bad entry never
/// discards the rest. Missing/unreadable/corrupt reads as
/// `None` (resolution falls through to unresolved) with a
/// warning naming the file; the missing-file warning is
/// suppressed while a failed refresh is throttled so the
/// per-tick read cannot spam logs at poll cadence. The cache
/// is an optimization, never a load fault.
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
                "pricing cache unreadable; treating as absent"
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
        },
    ))
}

/// Leniently parse a `/v1/models` payload: entries that fail
/// [`parse_catalog_entry`] are skipped, never fatal. A payload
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
        if let Some((id, card)) = parse_catalog_entry(entry) {
            cards.insert(id, card);
        }
    }
    cards
}

/// One fetch attempt's failure class (#831): transport and
/// 429/5xx failures are transient-blip candidates for the
/// bounded retry; everything else (other 4xx, parse, size
/// cap, client construction) is permanent for this load.
enum FetchAttemptError {
    Retryable(String),
    Fatal(String),
}

impl FetchAttemptError {
    fn into_caduceus(self) -> CaduceusError {
        match self {
            FetchAttemptError::Retryable(msg) | FetchAttemptError::Fatal(msg) => {
                CaduceusError::Other(msg)
            }
        }
    }
}

async fn read_capped(
    mut response: reqwest::Response,
    cap: u64,
) -> Result<Vec<u8>, FetchAttemptError> {
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|err| FetchAttemptError::Retryable(format!("pricing fetch body: {err}")))?
    {
        if (body.len() as u64).saturating_add(chunk.len() as u64) > cap {
            return Err(FetchAttemptError::Fatal(
                "pricing catalog response exceeds size cap".to_string(),
            ));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Bounded startup-fetch retry (#831): at most this many
/// attempts, with short fixed backoff between them, and the
/// whole sequence capped by an explicit total budget
/// (`timeout * attempts + backoff sum`) so retries can never
/// multiply worst-case daemon/doctor start delay beyond the
/// stated bound. Only transient failures retry (send/transport
/// errors, HTTP 429/5xx); permanent ones fail immediately.
const FETCH_MAX_ATTEMPTS: usize = 3;
const FETCH_RETRY_BACKOFF_SECS: &[u64] = &[1, 2];

/// GET the models catalog with the chat client's discipline:
/// same Bearer key (scrub-registered at client construction in
/// the daemon paths that build one; registration is idempotent
/// and re-done here), redirects never followed, bounded body,
/// short timeout, bounded transient retry (#831).
pub async fn fetch_pricing_cards(
    base_url: &str,
    api_key: Option<&str>,
    timeout: Duration,
) -> CaduceusResult<BTreeMap<String, UsdRates>> {
    // B10 parity with the chat client: never attach the Bearer
    // key to a base URL the gateway policy would refuse
    // (cleartext public hosts, userinfo, endpoint-as-base).
    // Reasons are static strings — no raw input echoed.
    crate::llm::client::validate_gateway_base_url(base_url).map_err(|reason| {
        CaduceusError::Other(format!(
            "pricing fetch: refusing unvalidated gateway base URL: {reason}"
        ))
    })?;
    if let Some(key) = api_key {
        crate::infra::error::register_secret_value(key);
    }
    let backoff_total: Duration = FETCH_RETRY_BACKOFF_SECS
        .iter()
        .copied()
        .map(Duration::from_secs)
        .sum();
    let total_budget = timeout * FETCH_MAX_ATTEMPTS as u32 + backoff_total;
    let deadline = Instant::now() + total_budget;
    let mut last_err: Option<FetchAttemptError> = None;
    for attempt in 0..FETCH_MAX_ATTEMPTS {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match fetch_pricing_cards_once(base_url, api_key, timeout.min(remaining)).await {
            Ok(cards) => return Ok(cards),
            Err(FetchAttemptError::Fatal(msg)) => {
                return Err(CaduceusError::Other(msg));
            }
            Err(err @ FetchAttemptError::Retryable(_)) => {
                let exhausted = attempt + 1 >= FETCH_MAX_ATTEMPTS;
                last_err = Some(err);
                if exhausted {
                    break;
                }
                let backoff = Duration::from_secs(
                    FETCH_RETRY_BACKOFF_SECS[attempt.min(FETCH_RETRY_BACKOFF_SECS.len() - 1)],
                );
                if deadline.saturating_duration_since(Instant::now()) <= backoff {
                    break;
                }
                tokio::time::sleep(backoff).await;
            }
        }
    }
    Err(last_err
        .map(FetchAttemptError::into_caduceus)
        .unwrap_or_else(|| CaduceusError::Other("pricing fetch: attempts exhausted".to_string())))
}

async fn fetch_pricing_cards_once(
    base_url: &str,
    api_key: Option<&str>,
    timeout: Duration,
) -> Result<BTreeMap<String, UsdRates>, FetchAttemptError> {
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(
            crate::github::client::http_helpers::CONNECT_TIMEOUT_SECONDS,
        ))
        .timeout(timeout)
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(format!("caduceus/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|err| FetchAttemptError::Fatal(format!("pricing fetch client: {err}")))?;
    let mut request = http.get(models_url(base_url));
    if let Some(key) = api_key {
        request = request.bearer_auth(key);
    }
    let response = request
        .send()
        .await
        .map_err(|err| FetchAttemptError::Retryable(format!("pricing fetch: {err}")))?;
    let status = response.status();
    if !status.is_success() {
        let msg = format!("pricing fetch: catalog returned HTTP {status}");
        return Err(if status.as_u16() == 429 || status.is_server_error() {
            FetchAttemptError::Retryable(msg)
        } else {
            FetchAttemptError::Fatal(msg)
        });
    }
    let body = read_capped(response, MAX_CATALOG_BYTES).await?;
    let payload: serde_json::Value = serde_json::from_slice(&body)
        .map_err(|err| FetchAttemptError::Fatal(format!("pricing fetch parse: {err}")))?;
    Ok(parse_pricing_cards(&payload))
}

pub(crate) fn refresh_throttled() -> bool {
    let guard = LAST_FAILED_ATTEMPT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    matches!(*guard, Some(at) if at.elapsed() < Duration::from_secs(RETRY_NOT_BEFORE_SECS))
}

/// Test seam (house `*_for_tests` pattern): clear the
/// failed-refresh throttle so serial refresh tests are
/// order-independent.
#[doc(hidden)]
pub fn reset_refresh_throttle_for_tests() {
    let mut guard = LAST_FAILED_ATTEMPT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = None;
}

pub(crate) fn note_failed_attempt() {
    let mut guard = LAST_FAILED_ATTEMPT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = Some(Instant::now());
}

/// Synchronous catalog fetch for the config-load startup leg
/// (see the resolver merge in `infra::config`): config load is
/// sync and runs pre-runtime on daemon paths, so the async
/// fetch executes on a scoped thread with its own
/// current-thread runtime — never nested inside a caller's
/// runtime. Same discipline as [`fetch_pricing_cards`].
pub fn fetch_pricing_cards_sync(
    base_url: &str,
    api_key: Option<&str>,
) -> CaduceusResult<BTreeMap<String, UsdRates>> {
    let base_url = base_url.to_string();
    let api_key = api_key.map(str::to_string);
    std::thread::scope(|scope| {
        let handle = scope.spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|err| CaduceusError::Other(format!("pricing fetch runtime: {err}")))?;
            runtime.block_on(fetch_pricing_cards(
                &base_url,
                api_key.as_deref(),
                FETCH_TIMEOUT,
            ))
        });
        handle
            .join()
            .map_err(|_| CaduceusError::Other("pricing fetch thread panicked".to_string()))?
    })
}

/// Merge cache cards into an auto-review block's resolved
/// rates map under the precedence rule: entries sourced from
/// the config override are pinned and never overwritten;
/// every other entry takes the cache card (fresh or stale —
/// stale still binds) and its source stamp follows the
/// cache's freshness. Models absent from the cache keep
/// whatever they had.
pub fn apply_pricing_cache(ar: &mut AutoReviewConfig, cache: &CachedPricing) {
    let source = if cache.is_fresh(chrono::Utc::now().timestamp()) {
        UsdRateSource::Fetched {
            fetched_at_unix: cache.fetched_at_unix,
        }
    } else {
        UsdRateSource::Stale {
            fetched_at_unix: cache.fetched_at_unix,
        }
    };
    for (model, card) in &cache.models {
        if matches!(
            ar.usd_rate_sources.get(model),
            Some(UsdRateSource::Override)
        ) {
            continue;
        }
        ar.usd_rate_sources.insert(model.clone(), source);
        ar.usd_rates.insert(model.clone(), card.clone());
    }
}

/// Refresh the on-disk gateway pricing cache when the daemon's
/// USD governor needs it, then apply the resulting cache to
/// this tick's in-memory resolved map. The refresh leg runs
/// only when a USD ceiling is set (the one configuration
/// whose resolution depends on fetched cards), the cache is
/// missing or older than the TTL, and the failed-attempt
/// throttle has expired. Best-effort by design — every
/// failure keeps the previous cache file (stale still binds)
/// and logs once per attempt; a persist failure still
/// applies the fetched cards for this tick (and throttles
/// the retry); never fails the tick. The apply leg matters
/// because the long-lived loop reuses one startup-loaded
/// `Config`: without it a successful refetch would only take
/// effect at the next process restart.
pub async fn maybe_refresh_pricing_cache(cfg: &mut crate::infra::config::Config) {
    if crate::infra::config::review_usd_ceiling_micro(cfg).is_none() {
        return;
    }
    // One cache read per tick: the apply leg below consumes
    // this copy (or the freshly fetched replacement) instead
    // of re-reading the file.
    let mut cache = load_pricing_cache(&cfg.state_dir);
    if let Some(base_url) = cfg
        .llm
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        let now_unix = chrono::Utc::now().timestamp();
        let needs = match &cache {
            Some(cached) => !cached.is_fresh(now_unix),
            None => true,
        };
        if needs && !refresh_throttled() {
            match fetch_pricing_cards(base_url, cfg.llm.api_key.as_deref(), FETCH_TIMEOUT).await {
                Ok(models) if !models.is_empty() => {
                    let fresh = CachedPricing::new(now_unix, models);
                    if let Err(err) = store_pricing_cache(&cfg.state_dir, &fresh) {
                        tracing::warn!(
                            event = "usd_pricing_cache_store_failed",
                            error = %err,
                            "fetched pricing cards could not be persisted; applying them for this tick only"
                        );
                        note_failed_attempt();
                    }
                    // Apply from the fetched value below, not
                    // the file: a persist failure must not
                    // discard fresh cards for this tick
                    // (mirrors the load-time startup fetch).
                    cache = Some(fresh);
                }
                Ok(_) => {
                    tracing::warn!(
                        event = "usd_pricing_fetch_empty",
                        "gateway catalog priced no models; keeping previous pricing cache"
                    );
                    note_failed_attempt();
                }
                Err(err) => {
                    tracing::warn!(
                        event = "usd_pricing_fetch_failed",
                        error = %err,
                        "gateway pricing fetch failed; stale pricing cache (if any) still binds"
                    );
                    note_failed_attempt();
                }
            }
        }
    }
    if let Some(cache) = cache {
        if let Some(ar) = cfg.auto_review_mut() {
            apply_pricing_cache(ar, &cache);
        }
    }
}
