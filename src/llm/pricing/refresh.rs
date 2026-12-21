//! Cache apply + tick refresh legs (gateway leg, then registry leg).

use super::cache::{load_pricing_cache, store_pricing_cache, CachedPricing};
use super::fetch::{fetch_pricing_cards, note_failed_attempt, refresh_throttled, FETCH_TIMEOUT};
use crate::infra::config::{AutoReviewConfig, UsdRateSource};

/// Merge cache cards: override-sourced entries are pinned and a
/// stale gateway card never overwrites a registry entry (a fresh
/// one does). Every other entry takes the cache card — stale still
/// binds — stamped with the cache's freshness.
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
        let existing = ar.usd_rate_sources.get(model);
        if matches!(existing, Some(UsdRateSource::Override)) {
            continue;
        }
        if matches!(source, UsdRateSource::Stale { .. })
            && matches!(existing, Some(UsdRateSource::Registry { .. }))
        {
            continue;
        }
        ar.usd_rate_sources.insert(model.clone(), source);
        ar.usd_rates.insert(model.clone(), card.clone());
    }
}

/// Refresh the gateway cache when needed, then apply it here: the
/// long-lived loop reuses one startup-loaded `Config`, so a refetch
/// would otherwise wait for the next restart. Runs only with a USD
/// ceiling set (whose resolution depends on fetched cards), when
/// the cache is missing or past TTL, and once the throttle expires.
/// Best-effort — failures keep the previous cache (stale still
/// binds), never fail the tick, and a persist failure still applies
/// this tick's fetched cards.
pub async fn maybe_refresh_pricing_cache(cfg: &mut crate::infra::config::Config) {
    if crate::infra::config::review_usd_ceiling_micro(cfg).is_none() {
        return;
    }
    // One read per tick: the apply leg consumes this copy or its
    // fetched replacement instead of re-reading the file.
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
                    // Apply the fetched value, not the file: a persist
                    // failure must not discard this tick's fresh cards.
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

    // Registry leg: refresh on missing/TTL expiry under its own
    // throttle (a registry outage never delays the gateway leg),
    // then apply. Best-effort: failures keep the previous file.
    let mut registry_cache = crate::llm::registry::load_registry_cache(&cfg.state_dir);
    let registry_now = chrono::Utc::now().timestamp();
    let registry_needs = match &registry_cache {
        Some(cached) => !cached.is_fresh(registry_now),
        None => true,
    };
    if registry_needs && !crate::llm::registry::registry_refresh_throttled() {
        match crate::llm::registry::fetch_registry_index(
            &crate::llm::registry::registry_url(),
            crate::llm::registry::REGISTRY_FETCH_TIMEOUT,
        )
        .await
        {
            Ok(index) if !index.is_empty() => {
                let fresh = crate::llm::registry::RegistryCacheFile::new(
                    registry_now,
                    index.entries().to_vec(),
                );
                if let Err(err) = crate::llm::registry::store_registry_cache(&cfg.state_dir, &fresh)
                {
                    tracing::warn!(
                        event = "usd_registry_cache_store_failed",
                        error = %err,
                        "fetched registry cards could not be persisted; applying them for this tick only"
                    );
                    crate::llm::registry::note_registry_failed_attempt();
                }
                registry_cache = Some(fresh);
            }
            Ok(_) => {
                tracing::warn!(
                    event = "usd_registry_fetch_empty",
                    "registry catalog priced no models; keeping previous registry cache"
                );
                crate::llm::registry::note_registry_failed_attempt();
            }
            Err(err) => {
                tracing::warn!(
                    event = "usd_registry_fetch_failed",
                    error = %err,
                    "registry pricing fetch failed; previous registry cache (if any) still applies"
                );
                crate::llm::registry::note_registry_failed_attempt();
            }
        }
    }
    if let Some(registry_cache) = registry_cache {
        let wanted: Vec<String> = crate::infra::config::usd_stage_models(&cfg.llm)
            .into_iter()
            .filter_map(|(_, model)| model.map(str::to_string))
            .collect();
        if let Some(ar) = cfg.auto_review_mut() {
            let ambiguous =
                crate::llm::registry::maybe_apply_registry_cache(ar, &registry_cache, &wanted);
            if !ambiguous.is_empty() {
                tracing::warn!(
                    event = "usd_registry_ambiguous",
                    models = %ambiguous.join(", "),
                    "stage models match multiple registry entries at different prices; \
                     treated as unresolved (unknown is never priced by guessing)"
                );
            }
        }
    }
}
