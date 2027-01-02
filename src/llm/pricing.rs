//! Automatic USD rate-card sourcing from the gateway model catalog:
//! integer nano-USD per million tokens, so no float touches accounting.
//! Advertised prices are lead-route LIST prices (plan discounts bill
//! less) — conservative for ceiling enforcement.
//!
//! Never invent a price: an unknown required leg skips the entry
//! (unknown ≠ free); explicit `0` is priced-free. Unset `cache_write`
//! defaults to `input` and unset `reasoning` to `output` downstream.
//! Providers without pricing extensions yield no cards; resolution
//! falls through as before.
//!
//! Config-load precedence: override > fresh cache > stale cache > unresolved.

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
};
#[cfg(feature = "test-seams")]
pub use self::fetch::{
    fetch_pricing_cards_with_backoffs_for_tests, reset_refresh_throttle_for_tests,
};
pub(crate) use self::fetch::{note_failed_attempt, refresh_throttled};
pub use self::refresh::{apply_pricing_cache, maybe_refresh_pricing_cache};
