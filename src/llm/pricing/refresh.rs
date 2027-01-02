//! Cache apply + tick refresh legs (gateway leg, then registry leg).

use super::cache::{
    load_context_window_cache, load_pricing_cache, store_context_window_cache, store_pricing_cache,
    CachedContextWindows, CachedPricing,
};
use super::fetch::{
    fetch_gateway_catalog, fetch_pricing_cards, note_failed_attempt, refresh_throttled,
    FETCH_TIMEOUT,
};
use crate::infra::config::{ContextWindowSource, ReviewConfig, UsdRateSource};
use crate::review::engine::finder::MIN_RESERVED_CONTEXT_WINDOW_TOKENS;

/// Merge gateway context windows under precedence:
/// override > fresh gateway > registry > stale gateway.
pub fn apply_context_window_cache(ar: &mut ReviewConfig, cache: &CachedContextWindows) {
    if ar.context_window_tokens.is_some() {
        return;
    }
    let source = if cache.is_fresh(chrono::Utc::now().timestamp()) {
        ContextWindowSource::Gateway {
            fetched_at_unix: cache.fetched_at_unix,
        }
    } else {
        ContextWindowSource::StaleGateway {
            fetched_at_unix: cache.fetched_at_unix,
        }
    };
    for (model, &window) in &cache.models {
        if window <= MIN_RESERVED_CONTEXT_WINDOW_TOKENS {
            continue;
        }
        let existing = ar.discovered_context_window_sources.get(model);
        if matches!(existing, Some(ContextWindowSource::Override)) {
            continue;
        }
        if matches!(source, ContextWindowSource::StaleGateway { .. })
            && matches!(existing, Some(ContextWindowSource::Registry { .. }))
        {
            continue;
        }
        ar.discovered_context_windows.insert(model.clone(), window);
        ar.discovered_context_window_sources
            .insert(model.clone(), source);
    }
}

/// Merge cache cards: override-sourced entries are pinned and a
/// stale gateway card never overwrites a registry entry (a fresh
/// one does). Every other entry takes the cache card — stale still
/// binds — stamped with the cache's freshness.
pub fn apply_pricing_cache(ar: &mut ReviewConfig, cache: &CachedPricing) {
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
/// would otherwise wait for the next restart. Runs only when USD
/// pricing lookup resolved on (absent key follows the ceiling),
/// when the cache is missing or past TTL, and once the throttle
/// expires. Best-effort — failures keep the previous cache (stale
/// still binds), never fail the tick, and a persist failure still
/// applies this tick's fetched cards.
pub async fn maybe_refresh_pricing_cache(cfg: &mut crate::infra::config::Config) {
    if !crate::infra::config::usd_pricing_lookup(cfg) {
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
        if let Some(ar) = cfg.review_mut() {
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
        if let Some(ar) = cfg.review_mut() {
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

/// Refresh gateway pricing and/or context windows with a single `/v1/models`
/// GET per tick, fetching `models.dev` only when needed.
/// Short-circuits with zero network I/O when neither pricing lookup nor
/// context-window discovery is active.
pub async fn maybe_refresh_model_catalog(cfg: &mut crate::infra::config::Config) {
    let want_pricing = crate::infra::config::usd_pricing_lookup(cfg);
    let use_oci = crate::executor::oci_tail::review_executed_via_oci(cfg);
    let base_url = if use_oci {
        cfg.sandbox
            .as_ref()
            .and_then(|s| s.base_url.as_deref())
            .or(cfg.llm.base_url.as_deref())
    } else {
        cfg.llm.base_url.as_deref()
    }
    .map(str::trim)
    .filter(|v| !v.is_empty())
    .map(str::to_string);
    let finder_model = if use_oci {
        cfg.sandbox
            .as_ref()
            .and_then(|s| s.model.as_deref())
            .or(cfg.llm.model.as_deref())
    } else {
        cfg.llm.model.as_deref()
    }
    .map(str::trim)
    .filter(|v| !v.is_empty())
    .map(str::to_string);
    let api_key = cfg.llm.api_key.as_deref().map(str::to_string);
    let want_context = cfg
        .review()
        .is_some_and(|ar| ar.context_window_tokens.is_none())
        && base_url.is_some()
        && finder_model.is_some();

    if !want_pricing && !want_context {
        return;
    }

    let mut pricing_cache = if want_pricing {
        load_pricing_cache(&cfg.state_dir)
    } else {
        None
    };
    let mut context_cache = if want_context {
        load_context_window_cache(&cfg.state_dir)
    } else {
        None
    };
    let now_unix = chrono::Utc::now().timestamp();
    let pricing_needs =
        want_pricing && pricing_cache.as_ref().is_none_or(|c| !c.is_fresh(now_unix));
    let context_needs =
        want_context && context_cache.as_ref().is_none_or(|c| !c.is_fresh(now_unix));

    if let Some(url) = base_url.as_deref() {
        if (pricing_needs || context_needs) && !refresh_throttled() {
            match fetch_gateway_catalog(url, api_key.as_deref(), FETCH_TIMEOUT).await {
                Ok(catalog) => {
                    if want_pricing {
                        if !catalog.pricing.is_empty() {
                            let fresh = CachedPricing::new(now_unix, catalog.pricing);
                            if let Err(err) = store_pricing_cache(&cfg.state_dir, &fresh) {
                                tracing::warn!(
                                    event = "usd_pricing_cache_store_failed",
                                    error = %err,
                                    "fetched pricing cards could not be persisted; applying for this tick only"
                                );
                                note_failed_attempt();
                            }
                            pricing_cache = Some(fresh);
                        } else if pricing_needs {
                            tracing::warn!(
                                event = "usd_pricing_fetch_empty",
                                "gateway catalog priced no models; keeping previous pricing cache"
                            );
                            note_failed_attempt();
                        }
                    }
                    if !catalog.context_windows.is_empty() {
                        let fresh_ctx =
                            CachedContextWindows::new(now_unix, catalog.context_windows);
                        if let Err(err) = store_context_window_cache(&cfg.state_dir, &fresh_ctx) {
                            tracing::warn!(
                                event = "context_window_cache_store_failed",
                                error = %err,
                                "fetched context windows could not be persisted; applying for this tick only"
                            );
                            note_failed_attempt();
                        }
                        context_cache = Some(fresh_ctx);
                    } else if !want_pricing {
                        note_failed_attempt();
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        event = "model_catalog_fetch_failed",
                        error = %err,
                        "gateway model catalog fetch failed; stale caches (if any) still bind"
                    );
                    note_failed_attempt();
                }
            }
        }
    }

    if want_pricing {
        if let Some(cache) = pricing_cache {
            if let Some(ar) = cfg.review_mut() {
                apply_pricing_cache(ar, &cache);
            }
        }
    }
    if want_context {
        if let Some(cache) = context_cache {
            if let Some(ar) = cfg.review_mut() {
                apply_context_window_cache(ar, &cache);
            }
        }
    }

    let finder_has_fresh_gateway = finder_model.as_deref().is_some_and(|m| {
        cfg.review().is_some_and(|ar| {
            matches!(
                ar.discovered_context_window_sources.get(m),
                Some(ContextWindowSource::Gateway { .. })
            )
        })
    });
    let mut registry_cache = crate::llm::registry::load_registry_cache(&cfg.state_dir);
    let registry_now = chrono::Utc::now().timestamp();
    let registry_pricing_needs = want_pricing
        && registry_cache
            .as_ref()
            .is_none_or(|c| !c.is_fresh(registry_now));
    let registry_context_needs = want_context
        && !finder_has_fresh_gateway
        && registry_cache.as_ref().is_none_or(|c| {
            !c.is_fresh(registry_now)
                || c.schema_version < crate::llm::registry::REGISTRY_CACHE_VERSION
        });

    if (registry_pricing_needs || registry_context_needs)
        && !crate::llm::registry::registry_refresh_throttled()
    {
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
                        "fetched registry catalog could not be persisted; applying for this tick only"
                    );
                    crate::llm::registry::note_registry_failed_attempt();
                }
                registry_cache = Some(fresh);
            }
            Ok(_) => {
                tracing::warn!(
                    event = "usd_registry_fetch_empty",
                    "registry catalog returned no models; keeping previous registry cache"
                );
                crate::llm::registry::note_registry_failed_attempt();
            }
            Err(err) => {
                tracing::warn!(
                    event = "usd_registry_fetch_failed",
                    error = %err,
                    "registry catalog fetch failed; previous registry cache (if any) still applies"
                );
                crate::llm::registry::note_registry_failed_attempt();
            }
        }
    }

    if let Some(registry_cache) = registry_cache {
        if want_pricing {
            let wanted: Vec<String> = crate::infra::config::usd_stage_models(&cfg.llm)
                .into_iter()
                .filter_map(|(_, model)| model.map(str::to_string))
                .collect();
            if let Some(ar) = cfg.review_mut() {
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
        if want_context {
            let wanted: Vec<String> = finder_model.into_iter().collect();
            if let Some(ar) = cfg.review_mut() {
                crate::llm::registry::maybe_apply_registry_context_windows(
                    ar,
                    &registry_cache,
                    &wanted,
                );
            }
        }
    }
}
