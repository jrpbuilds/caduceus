//! HTTP conditional-cache bounds: LRU eviction, coalesced writes,
//! and self-healing open of oversized legacy files (#453).

use caduceus::github::{cache_key, CacheEntry, HttpCache, ACCEPT_VALUE};

use fixtures::tempdir;
#[path = "../fixtures/mod.rs"]
mod fixtures;

fn entry(etag: &str, body: &[u8]) -> CacheEntry {
    CacheEntry {
        etag: etag.to_string(),
        status: 200,
        body: body.to_vec(),
        final_url: "https://api.github.com/test".to_string(),
        link: None,
        accessed_at: 0,
    }
}

#[test]
fn entry_cap_evicts_least_recently_used() {
    let state_dir = tempdir("cache-entries");
    let cache = HttpCache::open_with_limits(&state_dir, 2, 1024 * 1024).expect("open");

    cache
        .put("a".into(), entry("\"a\"", b"one"))
        .expect("put a");
    cache
        .put("b".into(), entry("\"b\"", b"two"))
        .expect("put b");
    // Touch `a` so `b` becomes the LRU victim on the next insert.
    assert!(cache.get("a").is_some());
    cache
        .put("c".into(), entry("\"c\"", b"three"))
        .expect("put c");

    assert_eq!(cache.len(), 2);
    assert!(cache.get("a").is_some(), "recently used key survives");
    assert!(cache.get("c").is_some(), "newest key survives");
    assert!(cache.get("b").is_none(), "LRU key was evicted");
}

#[test]
fn byte_cap_evicts_until_under_ceiling() {
    let state_dir = tempdir("cache-bytes");
    // Three ~400-byte bodies cannot all fit under a 900-byte ceiling
    // once keys/etags/urls are counted.
    let cache = HttpCache::open_with_limits(&state_dir, 64, 900).expect("open");
    let body = vec![b'x'; 400];

    cache
        .put("k1".into(), entry("\"1\"", &body))
        .expect("put 1");
    cache
        .put("k2".into(), entry("\"2\"", &body))
        .expect("put 2");
    cache
        .put("k3".into(), entry("\"3\"", &body))
        .expect("put 3");

    assert!(cache.len() < 3, "byte ceiling must force eviction");
    assert!(
        cache.weight_bytes() <= cache.max_bytes() || cache.len() == 1,
        "weight {} exceeds ceiling {} with {} entries",
        cache.weight_bytes(),
        cache.max_bytes(),
        cache.len()
    );
    assert!(
        cache.get("k3").is_some(),
        "newest insert must remain after byte eviction"
    );
}

#[test]
fn put_defers_disk_write_until_flush() {
    let state_dir = tempdir("cache-coalesce");
    let cache = HttpCache::open_with_limits(&state_dir, 8, 1024 * 1024).expect("open");
    let path = cache.path().to_path_buf();

    cache
        .put("deferred".into(), entry("\"d\"", b"body"))
        .expect("put");
    assert!(
        cache.get("deferred").is_some(),
        "in-memory map sees the put immediately"
    );

    // Re-open from disk without flushing the live instance: the
    // deferred put must not be visible yet.
    let before_flush = HttpCache::open_with_limits(&state_dir, 8, 1024 * 1024).expect("reopen");
    assert!(
        before_flush.get("deferred").is_none(),
        "disk must stay unchanged until flush"
    );
    drop(before_flush);

    cache.flush().expect("flush");
    let after_flush = HttpCache::open_with_limits(&state_dir, 8, 1024 * 1024).expect("reopen");
    assert!(
        after_flush.get("deferred").is_some(),
        "flush must persist the coalesced put"
    );
    assert!(path.exists(), "cache file exists after flush");
}

#[test]
fn open_trims_oversized_legacy_cache_without_operator() {
    let state_dir = tempdir("cache-heal");
    let cache_dir = state_dir.join("cache");
    std::fs::create_dir_all(&cache_dir).expect("mkdir");
    let path = cache_dir.join("http.json");

    // Build a legacy unbounded file with five entries, then open
    // with a two-entry ceiling. Open must rewrite a trimmed file.
    {
        let seed = HttpCache::open_with_limits(&state_dir, 64, 1024 * 1024).expect("seed open");
        for i in 0..5 {
            let key = format!("legacy-{i}");
            seed.put(key, entry(&format!("\"{i}\""), b"legacy"))
                .expect("seed put");
        }
        seed.flush().expect("seed flush");
        assert_eq!(seed.len(), 5);
    }

    let healed = HttpCache::open_with_limits(&state_dir, 2, 1024 * 1024).expect("heal open");
    assert_eq!(healed.len(), 2, "open must evict down to the ceiling");
    drop(healed);

    let reopened = HttpCache::open_with_limits(&state_dir, 2, 1024 * 1024).expect("reopen");
    assert_eq!(reopened.len(), 2, "trimmed file must persist across opens");
    assert!(path.exists());
}

#[test]
fn conditional_round_trip_still_reuses_body_on_304_key() {
    // Sanity: CacheEntry round-trip through put/get keeps the body
    // the client needs for 304 reuse (full wire test lives in
    // github_client_test.rs).
    let state_dir = tempdir("cache-304");
    let cache = HttpCache::open(&state_dir).expect("open");
    let key = cache_key("https://api.github.com/repos/o/r/issues", ACCEPT_VALUE);
    let body = br#"[{"number":1}]"#;
    cache.put(key.clone(), entry("\"abc\"", body)).expect("put");
    let hit = cache.get(&key).expect("hit");
    assert_eq!(hit.etag, "\"abc\"");
    assert_eq!(hit.body, body);
}
