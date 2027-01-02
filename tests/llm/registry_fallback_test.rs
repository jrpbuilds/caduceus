//! models.dev registry fallback pins: alias rule set
//! (exact / vendor-scoped / explicit-alias-table /
//! bare-with-distinct-price uniqueness, `:free` strip at list
//! price, dated suffixes never stripped), registry cache TTL (≤7d usable, older
//! absent) + schema-versioned salvage round-trip, bounded
//! keyless fetch (cap / malformed / HTTP failure), load-time
//! precedence across all five sources incl. registry-vs-
//! stale disagreement and the STILL REFUSE contract, tick
//! apply precedence, and the doctor `registry` row.
//! Fixture payloads only — zero live calls (the startup-leg
//! registry fetch is pointed at wiremock via the
//! `CADUCEUS_MODELS_DEV_URL` seam).

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use caduceus::config::{Config, RawEnv};
use caduceus::infra::config::{review_usd_rates, UsdContextTier, UsdRateSource, UsdRates};
use caduceus::llm::pricing::{
    maybe_refresh_pricing_cache, reset_refresh_throttle_for_tests, store_pricing_cache,
    CachedPricing, PRICING_CACHE_SCHEMA_VERSION,
};
use caduceus::llm::registry::{
    fetch_registry_index, load_registry_cache, parse_registry_payload, registry_cache_path,
    reset_registry_refresh_throttle_for_tests, store_registry_cache, RegistryCacheFile,
    RegistryEntry, RegistryLookup, REGISTRY_TTL_SECS,
};
use wiremock::matchers::{header_exists, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn card(input_nano: u64, cache_read_nano: u64, output_nano: u64) -> UsdRates {
    UsdRates {
        input_nano,
        cache_read_nano,
        cache_write_nano: None,
        output_nano,
        reasoning_nano: None,
        long_context: None,
        context_tiers: Vec::new(),
    }
}

/// Trimmed models.dev-shaped payload covering the collision
/// and alias cases the rule set exists for.
fn fixture() -> serde_json::Value {
    serde_json::json!({
        "openai": { "models": {
            "gpt-4o-mini": { "cost": { "input": 0.15, "output": 0.6, "cache_read": 0.075 } },
            "free-model": { "cost": { "input": 0, "output": 0, "cache_read": 0 } },
            "nocache-model": { "cost": { "input": 1, "output": 2 } },
            "tiered-model": { "cost": {
                "input": 1, "output": 2, "cache_read": 0.1,
                "context_over_200k": { "input": 2, "output": 4, "cache_read": 0.2 },
                "tiers": [ { "input": 2, "output": 4, "cache_read": 0.2,
                             "tier": { "type": "context", "size": 256000 } } ]
            } },
            "flat-tier-model": { "cost": {
                "input": 1, "output": 2, "cache_read": 0.1,
                "context_over_200k": { "input": 2, "output": 4, "cache_read": 0.2 }
            } },
            "mixed-tier-model": { "cost": {
                "input": 1, "output": 2, "cache_read": 0.1,
                "tiers": [
                    { "input": 0.5, "output": 1, "cache_read": 0.05,
                      "tier": { "type": "context", "size": 128000 } },
                    { "input": 9, "output": 9, "cache_read": 9,
                      "tier": { "type": "banana", "size": 999999 } },
                    { "input": 8, "output": 8, "cache_read": 8 }
                ]
            } },
            "badleg-tier-model": { "cost": {
                "input": 1, "output": 2, "cache_read": 0.1,
                "tiers": [
                    { "input": -1, "output": 4, "cache_read": 0.2,
                      "tier": { "type": "context", "size": 256000 } },
                    { "input": "oops", "output": 4, "cache_read": 0.2,
                      "tier": { "type": "context", "size": 192000 } },
                    { "input": 3, "output": 6, "cache_read": 0.3,
                      "tier": { "type": "context", "size": 128000 } }
                ]
            } },
            "canon-model": { "cost": { "input": 3, "output": 6, "cache_read": 1 },
                             "canonical_model_id": "acme/canon-model" }
        } },
        "acme": { "models": {
            "shared-model": { "cost": { "input": 1, "output": 2, "cache_read": 0.5 } },
            "conflict-model": { "cost": { "input": 1, "output": 2, "cache_read": 0.5 } },
            "acme/dual-model": { "cost": { "input": 3, "output": 6, "cache_read": 1 } }
        } },
        "globex": { "models": {
            "shared-model": { "cost": { "input": 1, "output": 2, "cache_read": 0.5 } },
            "conflict-model": { "cost": { "input": 9, "output": 9, "cache_read": 9 } },
            "dual-model": { "cost": { "input": 7, "output": 7, "cache_read": 7 } }
        } }
    })
}

fn fixture_index() -> caduceus::llm::registry::RegistryIndex {
    let entries = parse_registry_payload(&serde_json::to_vec(&fixture()).expect("fixture bytes"))
        .expect("fixture parses");
    caduceus::llm::registry::RegistryIndex::from_entries(entries)
}

// ---------- alias rule set ----------

#[test]
fn alias_exact_canonical_and_vendor_scoped_hits() {
    let index = fixture_index();
    assert_eq!(
        index.lookup("gpt-4o-mini"),
        RegistryLookup::Hit(card(150_000_000, 75_000_000, 600_000_000))
    );
    // Canonical id resolves the entry that carries it.
    assert_eq!(
        index.lookup("acme/canon-model"),
        RegistryLookup::Hit(card(3_000_000_000, 1_000_000_000, 6_000_000_000))
    );
    // Vendor scope disambiguates the conflicting bare id.
    assert_eq!(
        index.lookup("globex/conflict-model"),
        RegistryLookup::Hit(card(9_000_000_000, 9_000_000_000, 9_000_000_000))
    );
    // Fully-qualified key exact hit.
    assert_eq!(
        index.lookup("acme/dual-model"),
        RegistryLookup::Hit(card(3_000_000_000, 1_000_000_000, 6_000_000_000))
    );
}

#[test]
fn alias_bare_uniqueness_free_strip_and_misses() {
    let index = fixture_index();
    // Uniform price across providers → bare hit.
    assert_eq!(
        index.lookup("shared-model"),
        RegistryLookup::Hit(card(1_000_000_000, 500_000_000, 2_000_000_000))
    );
    // Conflicting prices → ambiguous designed miss.
    assert_eq!(index.lookup("conflict-model"), RegistryLookup::Ambiguous);
    assert_eq!(index.lookup("dual-model"), RegistryLookup::Ambiguous);
    // `:free` strips to the base entry but prices at LIST.
    assert_eq!(
        index.lookup("gpt-4o-mini:free"),
        RegistryLookup::Hit(card(150_000_000, 75_000_000, 600_000_000)),
        ":free must never turn a priced entry free"
    );
    // Genuinely all-zero registry entry is the only free.
    assert_eq!(
        index.lookup("free-model"),
        RegistryLookup::Hit(card(0, 0, 0))
    );
    // Entry without a cache_read leg is skipped at parse → miss.
    assert_eq!(index.lookup("nocache-model"), RegistryLookup::Miss);
    // Arbitrary gateway alias misses by design.
    assert_eq!(index.lookup("my-chat"), RegistryLookup::Miss);
    // Case folds.
    assert_eq!(
        index.lookup("GPT-4O-MINI"),
        RegistryLookup::Hit(card(150_000_000, 75_000_000, 600_000_000))
    );
    // Dated suffixes are never stripped.
    assert_eq!(index.lookup("gpt-4o-mini-2024-05-13"), RegistryLookup::Miss);
}

#[test]
fn alias_table_resolves_deepseek_deployment_alias() {
    // Explicit-table step: the gateway
    // deployment alias `deepseek-flash-latest` resolves via
    // its canonical registry id, still under distinct-price
    // uniqueness; an absent target misses by design.
    let payload = serde_json::json!({
        "deepseek": { "models": {
            "deepseek-v4-flash": { "cost": { "input": 0.3, "output": 1.2, "cache_read": 0.03 } }
        } }
    });
    let entries = parse_registry_payload(&serde_json::to_vec(&payload).expect("payload bytes"))
        .expect("payload parses");
    let index = caduceus::llm::registry::RegistryIndex::from_entries(entries);
    assert_eq!(
        index.lookup("deepseek-flash-latest"),
        RegistryLookup::Hit(card(300_000_000, 30_000_000, 1_200_000_000))
    );
    // Canonical id itself still hits exactly.
    assert_eq!(
        index.lookup("deepseek-v4-flash"),
        RegistryLookup::Hit(card(300_000_000, 30_000_000, 1_200_000_000))
    );

    // Same alias target carried at two prices upstream →
    // ambiguous designed miss, never a guessed price.
    let conflicted = serde_json::json!({
        "deepseek": { "models": {
            "deepseek-v4-flash": { "cost": { "input": 0.3, "output": 1.2, "cache_read": 0.03 } }
        } },
        "reseller": { "models": {
            "deepseek-v4-flash": { "cost": { "input": 0.9, "output": 9, "cache_read": 0.09 } }
        } }
    });
    let entries = parse_registry_payload(&serde_json::to_vec(&conflicted).expect("payload bytes"))
        .expect("payload parses");
    let index = caduceus::llm::registry::RegistryIndex::from_entries(entries);
    assert_eq!(
        index.lookup("deepseek-flash-latest"),
        RegistryLookup::Ambiguous
    );

    // Target absent from the registry → miss (falls through
    // the bare step, which also misses).
    let empty = caduceus::llm::registry::RegistryIndex::from_entries(Vec::new());
    assert_eq!(empty.lookup("deepseek-flash-latest"), RegistryLookup::Miss);
}

#[test]
fn registry_tiers_map_to_context_tiers_at_declared_threshold() {
    // Boundary: registry tiers land in the
    // fetched-card context_tiers mechanism (strictly-greater
    // selection downstream) — never in the inclusive
    // hand-written long_context field.
    let index = fixture_index();
    let mut expected = card(1_000_000_000, 100_000_000, 2_000_000_000);
    expected.context_tiers = vec![UsdContextTier {
        threshold_tokens: 256_000,
        input_nano: Some(2_000_000_000),
        cache_read_nano: Some(200_000_000),
        cache_write_nano: None,
        output_nano: Some(4_000_000_000),
        reasoning_nano: None,
    }];
    assert_eq!(index.lookup("tiered-model"), RegistryLookup::Hit(expected));
}

#[test]
fn registry_flat_context_over_200k_maps_to_200k_tier_without_tiers_key() {
    let index = fixture_index();
    let mut expected = card(1_000_000_000, 100_000_000, 2_000_000_000);
    expected.context_tiers = vec![UsdContextTier {
        threshold_tokens: 200_000,
        input_nano: Some(2_000_000_000),
        cache_read_nano: Some(200_000_000),
        cache_write_nano: None,
        output_nano: Some(4_000_000_000),
        reasoning_nano: None,
    }];
    assert_eq!(
        index.lookup("flat-tier-model"),
        RegistryLookup::Hit(expected)
    );
}

#[test]
fn registry_unknown_condition_tiers_skip_per_tier_base_card_intact() {
    // Aligned with the gateway overrides rule: a tier entry
    // with an unrecognized (or missing) condition is skipped;
    // valid sibling tiers and the base card survive.
    let index = fixture_index();
    let mut expected = card(1_000_000_000, 100_000_000, 2_000_000_000);
    expected.context_tiers = vec![UsdContextTier {
        threshold_tokens: 128_000,
        input_nano: Some(500_000_000),
        cache_read_nano: Some(50_000_000),
        cache_write_nano: None,
        output_nano: Some(1_000_000_000),
        reasoning_nano: None,
    }];
    assert_eq!(
        index.lookup("mixed-tier-model"),
        RegistryLookup::Hit(expected)
    );
}

#[test]
fn registry_malformed_tier_leg_skips_tier_absent_leg_inherits() {
    // Fail-closed per tier (Owen alignment): a present-but
    // -malformed leg (negative number, wrong JSON type)
    // skips that whole tier; the valid sibling tier and the
    // base card survive. Absent legs inherit — pinned by the
    // unset cache_write legs in the tier expectations above.
    let index = fixture_index();
    let mut expected = card(1_000_000_000, 100_000_000, 2_000_000_000);
    expected.context_tiers = vec![UsdContextTier {
        threshold_tokens: 128_000,
        input_nano: Some(3_000_000_000),
        cache_read_nano: Some(300_000_000),
        cache_write_nano: None,
        output_nano: Some(6_000_000_000),
        reasoning_nano: None,
    }];
    assert_eq!(
        index.lookup("badleg-tier-model"),
        RegistryLookup::Hit(expected)
    );
}

// ---------- fetch bounds (wiremock, zero spend) ----------

#[tokio::test]
async fn fetch_is_keyless_and_parses_fixture() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(fixture()))
        .mount(&server)
        .await;
    // Mounted last, matched first: any credential attached to
    // the registry origin turns the fetch into a 401 failure.
    Mock::given(method("GET"))
        .and(path("/api.json"))
        .and(header_exists("authorization"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;
    let index = fetch_registry_index(
        &format!("{}/api.json", server.uri()),
        Duration::from_secs(5),
    )
    .await
    .expect("keyless fetch succeeds");
    assert_eq!(
        index.lookup("gpt-4o-mini"),
        RegistryLookup::Hit(card(150_000_000, 75_000_000, 600_000_000))
    );
}

#[tokio::test]
async fn fetch_errors_on_5xx_malformed_and_oversize() {
    let failing = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api.json"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&failing)
        .await;
    let err = fetch_registry_index(
        &format!("{}/api.json", failing.uri()),
        Duration::from_secs(5),
    )
    .await
    .expect_err("5xx must error");
    assert!(err.to_string().contains("503"), "got: {err}");

    let malformed = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api.json"))
        .respond_with(ResponseTemplate::new(200).set_body_string("{not json"))
        .mount(&malformed)
        .await;
    let err = fetch_registry_index(
        &format!("{}/api.json", malformed.uri()),
        Duration::from_secs(5),
    )
    .await
    .expect_err("malformed payload must error");
    assert!(
        err.to_string().contains("registry fetch parse"),
        "got: {err}"
    );

    let oversize = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api.json"))
        .respond_with(ResponseTemplate::new(200).set_body_string("x".repeat(16 * 1024 * 1024 + 1)))
        .mount(&oversize)
        .await;
    let err = fetch_registry_index(
        &format!("{}/api.json", oversize.uri()),
        Duration::from_secs(10),
    )
    .await
    .expect_err("oversize body must error");
    assert!(err.to_string().contains("exceeds size cap"), "got: {err}");
}

// ---------- registry cache file ----------

fn reg_entry(key: &str, card: UsdRates) -> RegistryEntry {
    RegistryEntry {
        key: key.to_string(),
        canonical_model_id: None,
        card: Some(card),
        context_window: None,
    }
}

#[test]
fn registry_cache_round_trip_ttl_boundary_and_perms() {
    let dir = tempfile::tempdir().expect("tempdir");
    let now = chrono::Utc::now().timestamp();
    let cache = RegistryCacheFile::new(
        now - REGISTRY_TTL_SECS + 60,
        vec![reg_entry("m", card(1, 2, 3))],
    );
    store_registry_cache(dir.path(), &cache).expect("store");
    assert_eq!(load_registry_cache(dir.path()), Some(cache.clone()));
    assert!(cache.is_fresh(now), "inside TTL reads fresh");
    let stale = RegistryCacheFile {
        fetched_at_unix: now - REGISTRY_TTL_SECS - 60,
        ..cache
    };
    assert!(!stale.is_fresh(now), "past TTL reads stale");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(registry_cache_path(dir.path()))
            .expect("meta")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "registry cache file must be 0600");
    }
}

#[test]
fn registry_cache_salvages_good_entries_and_rejects_wrong_version() {
    let dir = tempfile::tempdir().expect("tempdir");
    let good = serde_json::to_value(reg_entry("good-model", card(1, 2, 3))).expect("entry json");
    let good2 = serde_json::to_value(reg_entry("other-model", card(4, 5, 6))).expect("entry json");
    let salvaged = format!(
        "{{\"schema_version\":1,\"fetched_at_unix\":123,\"entries\":[{good},{{\"key\":42}},{good2}]}}"
    );
    std::fs::write(registry_cache_path(dir.path()), salvaged).expect("write");
    let loaded = load_registry_cache(dir.path()).expect("salvage load");
    assert_eq!(loaded.fetched_at_unix, 123);
    assert_eq!(
        loaded.entries.len(),
        2,
        "bad entry skipped, siblings survive"
    );
    assert_eq!(loaded.entries[0].key, "good-model");

    let wrong_version =
        format!("{{\"schema_version\":99,\"fetched_at_unix\":123,\"entries\":[{good}]}}");
    std::fs::write(registry_cache_path(dir.path()), wrong_version).expect("write");
    assert_eq!(load_registry_cache(dir.path()), None);

    std::fs::write(registry_cache_path(dir.path()), "{not json").expect("write corrupt");
    assert_eq!(load_registry_cache(dir.path()), None);
    assert_eq!(
        load_registry_cache(Path::new("/nonexistent-registry-dir")),
        None
    );
}

// ---------- load-time precedence ----------

fn load_with_caches(
    review_yaml: &str,
    finder: Option<&str>,
    verifier: Option<&str>,
    gateway: Option<&CachedPricing>,
    registry: Option<&RegistryCacheFile>,
) -> Result<Config, caduceus::infra::error::CaduceusError> {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_dir = dir.path().join("state");
    std::fs::create_dir_all(&state_dir).expect("state dir");
    if let Some(cache) = gateway {
        store_pricing_cache(&state_dir, cache).expect("seed gateway cache");
    }
    if let Some(cache) = registry {
        store_registry_cache(&state_dir, cache).expect("seed registry cache");
    }
    let dir = Box::leak(Box::new(dir));
    let path = dir.path().join("config.yaml");
    let body = format!(
        "state_dir: \"{}\"\n\
         sandbox:\n  image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n\
         review:\n{}",
        state_dir.display(),
        review_yaml
    );
    std::fs::write(&path, body).expect("write config");
    let env = RawEnv {
        caduceus_llm_model: finder.map(str::to_string),
        caduceus_llm_model_verifier: verifier.map(str::to_string),
        ..Default::default()
    };
    Config::load_from_captured(&path, &env)
}

fn fresh_gateway(models: BTreeMap<String, UsdRates>) -> CachedPricing {
    CachedPricing {
        schema_version: PRICING_CACHE_SCHEMA_VERSION,
        fetched_at_unix: chrono::Utc::now().timestamp(),
        models,
    }
}

fn stale_gateway(models: BTreeMap<String, UsdRates>) -> CachedPricing {
    CachedPricing {
        schema_version: PRICING_CACHE_SCHEMA_VERSION,
        fetched_at_unix: chrono::Utc::now().timestamp() - 10 * 86_400,
        models,
    }
}

fn fresh_registry(entries: Vec<RegistryEntry>) -> RegistryCacheFile {
    RegistryCacheFile::new(chrono::Utc::now().timestamp(), entries)
}

#[test]
fn registry_beats_stale_gateway_and_stale_fills_rest() {
    let gateway = stale_gateway(BTreeMap::from([
        ("finder-model".to_string(), card(1, 1, 1)),
        ("verifier-model".to_string(), card(4, 5, 6)),
    ]));
    let registry = fresh_registry(vec![reg_entry(
        "finder-model",
        card(150_000_000, 75_000_000, 600_000_000),
    )]);
    let cfg = load_with_caches(
        "  usd_ceiling: 1.50\n",
        Some("finder-model"),
        Some("verifier-model"),
        Some(&gateway),
        Some(&registry),
    )
    .expect("ceiling resolves");
    let rates = review_usd_rates(&cfg).expect("rates");
    assert_eq!(
        rates["finder-model"],
        card(150_000_000, 75_000_000, 600_000_000),
        "fresh registry beats stale gateway on disagreement"
    );
    assert_eq!(
        rates["verifier-model"],
        card(4, 5, 6),
        "stale gateway binds where registry has no entry"
    );
    let ar = cfg.review().expect("block");
    assert_eq!(
        ar.usd_rate_sources.get("finder-model"),
        Some(&UsdRateSource::Registry {
            fetched_at_unix: registry.fetched_at_unix
        })
    );
    assert!(matches!(
        ar.usd_rate_sources.get("verifier-model"),
        Some(UsdRateSource::Stale { .. })
    ));
    // Doctor row names the registry source.
    let report = caduceus::readiness::usd_pricing_report(&cfg).expect("row present");
    assert!(
        report.models[0].source.starts_with("registry ("),
        "doctor row: {}",
        report.models[0].source
    );
}

#[test]
fn fresh_gateway_beats_registry_and_override_beats_both() {
    let gateway = fresh_gateway(BTreeMap::from([(
        "finder-model".to_string(),
        card(999, 1, 1),
    )]));
    let registry = fresh_registry(vec![reg_entry("finder-model", card(111, 2, 222))]);
    let cfg = load_with_caches(
        "  usd_ceiling: 1.50\n  usd_rates:\n    \
         verifier-model: { input: \"0.30\", cache_read: \"0.006\", output: \"1.20\" }\n",
        Some("finder-model"),
        Some("verifier-model"),
        Some(&gateway),
        Some(&registry),
    )
    .expect("ceiling resolves");
    let rates = review_usd_rates(&cfg).expect("rates");
    assert_eq!(rates["finder-model"], card(999, 1, 1), "fresh gateway wins");
    assert!(matches!(
        cfg.review()
            .expect("block")
            .usd_rate_sources
            .get("finder-model"),
        Some(UsdRateSource::Fetched { .. })
    ));

    let cfg = load_with_caches(
        "  usd_ceiling: 1.50\n  usd_rates:\n    \
         finder-model: { input: \"0.30\", cache_read: \"0.006\", output: \"1.20\" }\n",
        Some("finder-model"),
        Some("verifier-model"),
        None,
        Some(&fresh_registry(vec![
            reg_entry("finder-model", card(111, 2, 222)),
            reg_entry("verifier-model", card(333, 4, 444)),
        ])),
    )
    .expect("ceiling resolves");
    let rates = review_usd_rates(&cfg).expect("rates");
    assert_eq!(
        rates["finder-model"].input_nano, 300_000_000,
        "hand override resolves ahead of registry (the explicit door)"
    );
    assert_eq!(rates["verifier-model"], card(333, 4, 444));
    assert!(matches!(
        cfg.review()
            .expect("block")
            .usd_rate_sources
            .get("verifier-model"),
        Some(UsdRateSource::Registry { .. })
    ));
}

#[test]
fn stale_registry_is_absent_and_stale_gateway_wins() {
    let gateway = stale_gateway(BTreeMap::from([
        ("finder-model".to_string(), card(1, 1, 1)),
        ("verifier-model".to_string(), card(4, 5, 6)),
    ]));
    let registry = RegistryCacheFile::new(
        chrono::Utc::now().timestamp() - REGISTRY_TTL_SECS - 86_400,
        vec![reg_entry(
            "finder-model",
            card(150_000_000, 75_000_000, 600_000_000),
        )],
    );
    let cfg = load_with_caches(
        "  usd_ceiling: 1.50\n",
        Some("finder-model"),
        Some("verifier-model"),
        Some(&gateway),
        Some(&registry),
    )
    .expect("ceiling resolves from stale gateway");
    let rates = review_usd_rates(&cfg).expect("rates");
    assert_eq!(
        rates["finder-model"],
        card(1, 1, 1),
        "registry older than 7d is treated absent"
    );
    assert!(matches!(
        cfg.review()
            .expect("block")
            .usd_rate_sources
            .get("finder-model"),
        Some(UsdRateSource::Stale { .. })
    ));
}

/// Point the startup-leg registry fetch at a 503 wiremock so
/// refusal pins stay zero-spend and offline-safe.
async fn failing_registry_url() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api.json"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    std::env::set_var(
        "CADUCEUS_MODELS_DEV_URL",
        format!("{}/api.json", server.uri()),
    );
    server
}

#[tokio::test]
#[serial_test::serial]
async fn registry_miss_with_ceiling_still_refuses_naming_the_model() {
    reset_refresh_throttle_for_tests();
    reset_registry_refresh_throttle_for_tests();
    let _server = failing_registry_url().await;
    let err = load_with_caches(
        "  usd_ceiling: 1.50\n",
        Some("unpriced-finder"),
        Some("unpriced-verifier"),
        None,
        None,
    )
    .expect_err("registry miss + ceiling + nothing resolving must refuse");
    std::env::remove_var("CADUCEUS_MODELS_DEV_URL");
    let msg = format!("{err}");
    assert!(
        msg.contains("no entry for llm.model (finder) 'unpriced-finder'"),
        "refusal names the model, got: {msg}"
    );
    assert!(
        msg.contains("models.dev registry"),
        "refusal names the registry source, got: {msg}"
    );
}

#[tokio::test]
#[serial_test::serial]
async fn ambiguous_registry_match_is_unresolved_and_refuses() {
    reset_refresh_throttle_for_tests();
    reset_registry_refresh_throttle_for_tests();
    let _server = failing_registry_url().await;
    let registry = fresh_registry(vec![
        reg_entry("vendor-a/conflict-model", card(1, 1, 1)),
        reg_entry("vendor-b/conflict-model", card(9, 9, 9)),
    ]);
    let err = load_with_caches(
        "  usd_ceiling: 1.50\n  usd_rates:\n    \
         verifier-model: { input: \"0.30\", cache_read: \"0.006\", output: \"1.20\" }\n",
        Some("conflict-model"),
        Some("verifier-model"),
        None,
        Some(&registry),
    )
    .expect_err("ambiguous registry match must not price by guessing");
    std::env::remove_var("CADUCEUS_MODELS_DEV_URL");
    let msg = format!("{err}");
    assert!(
        msg.contains("'conflict-model'"),
        "refusal names the ambiguous model, got: {msg}"
    );
}

// ---------- tick apply precedence ----------

#[tokio::test]
#[serial_test::serial]
async fn tick_fresh_gateway_overwrites_registry_stale_never_does() {
    reset_refresh_throttle_for_tests();
    reset_registry_refresh_throttle_for_tests();
    let gateway = stale_gateway(BTreeMap::from([
        ("finder-model".to_string(), card(1, 1, 1)),
        ("verifier-model".to_string(), card(4, 5, 6)),
    ]));
    let registry = fresh_registry(vec![reg_entry(
        "finder-model",
        card(150_000_000, 75_000_000, 600_000_000),
    )]);
    let mut cfg = load_with_caches(
        "  usd_ceiling: 1.50\n",
        Some("finder-model"),
        Some("verifier-model"),
        Some(&gateway),
        Some(&registry),
    )
    .expect("loads registry-resolved");
    assert!(matches!(
        cfg.review()
            .expect("ar")
            .usd_rate_sources
            .get("finder-model"),
        Some(UsdRateSource::Registry { .. })
    ));

    // Failure leg: gateway 503 → stale gateway apply must NOT
    // overwrite the registry entry (precedence at tick).
    let failing = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&failing)
        .await;
    cfg.llm.base_url = Some(failing.uri());
    maybe_refresh_pricing_cache(&mut cfg).await;
    assert_eq!(
        review_usd_rates(&cfg).and_then(|rates| rates.get("finder-model")),
        Some(&card(150_000_000, 75_000_000, 600_000_000)),
        "stale gateway never overwrites registry at tick"
    );

    // Success leg: fresh gateway DOEs overwrite registry.
    reset_refresh_throttle_for_tests();
    let ok_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [ { "id": "finder-model", "pricing": {
                "input_nano_usd_per_million_tokens": 400000000,
                "cached_input_nano_usd_per_million_tokens": 7000000,
                "output_nano_usd_per_million_tokens": 1300000000,
                "cache_write_nano_usd_per_million_tokens": null } } ]
        })))
        .mount(&ok_server)
        .await;
    cfg.llm.base_url = Some(ok_server.uri());
    maybe_refresh_pricing_cache(&mut cfg).await;
    assert_eq!(
        review_usd_rates(&cfg).and_then(|rates| rates.get("finder-model")),
        Some(&card(400_000_000, 7_000_000, 1_300_000_000)),
        "fresh gateway overwrites registry at tick"
    );
    assert!(matches!(
        cfg.review()
            .expect("ar")
            .usd_rate_sources
            .get("finder-model"),
        Some(UsdRateSource::Fetched { .. })
    ));
}

// ---------- pricing-lookup gates ----------

#[test]
fn lookup_absent_without_ceiling_ignores_gateway_cache_at_load() {
    let gateway = fresh_gateway(BTreeMap::from([
        ("finder-model".to_string(), card(1, 1, 1)),
        ("verifier-model".to_string(), card(4, 5, 6)),
    ]));
    let cfg = load_with_caches(
        "  instruction: \"x\"\n",
        Some("finder-model"),
        Some("verifier-model"),
        Some(&gateway),
        None,
    )
    .expect("ceiling-less load succeeds");
    assert!(!caduceus::infra::config::usd_pricing_lookup(&cfg));
    let rates = review_usd_rates(&cfg).expect("rates");
    assert!(
        rates.is_empty(),
        "absent key + no ceiling: fetched cache is not applied, got {rates:?}"
    );
}

#[test]
fn lookup_true_without_ceiling_applies_gateway_cache_at_load() {
    let gateway = fresh_gateway(BTreeMap::from([(
        "finder-model".to_string(),
        card(1, 1, 1),
    )]));
    let cfg = load_with_caches(
        "  usd_pricing_lookup: true\n",
        Some("finder-model"),
        Some("verifier-model"),
        Some(&gateway),
        None,
    )
    .expect("ceiling-less load succeeds");
    assert!(caduceus::infra::config::usd_pricing_lookup(&cfg));
    let rates = review_usd_rates(&cfg).expect("rates");
    assert_eq!(
        rates.get("finder-model"),
        Some(&card(1, 1, 1)),
        "explicit lookup restores cached pricing without a refetch"
    );
    assert!(matches!(
        cfg.review()
            .expect("block")
            .usd_rate_sources
            .get("finder-model"),
        Some(UsdRateSource::Fetched { .. })
    ));
}

#[test]
fn lookup_false_with_ceiling_keeps_overrides_and_ignores_caches() {
    let gateway = fresh_gateway(BTreeMap::from([(
        "finder-model".to_string(),
        card(999, 1, 1),
    )]));
    let registry = fresh_registry(vec![reg_entry("finder-model", card(111, 2, 222))]);
    let cfg = load_with_caches(
        "  usd_ceiling: 1.50\n  usd_pricing_lookup: false\n  usd_rates:\n    \
         finder-model: { input: \"0.30\", cache_read: \"0.006\", output: \"1.20\" }\n    \
         verifier-model: { input: \"0.30\", cache_read: \"0.006\", output: \"1.20\" }\n",
        Some("finder-model"),
        Some("verifier-model"),
        Some(&gateway),
        Some(&registry),
    )
    .expect("complete overrides load with lookup off");
    assert!(!caduceus::infra::config::usd_pricing_lookup(&cfg));
    let rates = review_usd_rates(&cfg).expect("rates");
    assert_eq!(rates.len(), 2, "only the hand-written overrides price");
    assert_eq!(
        rates["finder-model"].input_nano, 300_000_000,
        "override wins; gateway/registry cache cards ignored"
    );
    assert!(matches!(
        cfg.review()
            .expect("block")
            .usd_rate_sources
            .get("finder-model"),
        Some(UsdRateSource::Override)
    ));
}

#[tokio::test]
#[serial_test::serial]
async fn lookup_false_with_ceiling_skips_startup_fetch_and_refuses_with_hint() {
    reset_refresh_throttle_for_tests();
    reset_registry_refresh_throttle_for_tests();
    let server = failing_registry_url().await;
    let gateway = fresh_gateway(BTreeMap::from([
        ("finder-model".to_string(), card(1, 1, 1)),
        ("verifier-model".to_string(), card(4, 5, 6)),
    ]));
    let err = load_with_caches(
        "  usd_ceiling: 1.50\n  usd_pricing_lookup: false\n",
        Some("finder-model"),
        Some("verifier-model"),
        Some(&gateway),
        None,
    )
    .expect_err("cached cards must not rescue a lookup-off ceiling load");
    std::env::remove_var("CADUCEUS_MODELS_DEV_URL");
    let msg = format!("{err}");
    assert!(
        msg.contains("usd_pricing_lookup is off"),
        "refusal carries the lookup hint, got: {msg}"
    );
    assert!(
        msg.contains("'finder-model'"),
        "refusal still names the model, got: {msg}"
    );
    let received = server.received_requests().await.expect("request log");
    assert!(
        received.is_empty(),
        "no startup registry fetch runs with lookup off"
    );
}

#[tokio::test]
#[serial_test::serial]
async fn tick_refresh_skips_fetch_and_apply_when_lookup_off() {
    reset_refresh_throttle_for_tests();
    reset_registry_refresh_throttle_for_tests();
    let mut cfg = load_with_caches(
        "  usd_ceiling: 1.50\n  usd_pricing_lookup: false\n  usd_rates:\n    \
         finder-model: { input: \"0.30\", cache_read: \"0.006\", output: \"1.20\" }\n    \
         verifier-model: { input: \"0.30\", cache_read: \"0.006\", output: \"1.20\" }\n",
        Some("finder-model"),
        Some("verifier-model"),
        None,
        None,
    )
    .expect("complete overrides load with lookup off");
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [ { "id": "finder-model", "pricing": {
                "input_nano_usd_per_million_tokens": 400000000,
                "cached_input_nano_usd_per_million_tokens": 7000000,
                "output_nano_usd_per_million_tokens": 1300000000,
                "cache_write_nano_usd_per_million_tokens": null } } ]
        })))
        .mount(&server)
        .await;
    cfg.llm.base_url = Some(server.uri());
    maybe_refresh_pricing_cache(&mut cfg).await;
    let rates = review_usd_rates(&cfg).expect("rates");
    assert_eq!(
        rates["finder-model"].input_nano, 300_000_000,
        "lookup off: tick neither fetches nor applies"
    );
    let received = server.received_requests().await.expect("request log");
    assert!(received.is_empty(), "lookup off: no gateway fetch at tick");
}

#[tokio::test]
#[serial_test::serial]
async fn tick_refresh_fetches_when_lookup_on_without_ceiling() {
    reset_refresh_throttle_for_tests();
    reset_registry_refresh_throttle_for_tests();
    let _registry_server = failing_registry_url().await;
    let mut cfg = load_with_caches(
        "  usd_pricing_lookup: true\n",
        Some("finder-model"),
        Some("verifier-model"),
        None,
        None,
    )
    .expect("lookup-on ceiling-less load succeeds");
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [ { "id": "finder-model", "pricing": {
                "input_nano_usd_per_million_tokens": 400000000,
                "cached_input_nano_usd_per_million_tokens": 7000000,
                "output_nano_usd_per_million_tokens": 1300000000,
                "cache_write_nano_usd_per_million_tokens": null } } ]
        })))
        .mount(&server)
        .await;
    cfg.llm.base_url = Some(server.uri());
    maybe_refresh_pricing_cache(&mut cfg).await;
    std::env::remove_var("CADUCEUS_MODELS_DEV_URL");
    let rates = review_usd_rates(&cfg).expect("rates");
    assert_eq!(
        rates.get("finder-model"),
        Some(&card(400_000_000, 7_000_000, 1_300_000_000)),
        "lookup on without a ceiling: tick fetches and applies pricing"
    );
}

#[test]
fn registry_limit_context_parsing_and_fail_closed_pricing() {
    let payload = serde_json::json!({
        "openai": { "models": {
            "priced-with-ctx": {
                "cost": { "input": 1, "output": 2, "cache_read": 0.5 },
                "limit": { "context": 200_000 }
            },
            "priced-bad-ctx": {
                "cost": { "input": 1, "output": 2, "cache_read": 0.5 },
                "limit": { "context": "invalid" }
            },
            "ctx-only": {
                "limit": { "context": 128_000 }
            },
            "bad-cost-good-ctx": {
                "cost": { "input": "bad", "output": 2, "cache_read": 0.5 },
                "limit": { "context": 131_072 }
            },
            "ctx-too-small": {
                "limit": { "context": 24_576 }
            }
        } },
        "acme": { "models": {
            "shared-ctx": { "limit": { "context": 256_000 } },
            "ctx-only": { "limit": { "context": 100_000 } },
            "vendor-ctx": { "limit": { "context": 196_608 } },
            "alias-test": {
                "canonical_model_id": "acme/deepseek-v4-flash",
                "limit": { "context": 163_840 }
            }
        } },
        "globex": { "models": {
            "shared-ctx": { "limit": { "context": 128_000 } },
            "vendor-ctx": { "limit": { "context": 65_536 } }
        } }
    });
    let entries = parse_registry_payload(&serde_json::to_vec(&payload).unwrap()).unwrap();
    let index = caduceus::llm::registry::RegistryIndex::from_entries(entries);

    // Malformed limit.context preserves valid pricing.
    assert_eq!(
        index.lookup("openai/priced-bad-ctx"),
        RegistryLookup::Hit(card(1_000_000_000, 500_000_000, 2_000_000_000))
    );
    assert_eq!(index.lookup_context_window("openai/priced-bad-ctx"), None);

    // Cost-less entries are invisible to USD pricing lookup.
    assert_eq!(index.lookup("openai/ctx-only"), RegistryLookup::Miss);
    assert_eq!(
        index.lookup("openai/bad-cost-good-ctx"),
        RegistryLookup::Miss
    );
    assert_eq!(
        index.lookup_context_window("openai/ctx-only"),
        Some(128_000)
    );
    assert_eq!(
        index.lookup_context_window("openai/ctx-only:free"),
        Some(128_000)
    );
    assert_eq!(
        index.lookup_context_window("openai/bad-cost-good-ctx"),
        Some(131_072)
    );
    assert_eq!(index.lookup_context_window("openai/ctx-too-small"), None);

    // Vendor-scoped hit does not mix with other vendor's window.
    assert_eq!(
        index.lookup_context_window("acme/vendor-ctx"),
        Some(196_608)
    );
    // Bare id with differing windows: 2-entry lower median equals min.
    assert_eq!(index.lookup_context_window("shared-ctx"), Some(128_000));
    // Explicit alias resolves context window.
    assert_eq!(
        index.lookup_context_window("deepseek-flash-latest"),
        Some(163_840)
    );
}

fn ctx_entry(key: &str, canonical: Option<&str>, context_window: u64) -> RegistryEntry {
    RegistryEntry {
        key: key.to_string(),
        canonical_model_id: canonical.map(str::to_string),
        card: None,
        context_window: Some(context_window),
    }
}

#[test]
fn context_window_prefers_canonical_first_party_entry() {
    let index = caduceus::llm::registry::RegistryIndex::from_entries(vec![
        ctx_entry(
            "deepseek/deepseek-v4-flash",
            Some("deepseek/deepseek-v4-flash"),
            1_000_000,
        ),
        ctx_entry(
            "qvac/deepseek-v4-flash",
            Some("deepseek/deepseek-v4-flash"),
            32_768,
        ),
    ]);
    assert_eq!(
        index.lookup_context_window("deepseek-v4-flash"),
        Some(1_000_000)
    );
    assert_eq!(
        index.lookup_context_window("deepseek-flash-latest"),
        Some(1_000_000)
    );
    assert_eq!(
        index.lookup_context_window("qvac/deepseek-v4-flash"),
        Some(32_768)
    );
}

#[test]
fn context_window_lower_median_resists_single_outlier_without_canonical() {
    let windows = [32_768, 256_000, 1_000_000, 1_000_000, 1_048_576];
    let entries: Vec<RegistryEntry> = windows
        .iter()
        .enumerate()
        .map(|(i, &cw)| ctx_entry(&format!("reseller{i}/model-x"), Some("vendor/model-x"), cw))
        .collect();
    let index = caduceus::llm::registry::RegistryIndex::from_entries(entries);
    assert_eq!(index.lookup_context_window("model-x"), Some(1_000_000));
}

#[test]
fn context_window_two_way_noncanonical_split_takes_lower() {
    let index = caduceus::llm::registry::RegistryIndex::from_entries(vec![
        ctx_entry("vendor-a/model-y", Some("vendor/model-y"), 128_000),
        ctx_entry("vendor-b/model-y", Some("vendor/model-y"), 200_000),
    ]);
    assert_eq!(index.lookup_context_window("model-y"), Some(128_000));
}

#[test]
fn registry_cache_v1_decodes_preserving_version_and_v2_round_trips() {
    let dir = tempfile::tempdir().expect("tempdir");
    let v1_entry = serde_json::json!({
        "key": "openai/gpt-4o-mini",
        "card": {
            "input_nano": 150_000_000,
            "cache_read_nano": 75_000_000,
            "output_nano": 600_000_000
        }
    });
    let v1_json = serde_json::json!({
        "schema_version": 1,
        "fetched_at_unix": 500,
        "entries": [v1_entry]
    });
    std::fs::write(
        registry_cache_path(dir.path()),
        serde_json::to_vec(&v1_json).unwrap(),
    )
    .unwrap();
    let loaded_v1 = load_registry_cache(dir.path()).expect("v1 loads");
    assert_eq!(loaded_v1.schema_version, 1);
    assert_eq!(loaded_v1.entries.len(), 1);
    assert_eq!(loaded_v1.entries[0].context_window, None);

    let v2_cache = RegistryCacheFile::new(
        600,
        vec![RegistryEntry {
            key: "acme/ctx-only".to_string(),
            canonical_model_id: None,
            card: None,
            context_window: Some(200_000),
        }],
    );
    assert_eq!(v2_cache.schema_version, 2);
    store_registry_cache(dir.path(), &v2_cache).expect("store v2");
    let loaded_v2 = load_registry_cache(dir.path()).expect("v2 loads");
    assert_eq!(loaded_v2, v2_cache);
}

#[tokio::test]
#[serial_test::serial]
async fn maybe_refresh_model_catalog_skips_registry_when_gateway_has_window() {
    use caduceus::infra::config::{resolve_finder_max_prompt_tokens, ContextWindowSource};
    use caduceus::llm::pricing::maybe_refresh_model_catalog;
    use caduceus::review::engine::finder::effective_prompt_limit;

    reset_refresh_throttle_for_tests();
    reset_registry_refresh_throttle_for_tests();

    let reg_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "openai": { "models": {
                "reg-only": { "limit": { "context": 160_000 } }
            } }
        })))
        .mount(&reg_server)
        .await;
    std::env::set_var(
        "CADUCEUS_MODELS_DEV_URL",
        format!("{}/api.json", reg_server.uri()),
    );

    // Gateway supplies window -> models.dev is NOT fetched.
    let gw_with_ctx = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [{ "id": "gw-model", "context_length": 200_000 }]
        })))
        .mount(&gw_with_ctx)
        .await;

    let mut cfg = load_with_caches(
        "  usd_pricing_lookup: false\n",
        Some("gw-model"),
        None,
        None,
        None,
    )
    .unwrap();
    cfg.llm.base_url = Some(gw_with_ctx.uri());
    maybe_refresh_model_catalog(&mut cfg).await;
    assert!(
        reg_server.received_requests().await.unwrap().is_empty(),
        "models.dev must be skipped when gateway reported finder window"
    );
    assert_eq!(
        resolve_finder_max_prompt_tokens(&cfg, "gw-model").0,
        effective_prompt_limit(200_000)
    );

    // Gateway omits window -> models.dev IS fetched and applied.
    reset_refresh_throttle_for_tests();
    reset_registry_refresh_throttle_for_tests();
    let gw_no_ctx = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [{ "id": "reg-only" }]
        })))
        .mount(&gw_no_ctx)
        .await;

    let mut cfg2 = load_with_caches(
        "  usd_pricing_lookup: false\n",
        Some("reg-only"),
        None,
        None,
        None,
    )
    .unwrap();
    cfg2.llm.base_url = Some(gw_no_ctx.uri());
    maybe_refresh_model_catalog(&mut cfg2).await;
    std::env::remove_var("CADUCEUS_MODELS_DEV_URL");

    assert_eq!(reg_server.received_requests().await.unwrap().len(), 1);
    let (limit, src) = resolve_finder_max_prompt_tokens(&cfg2, "reg-only");
    assert_eq!(limit, effective_prompt_limit(160_000));
    assert!(matches!(src, ContextWindowSource::Registry { .. }));
}
