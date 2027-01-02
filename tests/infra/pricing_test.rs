//! Automatic USD rates sourcing pins (option (a)): gateway
//! catalog fetch/parse semantics (full / null / zero / malformed
//! entries), the 24h cache (round-trip, TTL boundary, corruption
//! tolerance), load-time resolution precedence (override >
//! fresh fetch > stale cache > unresolved), the fail-closed /
//! fail-open validation contract, lazy tick refresh against a
//! wiremock gateway, and the doctor pricing-source rows.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use caduceus::config::{Config, RawEnv};
use caduceus::infra::config::{
    review_usd_rates, UsdContextTier, UsdLongContextRates, UsdRateSource, UsdRates,
};
use caduceus::infra::logging::build_test_subscriber;
use caduceus::llm::pricing::{
    fetch_pricing_cards, fetch_pricing_cards_with_backoffs_for_tests, load_pricing_cache,
    maybe_refresh_pricing_cache, models_url, parse_pricing_cards, pricing_cache_path,
    reset_refresh_throttle_for_tests, store_pricing_cache, CachedPricing,
    PRICING_CACHE_SCHEMA_VERSION, PRICING_CACHE_TTL_SECS,
};
use caduceus::review::engine::usd::{judge_response, CostSource};
use caduceus::review::TokenUsage;
use wiremock::matchers::{header, method, path};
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

fn entry(id: &str, input: &str, cached: &str, output: &str) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "pricing": {
            "input_nano_usd_per_million_tokens": serde_json::from_str::<serde_json::Value>(input).unwrap(),
            "cached_input_nano_usd_per_million_tokens": serde_json::from_str::<serde_json::Value>(cached).unwrap(),
            "output_nano_usd_per_million_tokens": serde_json::from_str::<serde_json::Value>(output).unwrap(),
            "cache_write_nano_usd_per_million_tokens": null,
        }
    })
}

// ---------- parse semantics ----------

#[test]
fn parse_full_null_zero_and_malformed_entries() {
    let payload = serde_json::json!({
        "data": [
            entry("full-model", "300000000", "6000000", "1200000000"),
            entry("free-model", "0", "0", "0"),
            entry("null-input", "null", "6000000", "1200000000"),
            entry("null-output", "300000000", "6000000", "null"),
            entry("null-cache-read", "300000000", "null", "1200000000"),
            {"id": "no-pricing"},
            {"id": 42, "pricing": {"input_nano_usd_per_million_tokens": 1}},
            {"pricing": {"input_nano_usd_per_million_tokens": 1,
                          "cached_input_nano_usd_per_million_tokens": 1,
                          "output_nano_usd_per_million_tokens": 1}},
            entry("float-leg", "1.5", "1", "1"),
        ]
    });
    let cards = parse_pricing_cards(&payload);
    assert_eq!(
        cards.get("full-model"),
        Some(&card(300_000_000, 6_000_000, 1_200_000_000))
    );
    // Explicit zero is priced-free — the only free.
    assert_eq!(cards.get("free-model"), Some(&card(0, 0, 0)));
    // Unknown (null/missing/malformed) legs skip the whole entry.
    for absent in [
        "null-input",
        "null-output",
        "null-cache-read",
        "no-pricing",
        "float-leg",
    ] {
        assert!(!cards.contains_key(absent), "{absent} must be skipped");
    }
    assert_eq!(cards.len(), 2, "only full + free survive: {cards:?}");
}

#[test]
fn parse_cache_write_leg_and_missing_data_array() {
    let payload = serde_json::json!({
        "data": [{
            "id": "m",
            "pricing": {
                "input_nano_usd_per_million_tokens": 10,
                "cached_input_nano_usd_per_million_tokens": 1,
                "output_nano_usd_per_million_tokens": 20,
                "cache_write_nano_usd_per_million_tokens": 12,
            }
        }]
    });
    let cards = parse_pricing_cards(&payload);
    assert_eq!(cards["m"].cache_write_nano, Some(12));
    assert!(parse_pricing_cards(&serde_json::json!({"nope": []})).is_empty());
    assert!(parse_pricing_cards(&serde_json::json!([])).is_empty());
}

#[test]
fn models_url_derivation_both_base_shapes() {
    assert_eq!(
        models_url("https://gateway.example/v1"),
        "https://gateway.example/v1/models"
    );
    assert_eq!(
        models_url("https://gateway.example/v1/"),
        "https://gateway.example/v1/models"
    );
    assert_eq!(
        models_url("https://gateway.example"),
        "https://gateway.example/v1/models"
    );
}

// ---------- fetch against wiremock ----------

#[tokio::test]
async fn fetch_cards_with_bearer_and_derived_path() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .and(header("authorization", "Bearer test-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [
                entry("finder-model", "300000000", "6000000", "1200000000"),
                entry("broken", "null", "1", "1"),
            ]
        })))
        .mount(&server)
        .await;
    // Bare-host base derives /v1/models; /v1-suffixed base derives
    // the same wire path — both pins ride the one mount.
    for base in [server.uri(), format!("{}/v1", server.uri())] {
        let cards = fetch_pricing_cards(&base, Some("test-key"), Duration::from_secs(5))
            .await
            .expect("fetch");
        assert_eq!(
            cards.get("finder-model"),
            Some(&card(300_000_000, 6_000_000, 1_200_000_000)),
            "base {base}"
        );
        assert!(!cards.contains_key("broken"));
    }
}

const FAST_BACKOFFS: &[Duration] = &[Duration::from_millis(10), Duration::from_millis(20)];

#[tokio::test]
async fn fetch_errors_on_5xx_and_timeout() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    let err = fetch_pricing_cards_with_backoffs_for_tests(
        &server.uri(),
        None,
        Duration::from_secs(5),
        FAST_BACKOFFS,
    )
    .await
    .expect_err("5xx must error");
    assert!(err.to_string().contains("503"), "got: {err}");

    let slow = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(500))
                .set_body_json(serde_json::json!({"data": []})),
        )
        .mount(&slow)
        .await;
    let err = fetch_pricing_cards_with_backoffs_for_tests(
        &slow.uri(),
        None,
        Duration::from_millis(200),
        FAST_BACKOFFS,
    )
    .await
    .expect_err("timeout must error");
    assert!(err.to_string().contains("pricing fetch"), "got: {err}");
}

#[tokio::test]
async fn fetch_retries_transient_5xx_then_succeeds() {
    // Bounded retry: two transient 503s, then success —
    // exactly three requests reach the gateway.
    let server = MockServer::start().await;
    // WireMock matches the earliest-mounted matching mock first, so
    // the bounded-failure 503 must mount before the success catch-all.
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(2)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [entry("finder-model", "300000000", "6000000", "1200000000")]
        })))
        .mount(&server)
        .await;
    let cards = fetch_pricing_cards_with_backoffs_for_tests(
        &server.uri(),
        None,
        Duration::from_secs(5),
        FAST_BACKOFFS,
    )
    .await
    .expect("transient 5xx must retry to success");
    assert!(cards.contains_key("finder-model"), "third attempt prices");
    assert_eq!(
        server.received_requests().await.expect("requests").len(),
        3,
        "exactly two retries after the first attempt"
    );
}

#[tokio::test]
async fn fetch_does_not_retry_permanent_4xx() {
    // A permanent 4xx fails on the first attempt — the
    // bounded retry never multiplies a refusal-class error.
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    let err = fetch_pricing_cards(&server.uri(), None, Duration::from_secs(5))
        .await
        .expect_err("404 must error");
    assert!(err.to_string().contains("404"), "got: {err}");
    assert_eq!(
        server.received_requests().await.expect("requests").len(),
        1,
        "permanent 4xx is not retried"
    );
}

#[tokio::test]
async fn fetch_retries_429_then_succeeds() {
    // 429 is Retryable like 5xx — same bounded retry.
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(429))
        .up_to_n_times(2)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [entry("finder-model", "300000000", "6000000", "1200000000")]
        })))
        .mount(&server)
        .await;
    let cards = fetch_pricing_cards_with_backoffs_for_tests(
        &server.uri(),
        None,
        Duration::from_secs(5),
        FAST_BACKOFFS,
    )
    .await
    .expect("429s must retry to success");
    assert!(cards.contains_key("finder-model"), "third attempt prices");
    assert_eq!(
        server.received_requests().await.expect("requests").len(),
        3,
        "exactly two retries after the first attempt"
    );
}

#[tokio::test]
async fn fetch_does_not_retry_malformed_success_body() {
    // A 200 whose body fails to parse is Fatal — retrying
    // the identical request cannot fix the payload.
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_string("not json"))
        .mount(&server)
        .await;
    let err = fetch_pricing_cards(&server.uri(), None, Duration::from_secs(5))
        .await
        .expect_err("malformed 200 body must error");
    assert!(err.to_string().contains("parse"), "got: {err}");
    assert_eq!(
        server.received_requests().await.expect("requests").len(),
        1,
        "parse failure is not retried"
    );
}

#[tokio::test]
async fn fetch_retries_request_timeout() {
    // A per-attempt timeout is a transport (Retryable)
    // failure, so the bounded retry fires. The total-budget
    // deadline may legitimately cut the final attempt under
    // load, so the pin is "retried at least once", not an exact
    // count (the 429/5xx tests pin the exact bound).
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(400))
                .set_body_json(serde_json::json!({
                    "data": [entry("finder-model", "300000000", "6000000", "1200000000")]
                })),
        )
        .mount(&server)
        .await;
    let err = fetch_pricing_cards_with_backoffs_for_tests(
        &server.uri(),
        None,
        Duration::from_millis(150),
        FAST_BACKOFFS,
    )
    .await
    .expect_err("every attempt times out before the delayed response");
    assert!(err.to_string().contains("pricing fetch"), "got: {err}");
    let requests = server.received_requests().await.expect("requests").len();
    assert!(
        requests >= 2,
        "timeout must retry at least once, got {requests} request(s)"
    );
}

// ---------- cache file ----------

#[test]
fn cache_round_trip_and_ttl_boundary() {
    let dir = tempfile::tempdir().expect("tempdir");
    let now = chrono::Utc::now().timestamp();
    let cache = CachedPricing {
        schema_version: PRICING_CACHE_SCHEMA_VERSION,
        fetched_at_unix: now - PRICING_CACHE_TTL_SECS + 60,
        models: BTreeMap::from([("m".to_string(), card(1, 2, 3))]),
    };
    store_pricing_cache(dir.path(), &cache).expect("store");
    assert_eq!(load_pricing_cache(dir.path()), Some(cache.clone()));
    assert!(cache.is_fresh(now), "inside TTL reads fresh");
    let stale = CachedPricing {
        schema_version: PRICING_CACHE_SCHEMA_VERSION,
        fetched_at_unix: now - PRICING_CACHE_TTL_SECS - 60,
        ..cache
    };
    assert!(!stale.is_fresh(now), "past TTL reads stale");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(pricing_cache_path(dir.path()))
            .expect("meta")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "cache file must be 0600");
    }
}

#[test]
fn corrupt_cache_reads_as_absent() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(pricing_cache_path(dir.path()), "{not json").expect("write corrupt");
    assert_eq!(load_pricing_cache(dir.path()), None);
    assert_eq!(
        load_pricing_cache(Path::new("/nonexistent-pricing-dir")),
        None
    );
}

#[test]
#[serial_test::serial]
fn unreadable_cache_warns_and_reads_as_absent() {
    // A cache that exists but cannot be read (IO
    // error other than NotFound — e.g. an operator permission
    // fault) warns naming the file instead of being silently
    // conflated with a missing cache; it still reads as
    // absent. Capture mirrors
    // tests/config/token_gh_warning_test.rs (file-backed
    // subscriber via `set_default`); #[serial] because
    // callsite interest is process-wide and cached.
    fn capture_load(state_dir: &Path) -> (Option<CachedPricing>, String) {
        let dir = tempfile::tempdir().expect("capture tempdir");
        let capture = dir.path().join("events.log");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&capture)
            .expect("open capture file");
        let subscriber = build_test_subscriber(std::sync::Mutex::new(file));
        let loaded = {
            let _guard = tracing::subscriber::set_default(subscriber);
            tracing::callsite::rebuild_interest_cache();
            load_pricing_cache(state_dir)
        };
        let body = std::fs::read_to_string(&capture).expect("read capture");
        (loaded, body)
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let path = pricing_cache_path(dir.path());

    // Permission fault: chmod 000 errors for non-root users
    // but root bypasses it, so run this subcase only when the
    // read actually fails; always restore the mode afterwards.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(&path, "{}").expect("seed cache file");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000))
            .expect("chmod 000 cache file");
        if std::fs::read_to_string(&path).is_err() {
            let (loaded, body) = capture_load(dir.path());
            assert_eq!(loaded, None, "unreadable cache reads as absent");
            assert!(
                body.contains("usd_pricing_cache_unreadable"),
                "capture must carry the unreadable event:\n{body}"
            );
            assert!(
                body.contains(&path.display().to_string()),
                "capture must name the cache file:\n{body}"
            );
        }
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .expect("restore cache file mode");
        std::fs::remove_file(&path).expect("remove cache file");
    }

    // Directory in place of the cache file: the read fails
    // (EISDIR) for every user, root included — the portable
    // unreadable subcase.
    std::fs::create_dir(&path).expect("plant cache-path directory");
    assert!(
        std::fs::read_to_string(&path).is_err(),
        "directory cache path must not read as a file"
    );
    let (loaded, body) = capture_load(dir.path());
    assert_eq!(loaded, None, "unreadable cache reads as absent");
    assert!(
        body.contains("usd_pricing_cache_unreadable"),
        "capture must carry the unreadable event:\n{body}"
    );
    assert!(
        body.contains(&path.display().to_string()),
        "capture must name the cache path:\n{body}"
    );
}

#[test]
fn pre_versioning_cache_loads_with_version_zero() {
    // Files written before schema_version was added carry no schema_version: they
    // decode as version 0 with every entry salvaged.
    let dir = tempfile::tempdir().expect("tempdir");
    let body = serde_json::json!({
        "fetched_at_unix": 1_700_000_000_i64,
        "models": {
            "m": {"input_nano": 1, "cache_read_nano": 2, "output_nano": 3}
        }
    })
    .to_string();
    std::fs::write(pricing_cache_path(dir.path()), body).expect("write");
    let loaded = load_pricing_cache(dir.path()).expect("pre-versioning cache loads");
    assert_eq!(loaded.schema_version, 0);
    assert_eq!(loaded.fetched_at_unix, 1_700_000_000);
    assert_eq!(loaded.models.get("m"), Some(&card(1, 2, 3)));
}

#[test]
fn cache_decode_salvages_good_entries_past_bad_ones() {
    // Unknown card fields are tolerated on the cache
    // path, and one malformed entry never discards the rest.
    let dir = tempfile::tempdir().expect("tempdir");
    let body = serde_json::json!({
        "schema_version": PRICING_CACHE_SCHEMA_VERSION,
        "fetched_at_unix": 1_700_000_000_i64,
        "models": {
            "good": {"input_nano": 1, "cache_read_nano": 2, "output_nano": 3,
                     "some_future_field": true},
            "bad-missing-output": {"input_nano": 1, "cache_read_nano": 2},
            "bad-leg-type": {"input_nano": "x", "cache_read_nano": 2, "output_nano": 3},
            "also-good": {"input_nano": 4, "cache_read_nano": 5, "output_nano": 6,
                          "cache_write_nano": 7}
        }
    })
    .to_string();
    std::fs::write(pricing_cache_path(dir.path()), body).expect("write");
    let loaded = load_pricing_cache(dir.path()).expect("salvage loads");
    assert_eq!(loaded.models.len(), 2, "only the two good entries survive");
    assert_eq!(loaded.models.get("good"), Some(&card(1, 2, 3)));
    let also = loaded.models.get("also-good").expect("second good entry");
    assert_eq!(also.cache_write_nano, Some(7));
}

#[test]
fn cache_decode_long_context_tier_semantics() {
    // Tier decode tolerates unknown fields, but a present
    // malformed tier skips the whole entry: base-leg fallback
    // would under-count long-context spend against the
    // ceiling. Explicit `null` tiers and legs read as unset,
    // matching how `store_pricing_cache` writes them.
    let dir = tempfile::tempdir().expect("tempdir");
    let body = serde_json::json!({
        "schema_version": PRICING_CACHE_SCHEMA_VERSION,
        "fetched_at_unix": 1_700_000_000_i64,
        "models": {
            "tier-unknown-field": {
                "input_nano": 1, "cache_read_nano": 2, "output_nano": 3,
                "long_context": {"threshold_tokens": 1000, "input_nano": 10,
                                 "cache_write_nano": null, "future_leg": true}
            },
            "tier-missing-threshold": {
                "input_nano": 1, "cache_read_nano": 2, "output_nano": 3,
                "long_context": {"input_nano": 10}
            },
            "tier-bad-leg-type": {
                "input_nano": 1, "cache_read_nano": 2, "output_nano": 3,
                "long_context": {"threshold_tokens": 1000, "input_nano": "x"}
            },
            "tier-null": {
                "input_nano": 4, "cache_read_nano": 5, "output_nano": 6,
                "long_context": null
            }
        }
    })
    .to_string();
    std::fs::write(pricing_cache_path(dir.path()), body).expect("write");
    let loaded = load_pricing_cache(dir.path()).expect("tier cache loads");
    assert_eq!(
        loaded.models.len(),
        2,
        "only the valid-tier entries survive"
    );
    let tiered = loaded
        .models
        .get("tier-unknown-field")
        .expect("unknown tier field tolerated");
    assert_eq!(
        tiered.long_context,
        Some(UsdLongContextRates {
            threshold_tokens: 1000,
            input_nano: Some(10),
            ..Default::default()
        })
    );
    let plain = loaded.models.get("tier-null").expect("null tier kept");
    assert_eq!(plain.long_context, None);
}

#[test]
fn future_schema_version_is_refused() {
    // A future version's leg meanings are unknown to this
    // binary; salvaging them would feed ceiling enforcement
    // unchecked rates, so the file reads as absent.
    let dir = tempfile::tempdir().expect("tempdir");
    let body = serde_json::json!({
        "schema_version": 999,
        "fetched_at_unix": 1_700_000_000_i64,
        "models": {
            "m": {"input_nano": 1, "cache_read_nano": 2, "output_nano": 3}
        }
    })
    .to_string();
    std::fs::write(pricing_cache_path(dir.path()), body).expect("write");
    assert_eq!(load_pricing_cache(dir.path()), None);
}

#[test]
fn stored_cache_carries_current_schema_version() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cache = CachedPricing::new(
        1_700_000_000,
        BTreeMap::from([("m".to_string(), card(1, 2, 3))]),
    );
    store_pricing_cache(dir.path(), &cache).expect("store");
    let text = std::fs::read_to_string(pricing_cache_path(dir.path())).expect("read back");
    let raw: serde_json::Value = serde_json::from_str(&text).expect("json");
    assert_eq!(
        raw.get("schema_version").and_then(|v| v.as_u64()),
        Some(u64::from(PRICING_CACHE_SCHEMA_VERSION))
    );
    assert_eq!(load_pricing_cache(dir.path()), Some(cache));
}

// ---------- load-time resolution ----------

fn load_with_cache(
    review_yaml: &str,
    finder: Option<&str>,
    verifier: Option<&str>,
    cache: Option<&CachedPricing>,
) -> Result<Config, caduceus::infra::error::CaduceusError> {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_dir = dir.path().join("state");
    std::fs::create_dir_all(&state_dir).expect("state dir");
    if let Some(cache) = cache {
        store_pricing_cache(&state_dir, cache).expect("seed cache");
    }
    // Leak the tempdir: Config owns paths into it and the load
    // reads the cache synchronously; tests are short-lived.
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

fn fresh_cache(models: BTreeMap<String, UsdRates>) -> CachedPricing {
    CachedPricing {
        schema_version: PRICING_CACHE_SCHEMA_VERSION,
        fetched_at_unix: chrono::Utc::now().timestamp(),
        models,
    }
}

#[test]
fn override_beats_fetched_and_fetched_fills_gap() {
    let cache = fresh_cache(BTreeMap::from([
        // Override must win for the finder (config $0.30 = 300_000_000 nano).
        ("finder-model".to_string(), card(999, 1, 1)),
        ("verifier-model".to_string(), card(111, 2, 222)),
    ]));
    let cfg = load_with_cache(
        "  usd_ceiling: 1.50\n  usd_rates:\n    \
         finder-model: { input: \"0.30\", cache_read: \"0.006\", output: \"1.20\" }\n",
        Some("finder-model"),
        Some("verifier-model"),
        Some(&cache),
    )
    .expect("ceiling resolves from mixed sources");
    let rates = review_usd_rates(&cfg).expect("rates");
    assert_eq!(
        rates["finder-model"].input_nano, 300_000_000,
        "override wins"
    );
    assert_eq!(
        rates["verifier-model"],
        card(111, 2, 222),
        "fetch fills gap"
    );
    let ar = cfg.review().expect("block");
    assert_eq!(
        ar.usd_rate_sources.get("finder-model"),
        Some(&UsdRateSource::Override)
    );
    assert_eq!(
        ar.usd_rate_sources.get("verifier-model"),
        Some(&UsdRateSource::Fetched {
            fetched_at_unix: cache.fetched_at_unix
        })
    );
}

#[test]
fn stale_cache_still_resolves_with_ceiling() {
    let stale_at = chrono::Utc::now().timestamp() - 10 * 86_400;
    let cache = CachedPricing {
        schema_version: PRICING_CACHE_SCHEMA_VERSION,
        fetched_at_unix: stale_at,
        models: BTreeMap::from([
            ("finder-model".to_string(), card(1, 2, 3)),
            ("verifier-model".to_string(), card(4, 5, 6)),
        ]),
    };
    let cfg = load_with_cache(
        "  usd_ceiling: 1.50\n",
        Some("finder-model"),
        Some("verifier-model"),
        Some(&cache),
    )
    .expect("stale cache binds under a ceiling");
    let ar = cfg.review().expect("block");
    assert_eq!(
        ar.usd_rate_sources.get("finder-model"),
        Some(&UsdRateSource::Stale {
            fetched_at_unix: stale_at
        })
    );
}

#[test]
fn ceiling_unresolvable_refuses_naming_the_model() {
    let err = load_with_cache(
        "  usd_ceiling: 1.50\n",
        Some("unpriced-finder"),
        Some("unpriced-verifier"),
        None,
    )
    .expect_err("ceiling with no resolvable rate must refuse at load");
    let msg = format!("{err}");
    assert!(
        msg.contains("no entry for llm.model (finder) 'unpriced-finder'"),
        "refusal names the model, got: {msg}"
    );
    assert!(
        msg.contains("gateway pricing cache"),
        "names the sources, got: {msg}"
    );
    // Both stage labels named, with explicit remedies.
    assert!(
        msg.contains("no entry for llm.verifier_model (verifier, resolved) 'unpriced-verifier'"),
        "verifier refusal also named, got: {msg}"
    );
    assert!(
        msg.contains("add a review.usd_rates override entry for 'unpriced-finder'"),
        "remedy: override entry, got: {msg}"
    );
    assert!(
        msg.contains("unset usd_ceiling"),
        "remedy: unset ceiling, got: {msg}"
    );
    assert!(
        msg.contains("restore gateway pricing fetch"),
        "remedy: restore fetch, got: {msg}"
    );
}

#[test]
fn ceiling_unset_unresolvable_fails_open() {
    // enabled: false — enabled+OCI defaults would trip the
    // unrelated TrustedHost containment validation; the
    // fail-open assertions below are about ceiling-gated
    // rate coverage, not the enabled flag.
    let cfg = load_with_cache(
        "  draft_pull_requests: false\n",
        Some("unpriced-finder"),
        None,
        None,
    )
    .expect("ceiling unset fails open");
    let ar = cfg.review().expect("block");
    assert!(!ar.usd_rates.contains_key("unpriced-finder"));
    assert!(!ar.usd_rate_sources.contains_key("unpriced-finder"));
}

// ---------- doctor rows ----------

#[test]
fn doctor_pricing_rows_render_sources() {
    let cache = fresh_cache(BTreeMap::from([(
        "verifier-model".to_string(),
        tiered_card(111),
    )]));
    let cfg = load_with_cache(
        "  usd_ceiling: 1.50\n  usd_rates:\n    \
         finder-model: { input: \"0.30\", cache_read: \"0.006\", output: \"1.20\" }\n",
        Some("finder-model"),
        Some("verifier-model"),
        Some(&cache),
    )
    .expect("loads");
    let report = caduceus::readiness::usd_pricing_report(&cfg).expect("row present");
    assert_eq!(report.models.len(), 2);
    assert_eq!(report.models[0].source, "override");
    assert_eq!(report.models[0].model.as_deref(), Some("finder-model"));
    assert!(
        report.models[1].source.starts_with("fetched ("),
        "verifier row: {}",
        report.models[1].source
    );
    assert!(
        report.models[1].source.contains("; tiers >200000"),
        "tier thresholds ride the source label: {}",
        report.models[1].source
    );
    assert!(
        !report.models[0].source.contains("tiers"),
        "tierless override row carries no tiers suffix: {}",
        report.models[0].source
    );
    // No review block → no pricing section at all.
    let bare = Config::test_defaults(Path::new("/nonexistent-pricing-root"));
    assert!(caduceus::readiness::usd_pricing_report(&bare).is_none());
}

// ---------- doctor rows: stale / unresolved / rendered ----------

fn load_doctor824_cfg(
    review_yaml: &str,
    finder: Option<&str>,
    verifier: Option<&str>,
    cache: Option<&CachedPricing>,
    base_url: &str,
) -> Result<(tempfile::TempDir, Config), caduceus::infra::error::CaduceusError> {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_dir = dir.path().join("state");
    std::fs::create_dir_all(&state_dir).expect("state dir");
    if let Some(cache) = cache {
        store_pricing_cache(&state_dir, cache).expect("seed cache");
    }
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
        caduceus_llm_base_url: Some(base_url.to_string()),
        caduceus_llm_model: finder.map(str::to_string),
        caduceus_llm_model_verifier: verifier.map(str::to_string),
        ..Default::default()
    };
    // The caller keeps the TempDir alive for the test's scope:
    // Config points into it and doctor reads the seeded cache
    // from it; dropping it at scope end cleans up (no leak).
    Ok((dir, Config::load_from_captured(&path, &env)?))
}

#[tokio::test]
async fn doctor_pricing_rows_stale_and_unresolved() {
    // Wiremock gateway: even where a load could theoretically
    // reach the startup-fetch leg, it can only ever hit this
    // (zero spend, absolute).
    let gateway = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": []})))
        .mount(&gateway)
        .await;

    // Stale: 25h-old cache still binds → stale rows, exact models.
    let stale_at = chrono::Utc::now().timestamp() - 25 * 3600;
    let stale = CachedPricing {
        schema_version: PRICING_CACHE_SCHEMA_VERSION,
        fetched_at_unix: stale_at,
        models: BTreeMap::from([
            ("finder-model".to_string(), card(1, 2, 3)),
            ("verifier-model".to_string(), card(4, 5, 6)),
        ]),
    };
    let (_dir, cfg) = load_doctor824_cfg(
        "  usd_ceiling: 1.50\n",
        Some("finder-model"),
        Some("verifier-model"),
        Some(&stale),
        &gateway.uri(),
    )
    .expect("stale load");
    let report = caduceus::readiness::usd_pricing_report(&cfg).expect("row present");
    assert_eq!(report.models.len(), 2);
    for (row, model) in report.models.iter().zip(["finder-model", "verifier-model"]) {
        assert_eq!(row.model.as_deref(), Some(model));
        assert!(
            row.source.starts_with("stale (") && row.source.ends_with(" ago)"),
            "stale row shape: {}",
            row.source
        );
        assert!(
            row.source.contains("1d"),
            "25h cache renders a 1d age: {}",
            row.source
        );
    }

    // Unresolved: ceiling unset (fail-open load), no cache, no
    // override → unresolved rows naming the exact stage models.
    // Verifier env unset falls back to the finder model, so
    // both rows name ghost-finder.
    let (_dir, cfg) = load_doctor824_cfg(
        "  draft_pull_requests: false\n",
        Some("ghost-finder"),
        None,
        None,
        &gateway.uri(),
    )
    .expect("fail-open load");
    let report = caduceus::readiness::usd_pricing_report(&cfg).expect("row present");
    assert_eq!(report.models.len(), 2);
    for row in &report.models {
        assert_eq!(row.model.as_deref(), Some("ghost-finder"));
        assert_eq!(row.source, "unresolved");
    }

    // Not configured: stage models cleared post-load (pure
    // report function) → not-configured rows, no model ids.
    let (_dir, mut bare) = load_doctor824_cfg(
        "  draft_pull_requests: false\n",
        Some("ghost-finder"),
        None,
        None,
        &gateway.uri(),
    )
    .expect("fail-open load");
    bare.llm.model = None;
    bare.llm.verifier_model = None;
    let report = caduceus::readiness::usd_pricing_report(&bare).expect("row present");
    assert_eq!(report.models.len(), 2);
    for row in &report.models {
        assert_eq!(row.model, None);
        assert_eq!(row.source, "not configured");
    }
}

#[tokio::test]
async fn doctor_rendered_pricing_lines() {
    let gateway = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": []})))
        .mount(&gateway)
        .await;

    // Unresolved fail-open doctor view: exact rendered line
    // naming the model.
    let (_dir, cfg) = load_doctor824_cfg(
        "  draft_pull_requests: false\n",
        Some("ghost-finder"),
        None,
        None,
        &gateway.uri(),
    )
    .expect("fail-open load");
    let mut report = caduceus::readiness::assemble_report(Vec::new());
    report.usd_pricing = caduceus::readiness::usd_pricing_report(&cfg);
    let rendered = caduceus::readiness::render_human(&report);
    assert!(
        rendered.contains("usd pricing llm.model (finder) 'ghost-finder': unresolved"),
        "unresolved rendered line:\n{rendered}"
    );
    assert!(
        rendered.contains(
            "usd pricing llm.verifier_model (verifier, resolved) 'ghost-finder': unresolved"
        ),
        "verifier fallback rendered line:\n{rendered}"
    );

    // Stale rendered line names the exact model + stale age.
    let stale_at = chrono::Utc::now().timestamp() - 25 * 3600;
    let stale = CachedPricing {
        schema_version: PRICING_CACHE_SCHEMA_VERSION,
        fetched_at_unix: stale_at,
        models: BTreeMap::from([("finder-model".to_string(), card(1, 2, 3))]),
    };
    let (_dir, cfg) = load_doctor824_cfg(
        "  usd_ceiling: 1.50\n",
        Some("finder-model"),
        Some("finder-model"),
        Some(&stale),
        &gateway.uri(),
    )
    .expect("stale load");
    let mut report = caduceus::readiness::assemble_report(Vec::new());
    report.usd_pricing = caduceus::readiness::usd_pricing_report(&cfg);
    let rendered = caduceus::readiness::render_human(&report);
    assert!(
        rendered.contains("usd pricing llm.model (finder) 'finder-model': stale ("),
        "stale rendered line:\n{rendered}"
    );
}

// ---------- lazy tick refresh ----------

#[tokio::test]
#[serial_test::serial]
async fn tick_refresh_fetches_stale_cache_and_keeps_it_on_failure() {
    reset_refresh_throttle_for_tests();
    let dir = tempfile::tempdir().expect("tempdir");
    let state_dir = dir.path().join("state");
    std::fs::create_dir_all(&state_dir).expect("state dir");
    // Stale cache from 10 days ago binds until refreshed.
    let stale = CachedPricing {
        schema_version: PRICING_CACHE_SCHEMA_VERSION,
        fetched_at_unix: chrono::Utc::now().timestamp() - 10 * 86_400,
        models: BTreeMap::from([("finder-model".to_string(), card(1, 1, 1))]),
    };
    store_pricing_cache(&state_dir, &stale).expect("seed stale");

    let mut cfg = {
        let path = dir.path().join("config.yaml");
        let body = format!(
            "state_dir: \"{}\"\n\
             sandbox:\n  image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n\
             review:\n  usd_ceiling: 1.50\n  usd_rates:\n    \
             finder-model: {{ input: \"0.30\", cache_read: \"0.006\", output: \"1.20\" }}\n",
            state_dir.display()
        );
        std::fs::write(&path, body).expect("write config");
        let env = RawEnv {
            caduceus_llm_model: Some("finder-model".to_string()),
            ..Default::default()
        };
        Config::load_from_captured(&path, &env).expect("load")
    };

    // Failure leg: gateway 500 → stale cache untouched.
    let failing = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&failing)
        .await;
    cfg.llm.base_url = Some(failing.uri());
    cfg.llm.api_key = Some("test-key".to_string());
    maybe_refresh_pricing_cache(&mut cfg).await;
    assert_eq!(
        load_pricing_cache(&state_dir),
        Some(stale.clone()),
        "failed refresh keeps the stale cache"
    );

    // Success leg (throttle cleared): stale cache is refetched.
    reset_refresh_throttle_for_tests();
    let ok_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [entry("finder-model", "400000000", "7000000", "1300000000")]
        })))
        .mount(&ok_server)
        .await;
    cfg.llm.base_url = Some(ok_server.uri());
    maybe_refresh_pricing_cache(&mut cfg).await;
    let refreshed = load_pricing_cache(&state_dir).expect("cache after refresh");
    assert!(refreshed.is_fresh(chrono::Utc::now().timestamp()));
    assert_eq!(
        refreshed.models.get("finder-model"),
        Some(&card(400_000_000, 7_000_000, 1_300_000_000))
    );
    // Apply leg: the in-memory map keeps the finder OVERRIDE
    // (pinned by source) even though the cache now holds a
    // fetched card for the same model.
    assert_eq!(
        review_usd_rates(&cfg).and_then(|rates| rates.get("finder-model")),
        Some(&card(300_000_000, 6_000_000, 1_200_000_000))
    );

    // Fresh cache → second call performs no fetch.
    let before = ok_server.received_requests().await.expect("requests").len();
    maybe_refresh_pricing_cache(&mut cfg).await;
    let after = ok_server.received_requests().await.expect("requests").len();
    assert_eq!(before, after, "fresh cache must not refetch");
}

#[tokio::test]
#[serial_test::serial]
async fn tick_refresh_applies_fetched_cards_to_in_memory_map() {
    reset_refresh_throttle_for_tests();
    let dir = tempfile::tempdir().expect("tempdir");
    let state_dir = dir.path().join("state");
    std::fs::create_dir_all(&state_dir).expect("state dir");
    // Stale cache binds at load (both stage models, junk rates).
    let stale = CachedPricing {
        schema_version: PRICING_CACHE_SCHEMA_VERSION,
        fetched_at_unix: chrono::Utc::now().timestamp() - 10 * 86_400,
        models: BTreeMap::from([
            ("finder-model".to_string(), card(1, 1, 1)),
            ("verifier-model".to_string(), card(2, 2, 2)),
        ]),
    };
    store_pricing_cache(&state_dir, &stale).expect("seed stale");
    let config_path = dir.path().join("config.yaml");
    let body = format!(
        "state_dir: \"{}\"\n\
         sandbox:\n  image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n\
         review:\n  usd_ceiling: 1.50\n",
        state_dir.display()
    );
    std::fs::write(&config_path, body).expect("write config");
    let env = RawEnv {
        caduceus_llm_model: Some("finder-model".to_string()),
        caduceus_llm_model_verifier: Some("verifier-model".to_string()),
        ..Default::default()
    };
    let mut cfg = Config::load_from_captured(&config_path, &env).expect("load");
    assert_eq!(
        review_usd_rates(&cfg).and_then(|rates| rates.get("finder-model")),
        Some(&card(1, 1, 1))
    );
    assert_eq!(
        cfg.review()
            .expect("ar")
            .usd_rate_sources
            .get("finder-model"),
        Some(&UsdRateSource::Stale {
            fetched_at_unix: stale.fetched_at_unix
        })
    );

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [
                entry("finder-model", "400000000", "7000000", "1300000000"),
                entry("verifier-model", "500000000", "8000000", "1400000000")
            ]
        })))
        .mount(&server)
        .await;
    cfg.llm.base_url = Some(server.uri());
    maybe_refresh_pricing_cache(&mut cfg).await;

    // The in-memory merged map — the exact map the host engine
    // governor reads and the OCI dispatch stamps onto the wire
    // (both via review_usd_rates) — now carries fetched cards.
    let rates = review_usd_rates(&cfg).expect("rates");
    assert_eq!(
        rates.get("finder-model"),
        Some(&card(400_000_000, 7_000_000, 1_300_000_000))
    );
    assert_eq!(
        rates.get("verifier-model"),
        Some(&card(500_000_000, 8_000_000, 1_400_000_000))
    );
    assert!(matches!(
        cfg.review()
            .expect("ar")
            .usd_rate_sources
            .get("finder-model"),
        Some(UsdRateSource::Fetched { .. })
    ));
}

#[tokio::test]
#[serial_test::serial]
async fn load_fetches_catalog_when_stage_model_unresolvable() {
    reset_refresh_throttle_for_tests();
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [
                entry("finder-model", "400000000", "7000000", "1300000000"),
                entry("verifier-model", "500000000", "8000000", "1400000000")
            ]
        })))
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().expect("tempdir");
    let state_dir = dir.path().join("state");
    std::fs::create_dir_all(&state_dir).expect("state dir");
    let path = dir.path().join("config.yaml");
    let body = format!(
        "state_dir: \"{}\"\n\
         sandbox:\n  image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n\
         review:\n  usd_ceiling: 1.50\n",
        state_dir.display()
    );
    std::fs::write(&path, body).expect("write config");
    // No usd_rates override and no cache file: without the
    // startup fetch this load fails closed naming the finder.
    // This is the cold-start leg (e.g. a model swap landing
    // before any tick could refresh).
    let env = RawEnv {
        caduceus_llm_base_url: Some(server.uri()),
        caduceus_llm_model: Some("finder-model".to_string()),
        caduceus_llm_model_verifier: Some("verifier-model".to_string()),
        ..Default::default()
    };
    let cfg = Config::load_from_captured(&path, &env).expect("load fetches at startup");
    let rates = review_usd_rates(&cfg).expect("rates");
    assert_eq!(
        rates.get("finder-model"),
        Some(&card(400_000_000, 7_000_000, 1_300_000_000))
    );
    assert_eq!(
        rates.get("verifier-model"),
        Some(&card(500_000_000, 8_000_000, 1_400_000_000))
    );
    assert!(matches!(
        cfg.review()
            .expect("ar")
            .usd_rate_sources
            .get("finder-model"),
        Some(UsdRateSource::Fetched { .. })
    ));
    let cache = load_pricing_cache(&state_dir).expect("startup fetch persisted cache");
    assert!(cache.is_fresh(chrono::Utc::now().timestamp()));
}

#[tokio::test]
#[serial_test::serial]
async fn tick_refresh_persist_failure_applies_fetched_and_throttles() {
    use std::os::unix::fs::PermissionsExt;

    reset_refresh_throttle_for_tests();
    let dir = tempfile::tempdir().expect("tempdir");
    let state_dir = dir.path().join("state");
    std::fs::create_dir_all(&state_dir).expect("state dir");
    let stale = CachedPricing {
        schema_version: PRICING_CACHE_SCHEMA_VERSION,
        fetched_at_unix: chrono::Utc::now().timestamp() - 10 * 86_400,
        models: BTreeMap::from([("finder-model".to_string(), card(1, 1, 1))]),
    };
    store_pricing_cache(&state_dir, &stale).expect("seed stale");
    let config_path = dir.path().join("config.yaml");
    let body = format!(
        "state_dir: \"{}\"\n\
         sandbox:\n  image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n\
         review:\n  usd_ceiling: 1.50\n",
        state_dir.display()
    );
    std::fs::write(&config_path, body).expect("write config");
    let env = RawEnv {
        caduceus_llm_model: Some("finder-model".to_string()),
        ..Default::default()
    };
    let mut cfg = Config::load_from_captured(&config_path, &env).expect("load");

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [entry("finder-model", "400000000", "7000000", "1300000000")]
        })))
        .mount(&server)
        .await;
    cfg.llm.base_url = Some(server.uri());

    // Unwritable state dir: the cache persist (temp + rename)
    // fails, but the fetched cards must still apply to this
    // tick's in-memory map (mirroring the startup-fetch leg),
    // and the failure must engage the throttle.
    std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o500))
        .expect("chmod read-only");
    maybe_refresh_pricing_cache(&mut cfg).await;
    std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700))
        .expect("chmod restore");

    assert_eq!(
        review_usd_rates(&cfg).and_then(|rates| rates.get("finder-model")),
        Some(&card(400_000_000, 7_000_000, 1_300_000_000)),
        "fetched cards apply even when persist fails"
    );
    assert_eq!(
        load_pricing_cache(&state_dir)
            .expect("cache file")
            .models
            .get("finder-model"),
        Some(&card(1, 1, 1)),
        "persist failure leaves the previous cache file intact"
    );

    // Throttled: an immediate second call issues no new request.
    let before = server.received_requests().await.expect("requests").len();
    maybe_refresh_pricing_cache(&mut cfg).await;
    let after = server.received_requests().await.expect("requests").len();
    assert_eq!(before, after, "store failure must engage the throttle");
}

#[tokio::test]
async fn fetch_refuses_unvalidated_base_urls_before_sending() {
    // B10 gateway policy parity with the chat client: the
    // pricing fetch must refuse before attaching the Bearer key.
    for bad in [
        "http://gateway.example",
        "https://user:pass@gateway.example",
        "https://gateway.example/chat/completions",
        "ftp://gateway.example",
    ] {
        let err = fetch_pricing_cards(bad, Some("test-key"), Duration::from_secs(2))
            .await
            .expect_err("unvalidated base URL must refuse");
        assert!(
            format!("{err}").contains("refusing unvalidated gateway base URL"),
            "refusal names the policy gate, got: {err}"
        );
    }
}

fn load_ceiling_only(
    base_url: Option<String>,
) -> Result<Config, caduceus::infra::error::CaduceusError> {
    let dir = tempfile::tempdir().expect("tempdir");
    let state_dir = dir.path().join("state");
    std::fs::create_dir_all(&state_dir).expect("state dir");
    // Leak the tempdir: the returned Config owns paths into it.
    let dir = Box::leak(Box::new(dir));
    let config_path = dir.path().join("config.yaml");
    let body = format!(
        "state_dir: \"{}\"\n\
         sandbox:\n  image: caduceus-worker@sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n\
         review:\n  usd_ceiling: 1.50\n",
        state_dir.display()
    );
    std::fs::write(&config_path, body).expect("write config");
    let env = RawEnv {
        caduceus_llm_base_url: base_url,
        caduceus_llm_model: Some("finder-model".to_string()),
        caduceus_llm_model_verifier: Some("verifier-model".to_string()),
        ..Default::default()
    };
    Config::load_from_captured(&config_path, &env)
}

#[tokio::test]
#[serial_test::serial]
async fn load_startup_fetch_failure_still_refuses_naming_the_model() {
    // 503 leg: fetch fails, load still refuses closed naming
    // the finder (never silently treats the error as resolved).
    reset_refresh_throttle_for_tests();
    let failing = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&failing)
        .await;
    let err = load_ceiling_only(Some(failing.uri()))
        .expect_err("failed startup fetch must refuse at load");
    assert!(
        format!("{err}").contains("no entry for llm.model (finder) 'finder-model'"),
        "refusal names the model, got: {err}"
    );

    // Empty-catalog leg: a 200 pricing no models likewise refuses.
    reset_refresh_throttle_for_tests();
    let empty = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"data": []})))
        .mount(&empty)
        .await;
    let err = load_ceiling_only(Some(empty.uri())).expect_err("empty catalog must refuse at load");
    assert!(
        format!("{err}").contains("no entry for llm.model (finder) 'finder-model'"),
        "refusal names the model, got: {err}"
    );
}

#[tokio::test]
#[serial_test::serial]
async fn tick_refresh_without_ceiling_never_fetches() {
    reset_refresh_throttle_for_tests();
    let mut cfg = load_with_cache(
        "  draft_pull_requests: false\n",
        Some("finder-model"),
        None,
        None,
    )
    .expect("ceiling-unset load");
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    cfg.llm.base_url = Some(server.uri());
    maybe_refresh_pricing_cache(&mut cfg).await;
    assert_eq!(
        server.received_requests().await.expect("requests").len(),
        0,
        "no USD ceiling → tick refresh must not fetch"
    );
}

// ---------- OpenRouter-shaped entries + override tiers ----------
//
// Publisher contract (docs/guides/overview/models): pricing
// values are USD-per-token decimal strings; `"0"` is free,
// `"-1"` prompt/completion means no fixed price (routers);
// an `overrides[]` entry with `min_prompt_tokens` applies
// when total prompt tokens are STRICTLY greater than the
// threshold, only the highest applicable entry applies, and
// absent price keys inherit the base price. Consumers skip
// entries carrying condition fields they do not recognize.

fn or_entry(id: &str, pricing: serde_json::Value) -> serde_json::Value {
    serde_json::json!({"id": id, "pricing": pricing})
}

fn or_pricing() -> serde_json::Value {
    serde_json::json!({
        "prompt": "0.0000025",
        "completion": "0.00001",
        "input_cache_read": "0.00000025",
        "input_cache_write": "0.000003125",
        "internal_reasoning": "0.000005",
    })
}

#[test]
fn openrouter_full_card_with_overrides_parses() {
    // Overrides listed out of order on purpose: tiers come
    // back sorted ascending by threshold.
    let mut pricing = or_pricing();
    pricing["overrides"] = serde_json::json!([
        {
            "min_prompt_tokens": 1000000,
            "prompt": "0.00001",
            "input_cache_read": "0.000001",
        },
        {
            "min_prompt_tokens": 200000,
            "prompt": "0.000005",
            "completion": "0.00002",
        },
    ]);
    let payload = serde_json::json!({"data": [or_entry("or-model", pricing)]});
    let cards = parse_pricing_cards(&payload);
    let card = cards.get("or-model").expect("OR entry parses");
    assert_eq!(card.input_nano, 2_500_000_000);
    assert_eq!(card.output_nano, 10_000_000_000);
    assert_eq!(card.cache_read_nano, 250_000_000);
    assert_eq!(card.cache_write_nano, Some(3_125_000_000));
    assert_eq!(card.reasoning_nano, Some(5_000_000_000));
    assert_eq!(card.long_context, None);
    assert_eq!(
        card.context_tiers,
        vec![
            UsdContextTier {
                threshold_tokens: 200_000,
                input_nano: Some(5_000_000_000),
                cache_read_nano: None,
                cache_write_nano: None,
                output_nano: Some(20_000_000_000),
                reasoning_nano: None,
            },
            UsdContextTier {
                threshold_tokens: 1_000_000,
                input_nano: Some(10_000_000_000),
                cache_read_nano: Some(1_000_000_000),
                cache_write_nano: None,
                output_nano: None,
                reasoning_nano: None,
            },
        ]
    );
}

fn prompt_usage(prompt_tokens: u64) -> TokenUsage {
    TokenUsage {
        prompt_tokens: Some(prompt_tokens),
        completion_tokens: Some(10_000),
        total_tokens: Some(prompt_tokens + 10_000),
        input_uncached: Some(prompt_tokens),
        cache_read: Some(0),
        cache_write: Some(0),
        output_visible: Some(10_000),
        reasoning: Some(0),
        reported_charged_micro_usd: None,
        upstream_micro_usd: None,
        is_byok: None,
        legs_complete: true,
        ..Default::default()
    }
}

#[test]
fn tier_selection_is_strictly_greater_than_threshold() {
    let card = UsdRates {
        input_nano: 1_000_000_000,
        cache_read_nano: 100_000_000,
        cache_write_nano: None,
        output_nano: 2_000_000_000,
        reasoning_nano: None,
        long_context: None,
        context_tiers: vec![
            UsdContextTier {
                threshold_tokens: 200_000,
                input_nano: Some(2_000_000_000),
                cache_read_nano: None,
                cache_write_nano: None,
                output_nano: None,
                reasoning_nano: None,
            },
            UsdContextTier {
                threshold_tokens: 1_000_000,
                input_nano: Some(5_000_000_000),
                cache_read_nano: None,
                cache_write_nano: None,
                output_nano: Some(9_000_000_000),
                reasoning_nano: None,
            },
        ],
    };
    // Exactly at the threshold: base card (strictly greater).
    // 200_000×1e9 + 10_000×2e9 = 2.2e14 nano → 220_000 µUSD.
    let (micro, source, complete) = judge_response(Some(&prompt_usage(200_000)), Some(&card));
    assert_eq!(micro, 220_000);
    assert_eq!(source, CostSource::Computed);
    assert!(complete);
    // One token past: tier 1 input rate, output inherits base.
    // 200_001×2e9 + 10_000×2e9 = 4.20002e14 nano → 420_002 µUSD.
    let (micro, _, _) = judge_response(Some(&prompt_usage(200_001)), Some(&card));
    assert_eq!(micro, 420_002);
    // Exactly at the second threshold: tier 1 still applies.
    // 1_000_000×2e9 + 10_000×2e9 = 2.02e15 nano → 2_020_000 µUSD.
    let (micro, _, _) = judge_response(Some(&prompt_usage(1_000_000)), Some(&card));
    assert_eq!(micro, 2_020_000);
    // Past it: tier 2 wins outright (highest applicable), its
    // output leg included.
    // 1_000_001×5e9 + 10_000×9e9 = 5.090005e15 nano → 5_090_005 µUSD.
    let (micro, _, _) = judge_response(Some(&prompt_usage(1_000_001)), Some(&card));
    assert_eq!(micro, 5_090_005);
}

#[test]
fn openrouter_skip_rules_minus_one_missing_exponent() {
    let payload = serde_json::json!({"data": [
        or_entry("router", serde_json::json!({
            "prompt": "-1", "completion": "0.00001", "input_cache_read": "0.00000025",
        })),
        or_entry("exponent", serde_json::json!({
            "prompt": "1e-6", "completion": "0.00001", "input_cache_read": "0.00000025",
        })),
        or_entry("sixteen-dp", serde_json::json!({
            "prompt": "0.0000000000000001", "completion": "0.00001",
            "input_cache_read": "0.00000025",
        })),
        or_entry("leading-dot", serde_json::json!({
            "prompt": ".5", "completion": "0.00001", "input_cache_read": "0.00000025",
        })),
        or_entry("trailing-dot", serde_json::json!({
            "prompt": "5.", "completion": "0.00001", "input_cache_read": "0.00000025",
        })),
        or_entry("signed", serde_json::json!({
            "prompt": "+0.000001", "completion": "0.00001",
            "input_cache_read": "0.00000025",
        })),
        or_entry("missing-cache-read", serde_json::json!({
            "prompt": "0.0000025", "completion": "0.00001",
        })),
        or_entry("minimal", serde_json::json!({
            "prompt": "0.0000025", "completion": "0.00001",
            "input_cache_read": "0.00000025", "internal_reasoning": "-1",
        })),
        or_entry("free", serde_json::json!({
            "prompt": "0", "completion": "0", "input_cache_read": "0",
        })),
    ]});
    let cards = parse_pricing_cards(&payload);
    let minimal = cards.get("minimal").expect("optional legs may be absent");
    assert_eq!(minimal.cache_write_nano, None);
    assert_eq!(
        minimal.reasoning_nano, None,
        "'-1' optional leg reads unset"
    );
    assert!(minimal.context_tiers.is_empty());
    // Explicit zero is priced-free — the only free.
    assert_eq!(
        cards.get("free").map(|c| c.input_nano),
        Some(0),
        "explicit zero legs are priced-free"
    );
    assert_eq!(cards.len(), 2, "only minimal + free survive: {cards:?}");
}

#[test]
fn openrouter_override_skip_rules() {
    let mut pricing = or_pricing();
    pricing["overrides"] = serde_json::json!([
        // Distinct thresholds per skip sub-case, so threshold
        // dedupe can never mask a wrongly-applied entry.
        {"min_prompt_tokens": 150000, "utc_start": 1630, "prompt": "0.000005"},
        {"min_prompt_tokens": 250000, "some_future_condition": true, "prompt": "0.000005"},
        {"min_prompt_tokens": 300000, "prompt": "garbage"},
        {"min_prompt_tokens": 400000, "prompt": "-1", "completion": "0.00002"},
        {"min_prompt_tokens": 500000, "request": "0.001"},
        {"min_prompt_tokens": 600000, "prompt": "0.000006"},
        {"min_prompt_tokens": 600000, "prompt": "0.000007"},
        {"prompt": "0.000009"},
        {"min_prompt_tokens": 200000.9, "completion": "0.00003"},
    ]);
    let payload = serde_json::json!({"data": [or_entry("or-model", pricing)]});
    let cards = parse_pricing_cards(&payload);
    let card = cards.get("or-model").expect("base card survives bad tiers");
    assert_eq!(
        card.context_tiers,
        vec![
            // Fractional threshold floors (strict semantics stay exact).
            UsdContextTier {
                threshold_tokens: 200_000,
                input_nano: None,
                cache_read_nano: None,
                cache_write_nano: None,
                output_nano: Some(30_000_000_000),
                reasoning_nano: None,
            },
            // "-1" leg inherits base; the entry still applies.
            UsdContextTier {
                threshold_tokens: 400_000,
                input_nano: None,
                cache_read_nano: None,
                cache_write_nano: None,
                output_nano: Some(20_000_000_000),
                reasoning_nano: None,
            },
            // Duplicate threshold: last entry wins.
            UsdContextTier {
                threshold_tokens: 600_000,
                input_nano: Some(7_000_000_000),
                cache_read_nano: None,
                cache_write_nano: None,
                output_nano: None,
                reasoning_nano: None,
            },
        ]
    );
}

fn tiered_card(input_nano: u64) -> UsdRates {
    UsdRates {
        input_nano,
        cache_read_nano: 2,
        cache_write_nano: None,
        output_nano: 3,
        reasoning_nano: None,
        long_context: None,
        context_tiers: vec![UsdContextTier {
            threshold_tokens: 200_000,
            input_nano: Some(input_nano * 2),
            cache_read_nano: None,
            cache_write_nano: None,
            output_nano: None,
            reasoning_nano: None,
        }],
    }
}

#[test]
fn tiers_follow_override_fresh_stale_precedence() {
    let tiered_finder = tiered_card(999);
    let tiered_verifier = tiered_card(111);
    // Fresh: config override still pins the finder; the
    // tiered fetched card fills the verifier gap intact.
    let cache = fresh_cache(BTreeMap::from([
        ("finder-model".to_string(), tiered_finder.clone()),
        ("verifier-model".to_string(), tiered_verifier.clone()),
    ]));
    let cfg = load_with_cache(
        "  usd_ceiling: 1.50\n  usd_rates:\n    \
         finder-model: { input: \"0.30\", cache_read: \"0.006\", output: \"1.20\" }\n",
        Some("finder-model"),
        Some("verifier-model"),
        Some(&cache),
    )
    .expect("ceiling resolves from mixed sources");
    let rates = review_usd_rates(&cfg).expect("rates");
    assert_eq!(
        rates["finder-model"],
        card(300_000_000, 6_000_000, 1_200_000_000)
    );
    assert_eq!(rates["verifier-model"], tiered_verifier);
    // Stale still binds — tiers included.
    let stale_at = chrono::Utc::now().timestamp() - 10 * 86_400;
    let stale = CachedPricing {
        schema_version: PRICING_CACHE_SCHEMA_VERSION,
        fetched_at_unix: stale_at,
        models: BTreeMap::from([("verifier-model".to_string(), tiered_verifier.clone())]),
    };
    let cfg = load_with_cache(
        "  usd_ceiling: 1.50\n",
        Some("verifier-model"),
        Some("verifier-model"),
        Some(&stale),
    )
    .expect("stale tiered cache binds");
    let rates = review_usd_rates(&cfg).expect("rates");
    assert_eq!(rates["verifier-model"], tiered_verifier);
    let ar = cfg.review().expect("block");
    assert_eq!(
        ar.usd_rate_sources.get("verifier-model"),
        Some(&UsdRateSource::Stale {
            fetched_at_unix: stale_at
        })
    );
}

#[test]
fn tiered_cache_roundtrip_and_legacy_decode() {
    let cache = fresh_cache(BTreeMap::from([
        ("tiered".to_string(), tiered_card(42)),
        ("plain".to_string(), card(1, 2, 3)),
    ]));
    let serialized = serde_json::to_string(&cache).expect("serialize");
    let decoded: CachedPricing = serde_json::from_str(&serialized).expect("decode");
    assert_eq!(decoded, cache);
    assert!(
        !serde_json::to_string(&card(1, 2, 3))
            .expect("serialize")
            .contains("context_tiers"),
        "tierless cards serialize without the tiers field"
    );
    // A pre-tier cache file (no context_tiers anywhere) still
    // decodes, with empty tiers.
    let legacy: CachedPricing = serde_json::from_str(concat!(
        "{\"fetched_at_unix\":1,\"models\":{\"m\":",
        "{\"input_nano\":1,\"cache_read_nano\":2,\"output_nano\":3}}}"
    ))
    .expect("legacy cache decodes");
    assert!(legacy.models["m"].context_tiers.is_empty());
}

#[test]
fn tiers_win_over_handwritten_long_context_when_both_present() {
    // A card never carries both from one source (fetched
    // cards set tiers, hand-written cards set long_context),
    // but if one ever did, tiers take precedence outright:
    // the inclusive long_context tier is not consulted.
    let card = UsdRates {
        input_nano: 1_000_000_000,
        cache_read_nano: 100_000_000,
        cache_write_nano: None,
        output_nano: 2_000_000_000,
        reasoning_nano: None,
        long_context: Some(UsdLongContextRates {
            threshold_tokens: 100_000,
            input_nano: Some(3_000_000_000),
            cache_read_nano: None,
            cache_write_nano: None,
            output_nano: None,
            reasoning_nano: None,
        }),
        context_tiers: vec![UsdContextTier {
            threshold_tokens: 200_000,
            input_nano: Some(2_000_000_000),
            cache_read_nano: None,
            cache_write_nano: None,
            output_nano: None,
            reasoning_nano: None,
        }],
    };
    // 150_000 ≥ long_context threshold (100k) but ≤ tier
    // threshold (200k): the BASE card prices it — at
    // long_context rates this would be 470_000 µUSD.
    // 150_000×1e9 + 10_000×2e9 = 1.7e14 nano → 170_000 µUSD.
    let (micro, _, _) = judge_response(Some(&prompt_usage(150_000)), Some(&card));
    assert_eq!(micro, 170_000);
    // Past the tier threshold the tier prices it.
    // 200_001×2e9 + 10_000×2e9 = 4.20002e14 nano → 420_002 µUSD.
    let (micro, _, _) = judge_response(Some(&prompt_usage(200_001)), Some(&card));
    assert_eq!(micro, 420_002);
}

#[test]
fn highest_tier_only_no_per_key_stacking_from_lower_tiers() {
    // Publisher semantics: only the highest applicable tier
    // applies; its unset legs inherit the BASE card — lower
    // tiers never fill gaps per-key.
    let card = UsdRates {
        input_nano: 1_000_000_000,
        cache_read_nano: 100_000_000,
        cache_write_nano: None,
        output_nano: 2_000_000_000,
        reasoning_nano: None,
        long_context: None,
        context_tiers: vec![
            UsdContextTier {
                threshold_tokens: 200_000,
                input_nano: Some(2_000_000_000),
                cache_read_nano: None,
                cache_write_nano: None,
                output_nano: Some(4_000_000_000),
                reasoning_nano: None,
            },
            UsdContextTier {
                threshold_tokens: 1_000_000,
                input_nano: Some(5_000_000_000),
                cache_read_nano: None,
                cache_write_nano: None,
                output_nano: None,
                reasoning_nano: None,
            },
        ],
    };
    // Past tier 2: input at tier 2 (5e9), output at BASE
    // (2e9) — tier 1's 4e9 output must not stack in.
    // 1_000_001×5e9 + 10_000×2e9 = 5.020005e15 nano
    // → 5_020_005 µUSD (per-key stacking would give 5_040_005).
    let (micro, _, _) = judge_response(Some(&prompt_usage(1_000_001)), Some(&card));
    assert_eq!(micro, 5_020_005);
}

// ---------- CADUCEUS_MODELS_DEV_URL validation ----------

#[test]
#[serial_test::serial]
fn registry_url_accepts_loopback_http_override() {
    let saved = std::env::var_os("CADUCEUS_MODELS_DEV_URL");
    std::env::set_var("CADUCEUS_MODELS_DEV_URL", "http://127.0.0.1:9/api.json");
    let url = caduceus::llm::registry::registry_url();
    match saved {
        Some(value) => std::env::set_var("CADUCEUS_MODELS_DEV_URL", value),
        None => std::env::remove_var("CADUCEUS_MODELS_DEV_URL"),
    }
    assert_eq!(url, "http://127.0.0.1:9/api.json");
}

#[test]
#[serial_test::serial]
fn registry_url_rejects_unvalidated_override() {
    let saved = std::env::var_os("CADUCEUS_MODELS_DEV_URL");
    std::env::set_var("CADUCEUS_MODELS_DEV_URL", "http://evil.example/api.json");
    let public_http = caduceus::llm::registry::registry_url();
    std::env::set_var(
        "CADUCEUS_MODELS_DEV_URL",
        "https://user:pass@models.dev/api.json",
    );
    let userinfo = caduceus::llm::registry::registry_url();
    match saved {
        Some(value) => std::env::set_var("CADUCEUS_MODELS_DEV_URL", value),
        None => std::env::remove_var("CADUCEUS_MODELS_DEV_URL"),
    }
    assert_eq!(public_http, caduceus::llm::registry::REGISTRY_URL);
    assert_eq!(userinfo, caduceus::llm::registry::REGISTRY_URL);
}

#[tokio::test]
async fn fetch_registry_index_refuses_unvalidated_url() {
    let err = caduceus::llm::registry::fetch_registry_index(
        "http://evil.example/api.json",
        Duration::from_secs(1),
    )
    .await
    .expect_err("unvalidated registry URL must be refused");
    let msg = err.to_string();
    assert!(
        msg.contains("unvalidated URL"),
        "refusal must be explicit, got: {msg}"
    );
}

#[test]
fn parse_context_windows_matrix_and_validation() {
    use caduceus::llm::pricing::{parse_context_windows, parse_gateway_catalog};
    let payload = serde_json::json!({
        "data": [
            {
                "id": "openrouter-both",
                "context_length": 200_000,
                "top_provider": { "context_length": 131_072 }
            },
            {
                "id": "openrouter-top-higher",
                "context_length": 128_000,
                "top_provider": { "context_length": 262_144 }
            },
            {
                "id": "openrouter-direct-only",
                "context_length": 256_000
            },
            {
                "id": "openrouter-top-only",
                "top_provider": { "context_length": 100_000 }
            },
            {
                "id": "vllm-model",
                "max_model_len": 65_536
            },
            {
                "id": "compat-model",
                "context_window": 160_000
            },
            {
                "id": "too-small-exact",
                "context_length": 24_576
            },
            {
                "id": "too-small-zero",
                "context_length": 0
            },
            {
                "id": "string-window",
                "context_length": "128000"
            },
            {
                "id": "float-window",
                "max_model_len": 128_000.5
            },
            {
                "id": "   "
            },
            {
                "id": "min-valid",
                "context_length": 24_577
            },
            {
                "id": "fallback-past-invalid",
                "context_length": 1000,
                "max_model_len": 98_304
            }
        ]
    });
    let windows = parse_context_windows(&payload);
    assert_eq!(windows.get("openrouter-both"), Some(&131_072));
    assert_eq!(windows.get("openrouter-top-higher"), Some(&128_000));
    assert_eq!(windows.get("openrouter-direct-only"), Some(&256_000));
    assert_eq!(windows.get("openrouter-top-only"), Some(&100_000));
    assert_eq!(windows.get("vllm-model"), Some(&65_536));
    assert_eq!(windows.get("compat-model"), Some(&160_000));
    assert_eq!(windows.get("min-valid"), Some(&24_577));
    assert_eq!(windows.get("fallback-past-invalid"), Some(&98_304));
    for rejected in [
        "too-small-exact",
        "too-small-zero",
        "string-window",
        "float-window",
        "   ",
    ] {
        assert!(
            !windows.contains_key(rejected),
            "{rejected} must be skipped"
        );
    }
    let catalog = parse_gateway_catalog(&payload);
    assert_eq!(catalog.context_windows, windows);
    assert!(catalog.pricing.is_empty());
}

#[test]
fn context_window_cache_round_trip_perms_salvage_and_version_check() {
    use caduceus::llm::pricing::{
        context_window_cache_path, load_context_window_cache, store_context_window_cache,
        CachedContextWindows, CONTEXT_WINDOW_CACHE_SCHEMA_VERSION, CONTEXT_WINDOW_CACHE_TTL_SECS,
    };
    let dir = tempfile::tempdir().expect("tempdir");
    assert!(load_context_window_cache(dir.path()).is_none());

    let now = chrono::Utc::now().timestamp();
    let mut models = BTreeMap::new();
    models.insert("model-a".to_string(), 200_000);
    models.insert("model-b".to_string(), 131_072);
    let cache = CachedContextWindows::new(now - CONTEXT_WINDOW_CACHE_TTL_SECS + 60, models);
    store_context_window_cache(dir.path(), &cache).expect("store");
    let loaded = load_context_window_cache(dir.path()).expect("load");
    assert_eq!(loaded, cache);
    assert!(loaded.is_fresh(now));
    let stale = CachedContextWindows {
        fetched_at_unix: now - CONTEXT_WINDOW_CACHE_TTL_SECS - 60,
        ..loaded
    };
    assert!(!stale.is_fresh(now));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(context_window_cache_path(dir.path()))
            .expect("meta")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    // Salvage skips invalid entries while preserving valid siblings.
    let salvage = serde_json::json!({
        "schema_version": CONTEXT_WINDOW_CACHE_SCHEMA_VERSION,
        "fetched_at_unix": 123,
        "models": {
            "good": 65_536,
            "too_small": 24_576,
            "bad_str": "128000",
            "bad_float": 128_000.5
        }
    });
    std::fs::write(
        context_window_cache_path(dir.path()),
        serde_json::to_vec(&salvage).unwrap(),
    )
    .unwrap();
    let salvaged = load_context_window_cache(dir.path()).expect("salvage");
    assert_eq!(salvaged.models.len(), 1);
    assert_eq!(salvaged.models.get("good"), Some(&65_536));

    // Future schema version is rejected.
    let future = serde_json::json!({
        "schema_version": CONTEXT_WINDOW_CACHE_SCHEMA_VERSION + 1,
        "fetched_at_unix": 123,
        "models": { "good": 65_536 }
    });
    std::fs::write(
        context_window_cache_path(dir.path()),
        serde_json::to_vec(&future).unwrap(),
    )
    .unwrap();
    assert!(load_context_window_cache(dir.path()).is_none());
}

#[tokio::test]
#[serial_test::serial]
async fn maybe_refresh_model_catalog_pricingless_and_offline_isolation() {
    use caduceus::infra::config::{resolve_finder_max_prompt_tokens, ContextWindowSource};
    use caduceus::llm::pricing::{
        context_window_cache_path, load_context_window_cache, maybe_refresh_model_catalog,
        pricing_cache_path,
    };
    use caduceus::review::engine::finder::effective_prompt_limit;

    reset_refresh_throttle_for_tests();
    caduceus::llm::registry::reset_registry_refresh_throttle_for_tests();

    // Pricing-less gateway with lookup off populates context-window-cache.json
    // and never touches pricing-cache.json.
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [{ "id": "local-model", "max_model_len": 65_536 }]
        })))
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().expect("tempdir");
    let cfg_path = dir.path().join("config.yaml");
    let state_dir = dir.path().join("state");
    std::fs::write(
        &cfg_path,
        format!(
            "state_dir: \"{}\"\nreview:\n  usd_pricing_lookup: false\n",
            state_dir.display()
        ),
    )
    .unwrap();
    let mut cfg = Config::load_from_captured(
        &cfg_path,
        &RawEnv {
            caduceus_llm_base_url: Some(server.uri()),
            caduceus_llm_model: Some("local-model".to_string()),
            ..RawEnv::default()
        },
    )
    .unwrap();

    maybe_refresh_model_catalog(&mut cfg).await;
    assert!(context_window_cache_path(&state_dir).exists());
    assert!(!pricing_cache_path(&state_dir).exists());
    let cached = load_context_window_cache(&state_dir).expect("context cache persisted");
    assert_eq!(cached.models.get("local-model"), Some(&65_536));
    let (limit, src) = resolve_finder_max_prompt_tokens(&cfg, "local-model");
    assert_eq!(limit, effective_prompt_limit(65_536));
    assert!(matches!(src, ContextWindowSource::Gateway { .. }));

    // Offline isolation: unset base_url/model sends zero HTTP requests.
    reset_refresh_throttle_for_tests();
    let offline_server = MockServer::start().await;
    let mut offline_cfg = cfg.clone();
    offline_cfg.llm.base_url = None;
    offline_cfg.llm.model = None;
    maybe_refresh_model_catalog(&mut offline_cfg).await;
    assert!(offline_server.received_requests().await.unwrap().is_empty());

    // Override skips gateway fetch when pricing lookup is off.
    let mut override_cfg = cfg.clone();
    override_cfg.llm.base_url = Some(offline_server.uri());
    override_cfg.review_mut().unwrap().context_window_tokens = Some(128_000);
    maybe_refresh_model_catalog(&mut override_cfg).await;
    assert!(offline_server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
#[serial_test::serial]
async fn maybe_refresh_model_catalog_single_get_populates_both_caches() {
    use caduceus::llm::pricing::{
        load_context_window_cache, load_pricing_cache, maybe_refresh_model_catalog,
    };

    reset_refresh_throttle_for_tests();
    caduceus::llm::registry::reset_registry_refresh_throttle_for_tests();
    let reg_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .mount(&reg_server)
        .await;
    std::env::set_var(
        "CADUCEUS_MODELS_DEV_URL",
        format!("{}/api.json", reg_server.uri()),
    );

    let gw_server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/models"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "data": [{
                "id": "both-model",
                "context_length": 200_000,
                "pricing": {
                    "input_nano_usd_per_million_tokens": 100,
                    "cached_input_nano_usd_per_million_tokens": 10,
                    "output_nano_usd_per_million_tokens": 200
                }
            }]
        })))
        .mount(&gw_server)
        .await;

    let dir = tempfile::tempdir().expect("tempdir");
    let cfg_path = dir.path().join("config.yaml");
    let state_dir = dir.path().join("state");
    std::fs::write(
        &cfg_path,
        format!(
            "state_dir: \"{}\"\nreview:\n  usd_pricing_lookup: true\n",
            state_dir.display()
        ),
    )
    .unwrap();
    let mut cfg = Config::load_from_captured(
        &cfg_path,
        &RawEnv {
            caduceus_llm_base_url: Some(gw_server.uri()),
            caduceus_llm_model: Some("both-model".to_string()),
            ..RawEnv::default()
        },
    )
    .unwrap();

    maybe_refresh_model_catalog(&mut cfg).await;
    std::env::remove_var("CADUCEUS_MODELS_DEV_URL");

    assert_eq!(gw_server.received_requests().await.unwrap().len(), 1);
    assert!(load_pricing_cache(&state_dir)
        .unwrap()
        .models
        .contains_key("both-model"));
    assert_eq!(
        load_context_window_cache(&state_dir)
            .unwrap()
            .models
            .get("both-model"),
        Some(&200_000)
    );
}
