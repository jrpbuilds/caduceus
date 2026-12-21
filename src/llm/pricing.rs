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
//! A second catalog shape is recognized (#822): OpenRouter's
//! `pricing{prompt,completion,input_cache_read}` decimal
//! USD-per-token strings convert exactly (×10^15 into nano-USD
//! per million tokens, checked — never float; signs,
//! exponents, and >15 fractional digits are malformed).
//! `"-1"` prompt/completion is the publisher's no-fixed-price
//! sentinel (router billing) and skips the entry; explicit
//! `"0"` is priced-free here too. `pricing.overrides[]`
//! threshold entries become `context_tiers`: an entry applies
//! when total prompt tokens are STRICTLY greater than
//! `min_prompt_tokens`, only the highest applicable entry
//! applies, and absent price keys inherit the base card.
//! Time-window (`utc_*`) entries and entries carrying
//! unrecognized condition fields are skipped, per the
//! publisher's consumer guidance.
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

mod cache;
mod catalog;
mod fetch;
mod refresh;

pub use self::cache::{
    load_pricing_cache, pricing_cache_path, store_pricing_cache, CachedPricing, PRICING_CACHE_FILE,
    PRICING_CACHE_SCHEMA_VERSION, PRICING_CACHE_TTL_SECS,
};
pub use self::catalog::{models_url, parse_pricing_cards};
pub use self::fetch::{
    fetch_pricing_cards, fetch_pricing_cards_sync, fetch_pricing_cards_sync_with_timeout,
    reset_refresh_throttle_for_tests,
};
pub(crate) use self::fetch::{note_failed_attempt, refresh_throttled};
pub use self::refresh::{apply_pricing_cache, maybe_refresh_pricing_cache};
